//! Canonical RFC 5280 DER X.509v3 certificate builder and strict SPKI parser
//! for AXON's composite **Ed25519 + ML-DSA-65 (FIPS 204)** hybrid identities.
//!
//! Uses IETF LAMPS composite signature OID `1.3.6.1.5.5.7.6.48`
//! (`id-MLDSA65-Ed25519-SHA512`) with absent algorithm parameters:
//!
//! - Composite public key bytes (1,984 bytes): `ed25519_pk (32) || mldsa65_pk (1,952)`
//! - Composite signature bytes (3,373 bytes): `ed25519_sig (64) || mldsa65_sig (3,309)`
//!
//! Certificates are parsed back through `rustls-webpki`'s strict DER
//! [`EndEntityCert`] parser so trailing bytes, malformed TLV lengths, and
//! algorithm mismatches fail closed with zero extra X.509 parser crates.

use anyhow::{Result, anyhow};
use ml_dsa::{ExpandedSigningKey, MlDsa65};
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::Ed25519KeyPair;
use rustls::DistinguishedName;
use rustls::pki_types::CertificateDer;
use webpki::{EndEntityCert, Error as WebpkiError};

use crate::message::HYBRID_ED25519_MLDSA65_PUBKEY_LEN;

/// Raw Ed25519 public key length (bytes).
pub const ED25519_PUBKEY_LEN: usize = 32;
/// Raw ML-DSA-65 (FIPS 204) verifying key length (bytes).
pub const MLDSA65_PUBKEY_LEN: usize = 1952;
/// Raw Ed25519 signature length (bytes).
pub const ED25519_SIG_LEN: usize = 64;
/// Raw ML-DSA-65 (FIPS 204) signature length (bytes).
pub const MLDSA65_SIG_LEN: usize = 3309;
/// Composite signature length (`ed25519_sig || mldsa65_sig`).
pub const HYBRID_SIG_LEN: usize = ED25519_SIG_LEN + MLDSA65_SIG_LEN;

/// Domain-separation context for composite self-signatures on ephemeral X.509
/// certificates (distinct from the TLS 1.3 `CertificateVerify` context).
const HYBRID_CERT_CONTEXT: &[u8] = b"axon-pq1-x509-v1";

/// DER-encoded `AlgorithmIdentifier` for composite Ed25519 + ML-DSA-65:
/// `SEQUENCE { OBJECT IDENTIFIER 1.3.6.1.5.5.7.6.48 }` (parameters absent).
const HYBRID_ALG_ID_DER: [u8; 12] = [
    0x30, 0x0a, // SEQUENCE (10 bytes)
    0x06, 0x08, // OID (8 bytes)
    0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x06, 0x30, // 1.3.6.1.5.5.7.6.48
];

/// Canonical 21-byte RFC 5280 DER prefix for a composite Ed25519 + ML-DSA-65
/// `SubjectPublicKeyInfo`:
/// - `SEQUENCE` (2,001 bytes = `0x07d1`)
/// - `AlgorithmIdentifier` (12 bytes, absent parameters)
/// - `BIT STRING` (1,985 bytes = `0x07c1`, 0 unused bits)
///
/// Followed immediately by `ed25519_pk (32) || mldsa65_pk (1,952)`.
pub const HYBRID_SPKI_PREFIX: [u8; 21] = [
    0x30, 0x82, 0x07, 0xd1, // SEQUENCE (2001 bytes)
    0x30, 0x0a, // AlgorithmIdentifier SEQUENCE (10 bytes)
    0x06, 0x08, 0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x06, 0x30, // OID 1.3.6.1.5.5.7.6.48
    0x03, 0x82, 0x07, 0xc1, 0x00, // BIT STRING (1985 bytes, 0 unused bits)
];

/// Decoded hybrid public keys extracted from a composite X.509 certificate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HybridPublicKey {
    pub ed25519: [u8; ED25519_PUBKEY_LEN],
    pub mldsa65: [u8; MLDSA65_PUBKEY_LEN],
}

impl HybridPublicKey {
    pub fn to_blob(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(HYBRID_ED25519_MLDSA65_PUBKEY_LEN);
        out.extend_from_slice(&self.ed25519);
        out.extend_from_slice(&self.mldsa65);
        out
    }
}

