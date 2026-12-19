//! Canonical RFC 5280 / RFC 9881 DER X.509v3 certificate builder and strict
//! SPKI parser for AXON's pure post-quantum **ML-DSA-65 (NIST FIPS 204)**
//! identities.
//!
//! Uses standardized NIST OID `2.16.840.1.101.3.4.3.18` (`id-ml-dsa-65`) with
//! absent algorithm parameters:
//!
//! - Public key bytes: 1,952 bytes (raw FIPS 204 ML-DSA-65 verifying key)
//! - Signature bytes: 3,309 bytes (raw FIPS 204 ML-DSA-65 signature)
//!
//! Certificates are parsed back through `rustls-webpki`'s strict DER
//! [`EndEntityCert`] parser so trailing bytes, malformed TLV lengths, and
//! algorithm mismatches fail closed with zero extra X.509 parser crates.

use anyhow::{Result, anyhow};
use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use aws_lc_rs::signature::PqdsaKeyPair;
use rustls::DistinguishedName;
use rustls::pki_types::CertificateDer;
use webpki::{EndEntityCert, Error as WebpkiError};

use crate::message::MLDSA65_PUBKEY_LEN;

/// Raw ML-DSA-65 (FIPS 204) signature length in bytes.
pub const MLDSA65_SIG_LEN: usize = 3309;

/// DER-encoded `AlgorithmIdentifier` for `id-ml-dsa-65`:
/// `SEQUENCE { OBJECT IDENTIFIER 2.16.840.1.101.3.4.3.18 }` (parameters absent).
const MLDSA65_ALG_ID_DER: [u8; 13] = [
    0x30, 0x0b, // SEQUENCE (11 bytes)
    0x06, 0x09, // OID (9 bytes)
    0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x03, 0x12, // 2.16.840.1.101.3.4.3.18
];

/// Canonical 22-byte RFC 9881 DER prefix for an ML-DSA-65
/// `SubjectPublicKeyInfo`:
/// - `SEQUENCE` (1,970 bytes = `0x07b2`)
/// - `AlgorithmIdentifier` (13 bytes, absent parameters)
/// - `BIT STRING` (1,953 bytes = `0x07a1`, 0 unused bits)
///
/// Followed immediately by the 1,952-byte ML-DSA-65 verifying key.
pub const MLDSA65_SPKI_PREFIX: [u8; 22] = [
    0x30, 0x82, 0x07, 0xb2, // SEQUENCE (1970 bytes)
    0x30, 0x0b, // AlgorithmIdentifier SEQUENCE (11 bytes)
    0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x03,
    0x12, // 2.16.840.1.101.3.4.3.18
    0x03, 0x82, 0x07, 0xa1, 0x00, // BIT STRING (1953 bytes, 0 unused bits)
];

/// Build the canonical RFC 9881 DER `SubjectPublicKeyInfo` for an ML-DSA-65
/// verifying key.
pub fn encode_mldsa65_spki(mldsa65_pk: &[u8; MLDSA65_PUBKEY_LEN]) -> Vec<u8> {
    let mut spki = Vec::with_capacity(MLDSA65_SPKI_PREFIX.len() + MLDSA65_PUBKEY_LEN);
    spki.extend_from_slice(&MLDSA65_SPKI_PREFIX);
    spki.extend_from_slice(mldsa65_pk);
    spki
}

/// Build an ephemeral self-signed X.509v3 DER certificate binding
/// `mldsa65_pk` and `agent_id`.
pub(crate) fn build_mldsa65_self_signed_cert_der(
    agent_id: &str,
    key_pair: &PqdsaKeyPair,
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

    let name_der = encode_cn_name(&format!("axon-{agent_id}"));
    let validity_der = encode_validity();
    let spki_der = encode_mldsa65_spki(mldsa65_pk);

    let mut tbs_body = Vec::with_capacity(spki_der.len() + 256);
    // version [0] EXPLICIT INTEGER v3 (2)
    tbs_body.extend_from_slice(&[0xa0, 0x03, 0x02, 0x01, 0x02]);
    encode_positive_integer(&mut tbs_body, &serial_raw);
    tbs_body.extend_from_slice(&MLDSA65_ALG_ID_DER);
    tbs_body.extend_from_slice(&name_der);
    tbs_body.extend_from_slice(&validity_der);
    tbs_body.extend_from_slice(&name_der);
    tbs_body.extend_from_slice(&spki_der);
    let tbs_der = der_wrap(0x30, &tbs_body);

    let mut sig = vec![0u8; MLDSA65_SIG_LEN];
    let sig_len = key_pair
        .sign(&tbs_der, &mut sig)
        .map_err(|_| anyhow!("failed ML-DSA-65 signing self-signed certificate"))?;
    if sig_len != MLDSA65_SIG_LEN {
        return Err(anyhow!(
            "unexpected ML-DSA-65 certificate signature length {sig_len}; expected {MLDSA65_SIG_LEN}"
        ));
    }

    let mut sig_bit_string = Vec::with_capacity(1 + MLDSA65_SIG_LEN);
    sig_bit_string.push(0x00); // 0 unused bits
    sig_bit_string.extend_from_slice(&sig);
    let sig_value_der = der_wrap(0x03, &sig_bit_string);

    let mut cert_body =
        Vec::with_capacity(tbs_der.len() + MLDSA65_ALG_ID_DER.len() + sig_value_der.len());
    cert_body.extend_from_slice(&tbs_der);
    cert_body.extend_from_slice(&MLDSA65_ALG_ID_DER);
    cert_body.extend_from_slice(&sig_value_der);
    Ok(der_wrap(0x30, &cert_body))
}

/// Strictly parse a DER X.509v3 certificate via `rustls-webpki` and extract
/// its canonical 1,952-byte ML-DSA-65 verifying key.
pub fn extract_mldsa65_pubkey_from_cert_der(cert_der: &[u8]) -> Result<[u8; MLDSA65_PUBKEY_LEN]> {
    let der = CertificateDer::from(cert_der);
    let cert = EndEntityCert::try_from(&der).map_err(|err| match err {
        WebpkiError::TrailingData(_) => {
            anyhow!("certificate DER contains unexpected trailing bytes")
        }
        other => anyhow!("failed to parse ML-DSA-65 certificate DER: {other:?}"),
    })?;

    let spki = cert.subject_public_key_info();
    let spki_bytes = spki.as_ref();
    let expected_len = MLDSA65_SPKI_PREFIX.len() + MLDSA65_PUBKEY_LEN;
    if spki_bytes.len() != expected_len || !spki_bytes.starts_with(&MLDSA65_SPKI_PREFIX) {
        return Err(anyhow!(
            "unsupported or non-canonical certificate SPKI; expected RFC 9881 ML-DSA-65 (OID 2.16.840.1.101.3.4.3.18, absent parameters, 0 unused bits, 1952-byte key)"
        ));
    }

    let mut mldsa65 = [0u8; MLDSA65_PUBKEY_LEN];
    mldsa65.copy_from_slice(&spki_bytes[MLDSA65_SPKI_PREFIX.len()..]);
    Ok(mldsa65)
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
