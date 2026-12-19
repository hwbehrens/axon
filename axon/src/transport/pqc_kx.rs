//! Pure-Rust hybrid post-quantum TLS 1.3 key exchange (`X25519MLKEM768`).
//!
//! Implements IETF `draft-ietf-tls-ecdhe-mlkem` (`NamedGroup::X25519MLKEM768`,
//! `0x11ec`) by combining `ring`'s `X25519` key exchange with NIST FIPS 203
//! `ML-KEM-768` (`ml-kem`):
//!
//! - Client key share (1,216 bytes): `mlkem768_ek (1184) || x25519_pk (32)`
//! - Server key share (1,120 bytes): `mlkem768_ct (1088) || x25519_pk (32)`
//! - Shared secret (64 bytes): `mlkem768_ss (32) || x25519_ss (32)`
//!
//! Under [`CryptoPolicy::Hybrid`], the provider prefers `X25519MLKEM768` and
//! allows 1-RTT fallback to classical `X25519` for rolling upgrades from
//! classical peers. Under [`CryptoPolicy::PqcOnly`], only `X25519MLKEM768` is
//! offered or accepted (with no classical `hybrid_component` fallback).

use std::fmt;
use std::sync::Arc;

use ml_kem::array::Array;
use ml_kem::ml_kem_768::{Ciphertext, DecapsulationKey, EncapsulationKey};
use ml_kem::{B32, Decapsulate, KeyExport, Seed, TryKeyInit};
use ring::rand::{SecureRandom, SystemRandom};
use rustls::crypto::{
    ActiveKeyExchange, CompletedKeyExchange, CryptoProvider, SharedSecret, SupportedKxGroup,
};
use rustls::ffdhe_groups::FfdheGroup;
use rustls::{Error, NamedGroup, PeerMisbehaved, ProtocolVersion};
use zeroize::Zeroizing;

use crate::config::CryptoPolicy;

const MLKEM768_ENCAP_LEN: usize = 1184;
const MLKEM768_CIPHERTEXT_LEN: usize = 1088;
const X25519_LEN: usize = 32;
const INVALID_KEY_SHARE: Error = Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare);

/// Hybrid `X25519MLKEM768` allowing 1-RTT classical `X25519` component fallback
/// when paired with `X25519` in `CryptoProvider::kx_groups`.
pub(crate) static X25519MLKEM768_HYBRID: &dyn SupportedKxGroup = &X25519MlKem768Group {
    allow_classical_component: true,
};

/// Strict `X25519MLKEM768` with classical fallback disabled (`CryptoPolicy::PqcOnly`).
pub(crate) static X25519MLKEM768_STRICT: &dyn SupportedKxGroup = &X25519MlKem768Group {
    allow_classical_component: false,
};

/// Build a `ring`-backed `rustls::crypto::CryptoProvider` configured for
/// `policy`.
pub(crate) fn crypto_provider(policy: CryptoPolicy) -> Arc<CryptoProvider> {
    let mut provider = rustls::crypto::ring::default_provider();
    provider.kx_groups = match policy {
        CryptoPolicy::Hybrid => vec![
            X25519MLKEM768_HYBRID,
            rustls::crypto::ring::kx_group::X25519,
        ],
        CryptoPolicy::PqcOnly => vec![X25519MLKEM768_STRICT],
    };
    Arc::new(provider)
}

#[cfg(test)]
pub(crate) fn classical_only_crypto_provider() -> Arc<CryptoProvider> {
    let mut provider = rustls::crypto::ring::default_provider();
    provider.kx_groups = vec![rustls::crypto::ring::kx_group::X25519];
    Arc::new(provider)
}

#[derive(Debug)]
struct X25519MlKem768Group {
    allow_classical_component: bool,
}

impl SupportedKxGroup for X25519MlKem768Group {
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, Error> {
        let classical = rustls::crypto::ring::kx_group::X25519.start()?;

        let mut seed_bytes = Zeroizing::new([0u8; 64]);
        SystemRandom::new()
            .fill(&mut *seed_bytes)
            .map_err(|_| Error::General("failed to gather randomness for ML-KEM-768".into()))?;
        let seed: Seed = Array::from(*seed_bytes);
        let dk = DecapsulationKey::from_seed(seed);
        let ek_bytes = dk.encapsulation_key().to_bytes();

        let mut combined_pub_key = Vec::with_capacity(MLKEM768_ENCAP_LEN + X25519_LEN);
        combined_pub_key.extend_from_slice(ek_bytes.as_slice());
        combined_pub_key.extend_from_slice(classical.pub_key());

        Ok(Box::new(ActiveX25519MlKem768 {
            classical,
            dk: Box::new(dk),
            combined_pub_key,
            allow_classical_component: self.allow_classical_component,
        }))
    }