/// Build the canonical RFC 5280 DER `SubjectPublicKeyInfo` for a hybrid
/// Ed25519 + ML-DSA-65 public key pair.
pub fn encode_hybrid_spki(ed25519_pk: &[u8; 32], mldsa65_pk: &[u8; MLDSA65_PUBKEY_LEN]) -> Vec<u8> {
    let mut spki = Vec::with_capacity(HYBRID_SPKI_PREFIX.len() + HYBRID_ED25519_MLDSA65_PUBKEY_LEN);
    spki.extend_from_slice(&HYBRID_SPKI_PREFIX);
    spki.extend_from_slice(ed25519_pk);
    spki.extend_from_slice(mldsa65_pk);
    spki
}

/// Build an ephemeral self-signed X.509v3 DER certificate binding
/// `(ed25519_pk, mldsa65_pk)` and `pq_agent_id`.
pub(crate) fn build_hybrid_self_signed_cert_der(
    pq_agent_id: &str,
    ed25519_seed: &[u8; 32],
    ed25519_pk: &[u8; 32],
    mldsa65_sk: &ExpandedSigningKey<MlDsa65>,
    mldsa65_pk: &[u8; MLDSA65_PUBKEY_LEN],
) -> Result<Vec<u8>> {
    let mut serial_raw = [0u8; 16];
    SystemRandom::new()
        .fill(&mut serial_raw)
        .map_err(|_| anyhow!("failed to gather randomness for X.509 serial"))?;
    // Ensure a strictly positive, non-zero RFC 5280 serial number.
    serial_raw[0] &= 0x7f;
    if serial_raw.iter().all(|&b| b == 0) {
        serial_raw[15] = 1;
    }

    let name_der = encode_cn_name(&format!("axon-{pq_agent_id}"));
    let validity_der = encode_validity();
    let spki_der = encode_hybrid_spki(ed25519_pk, mldsa65_pk);

    let mut tbs_body = Vec::with_capacity(spki_der.len() + 256);
    // version [0] EXPLICIT INTEGER v3 (2)
    tbs_body.extend_from_slice(&[0xa0, 0x03, 0x02, 0x01, 0x02]);
    encode_positive_integer(&mut tbs_body, &serial_raw);
    tbs_body.extend_from_slice(&HYBRID_ALG_ID_DER);
    tbs_body.extend_from_slice(&name_der);
    tbs_body.extend_from_slice(&validity_der);
    tbs_body.extend_from_slice(&name_der);
    tbs_body.extend_from_slice(&spki_der);
    let tbs_der = der_wrap(0x30, &tbs_body);

    // Composite self-signature over TBSCertificate DER.
    let ed_kp = Ed25519KeyPair::from_seed_unchecked(ed25519_seed)
        .map_err(|_| anyhow!("failed constructing Ed25519 keypair for hybrid cert"))?;
    let mut ed_msg = Vec::with_capacity(HYBRID_CERT_CONTEXT.len() + 1 + tbs_der.len());
    ed_msg.extend_from_slice(HYBRID_CERT_CONTEXT);
    ed_msg.push(0);
    ed_msg.extend_from_slice(&tbs_der);
    let ed_sig = ed_kp.sign(&ed_msg);

    let mldsa_sig = mldsa65_sk
        .sign_deterministic(&tbs_der, HYBRID_CERT_CONTEXT)
        .map_err(|_| anyhow!("failed ML-DSA-65 signing hybrid certificate"))?;
    let mldsa_sig_bytes = mldsa_sig.encode();

    let mut sig_bit_string = Vec::with_capacity(1 + HYBRID_SIG_LEN);
    sig_bit_string.push(0x00); // 0 unused bits
    sig_bit_string.extend_from_slice(ed_sig.as_ref());
    sig_bit_string.extend_from_slice(mldsa_sig_bytes.as_slice());
    let sig_value_der = der_wrap(0x03, &sig_bit_string);

    let mut cert_body =
        Vec::with_capacity(tbs_der.len() + HYBRID_ALG_ID_DER.len() + sig_value_der.len());
    cert_body.extend_from_slice(&tbs_der);
    cert_body.extend_from_slice(&HYBRID_ALG_ID_DER);
    cert_body.extend_from_slice(&sig_value_der);
    Ok(der_wrap(0x30, &cert_body))
}

