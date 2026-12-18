//! Composite Ed25519 + ML-DSA-65 (FIPS 204) TLS 1.3 signing and verification.
//!
//! Defines AXON's private-use TLS 1.3 [`SignatureScheme`] (`0xfe01`, RFC 8446
//! §4.2.3) for composite authentication:
//!
//! - Signature wire bytes (3,373 bytes): `ed25519_sig (64) || mldsa65_sig (3,309)`
//! - Ed25519 signs `b"axon-pq1-tls13-v1\0" || message` (domain-separated).
//! - ML-DSA-65 signs `message` with FIPS 204 context `b"axon-pq1-tls13-v1"`.
//! - Verification extracts both public keys from the peer's composite X.509v3
//!   certificate and requires **both** the Ed25519 and ML-DSA-65 signatures to
//!   verify over the TLS 1.3 `CertificateVerify` message.

use std::fmt;
use std::sync::Arc;

use ml_dsa::{
    EncodedSignature, EncodedVerifyingKey, ExpandedSigningKey, MlDsa65,
    Signature as MlDsaSignature, VerifyingKey as MlDsaVerifyingKey,
};
use ring::signature::{ED25519, Ed25519KeyPair, UnparsedPublicKey};
use rustls::client::danger::HandshakeSignatureValid;
use rustls::pki_types::{CertificateDer, SubjectPublicKeyInfoDer};
use rustls::sign::{CertifiedKey, Signer, SigningKey};
use rustls::{DigitallySignedStruct, Error, SignatureAlgorithm, SignatureScheme};
use zeroize::Zeroizing;

use crate::identity::{
    ED25519_PUBKEY_LEN, ED25519_SIG_LEN, HYBRID_SIG_LEN, HybridQuicCertificate, MLDSA65_PUBKEY_LEN,
    MLDSA65_SIG_LEN, encode_hybrid_spki, extract_hybrid_pubkey_from_cert_der,
};

/// RFC 8446 §4.2.3 private-use TLS 1.3 signature scheme (`0xfe00..=0xfeff`)
/// for AXON's composite Ed25519 + ML-DSA-65 `CertificateVerify` signature.
/// Low byte `0x09` avoids `0x00`/`0x01`/`0x02` (which `rustls` filters out of
/// TLS 1.3 as legacy Anonymous/RSA-PKCS1/DSA encodings).
pub const HYBRID_ED25519_MLDSA65_SCHEME: SignatureScheme = SignatureScheme::Unknown(0xfe09);

const HYBRID_TLS13_CONTEXT: &[u8] = b"axon-pq1-tls13-v1";

/// Composite `rustls::sign::SigningKey` that signs every TLS 1.3 handshake
/// transcript with both Ed25519 and ML-DSA-65.
pub(crate) struct HybridSigningKey {
    ed25519_seed: Zeroizing<[u8; 32]>,
    ed25519_pubkey: [u8; ED25519_PUBKEY_LEN],
    mldsa65_seed: Zeroizing<[u8; 32]>,
    mldsa65_pubkey: [u8; MLDSA65_PUBKEY_LEN],
}

impl fmt::Debug for HybridSigningKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HybridSigningKey").finish_non_exhaustive()
    }
}

impl HybridSigningKey {
    pub(crate) fn from_cert(cert: &HybridQuicCertificate) -> Self {
        Self {
            ed25519_seed: cert.ed25519_seed.clone(),
            ed25519_pubkey: cert.ed25519_pubkey,
            mldsa65_seed: cert.mldsa65_seed.clone(),
            mldsa65_pubkey: cert.mldsa65_pubkey,
        }
    }
}

impl SigningKey for HybridSigningKey {
    fn choose_scheme(&self, offered: &[SignatureScheme]) -> Option<Box<dyn Signer>> {
        if !offered.contains(&HYBRID_ED25519_MLDSA65_SCHEME) {
            return None;
        }
        Some(Box::new(HybridSigner {
            ed25519_seed: self.ed25519_seed.clone(),
            mldsa65_seed: self.mldsa65_seed.clone(),
        }))
    }

    fn public_key(&self) -> Option<SubjectPublicKeyInfoDer<'_>> {
        Some(SubjectPublicKeyInfoDer::from(encode_hybrid_spki(
            &self.ed25519_pubkey,
            &self.mldsa65_pubkey,
        )))
    }

    fn algorithm(&self) -> SignatureAlgorithm {
        SignatureAlgorithm::Unknown(0xfe)
    }
}

struct HybridSigner {
    ed25519_seed: Zeroizing<[u8; 32]>,
    mldsa65_seed: Zeroizing<[u8; 32]>,
}

impl fmt::Debug for HybridSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HybridSigner").finish_non_exhaustive()
    }
}