    fn start_and_complete(&self, client_share: &[u8]) -> Result<CompletedKeyExchange, Error> {
        if client_share.len() != MLKEM768_ENCAP_LEN + X25519_LEN {
            return Err(INVALID_KEY_SHARE);
        }
        let (pq_share, classical_share) = client_share.split_at(MLKEM768_ENCAP_LEN);

        let ek = EncapsulationKey::new_from_slice(pq_share).map_err(|_| INVALID_KEY_SHARE)?;
        let classical =
            rustls::crypto::ring::kx_group::X25519.start_and_complete(classical_share)?;

        let mut rand_m = Zeroizing::new([0u8; 32]);
        SystemRandom::new()
            .fill(&mut *rand_m)
            .map_err(|_| Error::General("failed to gather randomness for ML-KEM-768".into()))?;
        let m: B32 = Array::from(*rand_m);
        let (ct, pq_secret) = ek.encapsulate_deterministic(&m);

        let mut combined_pub_key = Vec::with_capacity(MLKEM768_CIPHERTEXT_LEN + X25519_LEN);
        combined_pub_key.extend_from_slice(ct.as_slice());
        combined_pub_key.extend_from_slice(&classical.pub_key);

        let mut combined_secret = Zeroizing::new(Vec::with_capacity(64));
        combined_secret.extend_from_slice(pq_secret.as_slice());
        combined_secret.extend_from_slice(classical.secret.secret_bytes());

        Ok(CompletedKeyExchange {
            group: NamedGroup::X25519MLKEM768,
            pub_key: combined_pub_key,
            secret: SharedSecret::from(combined_secret.as_slice()),
        })
    }

    fn ffdhe_group(&self) -> Option<FfdheGroup<'static>> {
        None
    }

    fn name(&self) -> NamedGroup {
        NamedGroup::X25519MLKEM768
    }

    fn usable_for_version(&self, version: ProtocolVersion) -> bool {
        version == ProtocolVersion::TLSv1_3
    }
}

struct ActiveX25519MlKem768 {
    classical: Box<dyn ActiveKeyExchange>,
    dk: Box<DecapsulationKey>,
    combined_pub_key: Vec<u8>,
    allow_classical_component: bool,
}

impl fmt::Debug for ActiveX25519MlKem768 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ActiveX25519MlKem768")
            .field("allow_classical_component", &self.allow_classical_component)
            .finish_non_exhaustive()
    }
}

impl ActiveKeyExchange for ActiveX25519MlKem768 {
    fn complete(self: Box<Self>, peer_pub_key: &[u8]) -> Result<SharedSecret, Error> {
        if peer_pub_key.len() != MLKEM768_CIPHERTEXT_LEN + X25519_LEN {
            return Err(INVALID_KEY_SHARE);
        }
        let (pq_ct_bytes, classical_share) = peer_pub_key.split_at(MLKEM768_CIPHERTEXT_LEN);
        let ct: Ciphertext = Array::try_from(pq_ct_bytes).map_err(|_| INVALID_KEY_SHARE)?;

        let classical_secret = self.classical.complete(classical_share)?;
        let pq_secret = self.dk.decapsulate(&ct);

        let mut combined_secret = Zeroizing::new(Vec::with_capacity(64));
        combined_secret.extend_from_slice(pq_secret.as_slice());
        combined_secret.extend_from_slice(classical_secret.secret_bytes());
        Ok(SharedSecret::from(combined_secret.as_slice()))
    }

    fn hybrid_component(&self) -> Option<(NamedGroup, &[u8])> {
        if self.allow_classical_component {
            Some((self.classical.group(), self.classical.pub_key()))
        } else {
            None
        }
    }

    fn complete_hybrid_component(
        self: Box<Self>,
        peer_pub_key: &[u8],
    ) -> Result<SharedSecret, Error> {
        if !self.allow_classical_component {
            return Err(INVALID_KEY_SHARE);
        }
        self.classical.complete(peer_pub_key)
    }

    fn pub_key(&self) -> &[u8] {
        &self.combined_pub_key
    }

    fn ffdhe_group(&self) -> Option<FfdheGroup<'static>> {
        None
    }

    fn group(&self) -> NamedGroup {
        NamedGroup::X25519MLKEM768
    }
}

#[cfg(test)]
#[path = "pqc_kx_tests.rs"]
mod tests;