/// Strictly parse a DER X.509v3 certificate via `rustls-webpki` and extract
/// its canonical composite Ed25519 + ML-DSA-65 public keys.
pub fn extract_hybrid_pubkey_from_cert_der(cert_der: &[u8]) -> Result<HybridPublicKey> {
    let der = CertificateDer::from(cert_der);
    let cert = EndEntityCert::try_from(&der).map_err(|err| match err {
        WebpkiError::TrailingData(_) => {
            anyhow!("certificate DER contains unexpected trailing bytes")
        }
        other => anyhow!("failed to parse hybrid certificate DER: {other:?}"),
    })?;

    let spki = cert.subject_public_key_info();
    let spki_bytes = spki.as_ref();
    let expected_len = HYBRID_SPKI_PREFIX.len() + HYBRID_ED25519_MLDSA65_PUBKEY_LEN;
    if spki_bytes.len() != expected_len || !spki_bytes.starts_with(&HYBRID_SPKI_PREFIX) {
        return Err(anyhow!(
            "unsupported or non-canonical certificate SPKI; expected composite Ed25519+ML-DSA-65 (OID 1.3.6.1.5.5.7.6.48, absent parameters, 0 unused bits, 1984-byte key)"
        ));
    }

    let key_bytes = &spki_bytes[HYBRID_SPKI_PREFIX.len()..];
    let mut ed25519 = [0u8; ED25519_PUBKEY_LEN];
    let mut mldsa65 = [0u8; MLDSA65_PUBKEY_LEN];
    ed25519.copy_from_slice(&key_bytes[..ED25519_PUBKEY_LEN]);
    mldsa65.copy_from_slice(&key_bytes[ED25519_PUBKEY_LEN..]);
    Ok(HybridPublicKey { ed25519, mldsa65 })
}

/// Extract the RFC 5280 Subject DistinguishedName from a DER X.509 certificate.
pub fn extract_subject_dn_from_cert_der(cert_der: &[u8]) -> Result<DistinguishedName> {
    let der = CertificateDer::from(cert_der);
    let cert = EndEntityCert::try_from(&der)
        .map_err(|err| anyhow!("failed to parse certificate DER: {err:?}"))?;
    Ok(DistinguishedName::in_sequence(cert.subject()))
}

fn encode_cn_name(cn: &str) -> Vec<u8> {
    // OID 2.5.4.3 (id-at-commonName)
    let cn_oid: &[u8] = &[0x06, 0x03, 0x55, 0x04, 0x03];
    let cn_val = der_wrap(0x0c, cn.as_bytes()); // UTF8String
    let mut atv_body = Vec::with_capacity(cn_oid.len() + cn_val.len());
    atv_body.extend_from_slice(cn_oid);
    atv_body.extend_from_slice(&cn_val);
    let atv = der_wrap(0x30, &atv_body);
    let rdn = der_wrap(0x31, &atv);
    der_wrap(0x30, &rdn)
}

fn encode_validity() -> Vec<u8> {
    // RFC 5280 §4.1.2.5: UTCTime for years 1950..=2049, GeneralizedTime for >= 2050.
    let not_before = der_wrap(0x17, b"250101000000Z");
    let not_after = der_wrap(0x18, b"40960101000000Z");
    let mut body = Vec::with_capacity(not_before.len() + not_after.len());
    body.extend_from_slice(&not_before);
    body.extend_from_slice(&not_after);
    der_wrap(0x30, &body)
}

fn encode_positive_integer(out: &mut Vec<u8>, big_endian: &[u8]) {
    let trimmed = big_endian
        .iter()
        .position(|&b| b != 0)
        .map_or(&big_endian[big_endian.len() - 1..], |idx| {
            &big_endian[idx..]
        });
    let mut content = Vec::with_capacity(trimmed.len() + 1);
    if trimmed[0] & 0x80 != 0 {
        content.push(0x00);
    }
    content.extend_from_slice(trimmed);
    out.extend_from_slice(&der_wrap(0x02, &content));
}

fn der_wrap(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + 4 + content.len());
    out.push(tag);
    let len = content.len();
    if len < 0x80 {
        out.push(len as u8);
    } else if len <= 0xff {
        out.push(0x81);
        out.push(len as u8);
    } else if len <= 0xffff {
        out.push(0x82);
        out.push((len >> 8) as u8);
        out.push((len & 0xff) as u8);
    } else {
        out.push(0x83);
        out.push((len >> 16) as u8);
        out.push(((len >> 8) & 0xff) as u8);
        out.push((len & 0xff) as u8);
    }
    out.extend_from_slice(content);
    out
}