impl Signer for HybridSigner {
    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, Error> {
        let ed_kp = Ed25519KeyPair::from_seed_unchecked(self.ed25519_seed.as_slice())
            .map_err(|_| Error::General("failed constructing Ed25519 TLS signer".into()))?;
        let ed_msg = ed25519_domain_message(message);
        let ed_sig = ed_kp.sign(&ed_msg);

        let mldsa_sk = ExpandedSigningKey::<MlDsa65>::from_seed(&(*self.mldsa65_seed).into());
        let mldsa_sig = mldsa_sk
            .sign_deterministic(message, HYBRID_TLS13_CONTEXT)
            .map_err(|_| Error::General("failed ML-DSA-65 TLS signing".into()))?;
        let mldsa_sig_bytes = mldsa_sig.encode();

        let mut out = Vec::with_capacity(HYBRID_SIG_LEN);
        out.extend_from_slice(ed_sig.as_ref());
        out.extend_from_slice(mldsa_sig_bytes.as_slice());
        Ok(out)
    }

    fn scheme(&self) -> SignatureScheme {
        HYBRID_ED25519_MLDSA65_SCHEME
    }
}

/// Package a [`HybridQuicCertificate`] into a `rustls` [`CertifiedKey`].
pub(crate) fn build_hybrid_certified_key(cert: &HybridQuicCertificate) -> Arc<CertifiedKey> {
    let key: Arc<dyn SigningKey> = Arc::new(HybridSigningKey::from_cert(cert));
    Arc::new(CertifiedKey::new(
        vec![CertificateDer::from(cert.cert_der.clone())],
        key,
    ))
}

/// Verify a composite Ed25519 + ML-DSA-65 TLS 1.3 handshake signature against
/// the peer's presented X.509v3 certificate. Both component signatures MUST
/// verify.
pub(crate) fn verify_hybrid_tls13_signature(
    message: &[u8],
    cert: &CertificateDer<'_>,
    dss: &DigitallySignedStruct,
) -> Result<HandshakeSignatureValid, Error> {
    verify_hybrid_signature_parts(dss.scheme, dss.signature(), message, cert)
}

fn verify_hybrid_signature_parts(
    scheme: SignatureScheme,
    sig_bytes: &[u8],
    message: &[u8],
    cert: &CertificateDer<'_>,
) -> Result<HandshakeSignatureValid, Error> {
    if scheme != HYBRID_ED25519_MLDSA65_SCHEME {
        return Err(Error::General(
            "expected composite Ed25519+ML-DSA-65 TLS 1.3 signature scheme".into(),
        ));
    }
    if sig_bytes.len() != HYBRID_SIG_LEN {
        return Err(Error::General(format!(
            "unexpected composite signature length {}; expected {HYBRID_SIG_LEN}",
            sig_bytes.len()
        )));
    }

    let pubkeys = extract_hybrid_pubkey_from_cert_der(cert.as_ref())
        .map_err(|err| Error::General(format!("invalid hybrid peer certificate: {err}")))?;

    let (ed_sig, mldsa_sig_slice) = sig_bytes.split_at(ED25519_SIG_LEN);
    debug_assert_eq!(mldsa_sig_slice.len(), MLDSA65_SIG_LEN);

    // 1. Verify classical Ed25519 component.
    let ed_msg = ed25519_domain_message(message);
    UnparsedPublicKey::new(&ED25519, &pubkeys.ed25519)
        .verify(&ed_msg, ed_sig)
        .map_err(|_| {
            Error::General("Ed25519 component of composite TLS signature invalid".into())
        })?;

    // 2. Verify post-quantum ML-DSA-65 (FIPS 204) component.
    let encoded_vk: EncodedVerifyingKey<MlDsa65> = pubkeys
        .mldsa65
        .as_slice()
        .try_into()
        .map_err(|_| Error::General("invalid ML-DSA-65 verifying key length".into()))?;
    let mldsa_vk = MlDsaVerifyingKey::<MlDsa65>::decode(&encoded_vk);

    let encoded_sig: EncodedSignature<MlDsa65> = mldsa_sig_slice
        .try_into()
        .map_err(|_| Error::General("invalid ML-DSA-65 signature length".into()))?;
    let mldsa_sig = MlDsaSignature::<MlDsa65>::decode(&encoded_sig)
        .ok_or_else(|| Error::General("malformed ML-DSA-65 signature encoding".into()))?;

    if !mldsa_vk.verify_with_context(message, HYBRID_TLS13_CONTEXT, &mldsa_sig) {
        return Err(Error::General(
            "ML-DSA-65 component of composite TLS signature invalid".into(),
        ));
    }

    Ok(HandshakeSignatureValid::assertion())
}

fn ed25519_domain_message(message: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HYBRID_TLS13_CONTEXT.len() + 1 + message.len());
    out.extend_from_slice(HYBRID_TLS13_CONTEXT);
    out.push(0);
    out.extend_from_slice(message);
    out
}

#[cfg(test)]
#[path = "hybrid_tls_tests.rs"]
mod tests;
