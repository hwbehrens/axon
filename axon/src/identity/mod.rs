mod hybrid_cert;

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use anyhow::{Context, Result, anyhow};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ml_dsa::{ExpandedSigningKey, MlDsa65};
use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair, PKCS_ED25519};
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{Ed25519KeyPair, KeyPair as RingKeyPair};
use zeroize::Zeroizing;

use crate::config::AxonPaths;
use crate::message::AgentId;

pub use hybrid_cert::{
    ED25519_PUBKEY_LEN, ED25519_SIG_LEN, HYBRID_SIG_LEN, HYBRID_SPKI_PREFIX, HybridPublicKey,
    MLDSA65_PUBKEY_LEN, MLDSA65_SIG_LEN, encode_hybrid_spki, extract_hybrid_pubkey_from_cert_der,
    extract_subject_dn_from_cert_der,
};

#[derive(Clone)]
pub struct Identity {
    seed: Zeroizing<[u8; 32]>,
    public_key: [u8; 32],
    agent_id: String,
    public_key_base64: String,
    mldsa_seed: Zeroizing<[u8; 32]>,
    mldsa_public_key: [u8; MLDSA65_PUBKEY_LEN],
    pq_agent_id: String,
    hybrid_public_key_base64: String,
}

// Deliberately redact private seeds so key material never leaks into logs or
// panic output.
impl fmt::Debug for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Identity")
            .field("agent_id", &self.agent_id)
            .field("pq_agent_id", &self.pq_agent_id)
            .field("public_key_base64", &self.public_key_base64)
            .finish_non_exhaustive()
    }
}

// Deliberately not `Debug`: `key_der` holds the PKCS#8 private key and must
// never be formatted into a log line or panic message. Wiped on drop.
#[derive(Clone)]
pub struct QuicCertificate {
    pub cert_der: Vec<u8>,
    pub key_der: Zeroizing<Vec<u8>>,
}

/// Ephemeral self-signed composite Ed25519 + ML-DSA-65 X.509v3 certificate
/// paired with the zeroizable private signing seeds needed by TLS 1.3.
#[derive(Clone)]
pub struct HybridQuicCertificate {
    pub cert_der: Vec<u8>,
    pub ed25519_seed: Zeroizing<[u8; 32]>,
    pub ed25519_pubkey: [u8; ED25519_PUBKEY_LEN],
    pub mldsa65_seed: Zeroizing<[u8; 32]>,
    pub mldsa65_pubkey: [u8; MLDSA65_PUBKEY_LEN],
}

impl Identity {
    pub fn load_or_generate(paths: &AxonPaths) -> Result<Self> {
        paths.ensure_root_exists()?;

        let seed = load_or_generate_seed(&paths.identity_key)?;
        let public_key = derive_public_key_from_seed(&seed)?;
        let pubkey_b64 = STANDARD.encode(public_key);
        sync_public_key_file(&paths.identity_pub, &pubkey_b64)?;
        let agent_id = derive_agent_id(&public_key);

        let mldsa_seed = load_or_generate_seed(&paths.pqc_identity_key)?;
        let mldsa_public_key = derive_mldsa65_public_key_from_seed(&mldsa_seed)?;
        let pq_agent_id =
            AgentId::from_hybrid_pubkey_bytes(&public_key, &mldsa_public_key)?.to_string();
        let hybrid_blob = HybridPublicKey {
            ed25519: public_key,
            mldsa65: mldsa_public_key,
        }
        .to_blob();
        let hybrid_public_key_base64 = STANDARD.encode(&hybrid_blob);
        sync_public_key_file(&paths.pqc_identity_pub, &hybrid_public_key_base64)?;

        Ok(Self {
            seed,
            public_key,
            agent_id,
            public_key_base64: pubkey_b64,
            mldsa_seed,
            mldsa_public_key,
            pq_agent_id,
            hybrid_public_key_base64,
        })
    }

    pub fn agent_id(&self) -> &str {
        &self.agent_id
    }

    pub fn pq_agent_id(&self) -> &str {
        &self.pq_agent_id
    }

    pub fn public_key_base64(&self) -> &str {
        &self.public_key_base64
    }

    pub fn hybrid_public_key_base64(&self) -> &str {
        &self.hybrid_public_key_base64
    }

    pub fn public_key_bytes(&self) -> [u8; 32] {
        self.public_key
    }

    pub fn mldsa65_public_key_bytes(&self) -> &[u8; MLDSA65_PUBKEY_LEN] {
        &self.mldsa_public_key
    }

    pub fn make_hybrid_quic_certificate(&self) -> Result<HybridQuicCertificate> {
        let mldsa_sk = ExpandedSigningKey::<MlDsa65>::from_seed(&(*self.mldsa_seed).into());
        let cert_der = hybrid_cert::build_hybrid_self_signed_cert_der(
            &self.pq_agent_id,
            &self.seed,
            &self.public_key,
            &mldsa_sk,
            &self.mldsa_public_key,
        )?;
        Ok(HybridQuicCertificate {
            cert_der,
            ed25519_seed: self.seed.clone(),
            ed25519_pubkey: self.public_key,
            mldsa65_seed: self.mldsa_seed.clone(),
            mldsa65_pubkey: self.mldsa_public_key,
        })
    }

    pub fn make_quic_certificate(&self) -> Result<QuicCertificate> {
        let pkcs8 = Zeroizing::new(ed25519_pkcs8_v2(&self.seed, &self.public_key));

        // Borrow `pkcs8` directly so no unzeroized heap copy of the private
        // key DER is allocated for rcgen.
        let private_key_der = rustls::pki_types::PrivateKeyDer::Pkcs8(
            rustls::pki_types::PrivatePkcs8KeyDer::from(pkcs8.as_slice()),
        );
        let key_pair = KeyPair::from_der_and_sign_algo(&private_key_der, &PKCS_ED25519)
            .context("failed to build rcgen key pair")?;

        let mut params = CertificateParams::new(vec!["localhost".to_string()])
            .context("failed to create certificate params")?;
        params.distinguished_name = DistinguishedName::new();
        params
            .distinguished_name
            .push(DnType::CommonName, format!("axon-{}", self.agent_id));

        let cert = params
            .self_signed(&key_pair)
            .context("failed to build self-signed certificate")?;
        let cert_der = cert.der().to_vec();

        Ok(QuicCertificate {
            cert_der,
            key_der: pkcs8,
        })
    }
}

/// Hard cap on the encoded identity key. The canonical encoding is 44
/// base64 characters; the cap leaves generous headroom for surrounding
/// whitespace while refusing unbounded reads from a hostile or corrupted
/// file before any decoding happens.
const MAX_IDENTITY_KEY_BYTES: usize = 4096;

/// Read-only inspection outcome for `identity.key` shared by `axon doctor`.
///
/// Enforces the exact same symlink/FIFO/size-bound/UTF-8/seed-length
/// validation and zeroization as daemon startup without mutating disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdentityKeyStatus {
    Missing,
    Valid,
    Invalid(String),
}

/// Inspect `identity.key` with full daemon-parity hardening (refusing
/// symlinks, FIFOs, devices, and oversized files before reading; wiping key
/// bytes in memory on drop).
pub fn inspect_identity_key(path: &Path) -> Result<IdentityKeyStatus> {
    let file = match open_regular_key_file(path)? {
        KeyFileOpen::Missing => return Ok(IdentityKeyStatus::Missing),
        KeyFileOpen::NonRegular => {
            return Ok(IdentityKeyStatus::Invalid(format!(
                "identity.key is not a regular file: {}",
                path.display()
            )));
        }
        KeyFileOpen::Opened(file) => file,
    };
    let mut raw = Zeroizing::new(Vec::new());
    file.take(MAX_IDENTITY_KEY_BYTES as u64 + 1)
        .read_to_end(&mut raw)
        .with_context(|| format!("failed to read {}", path.display()))?;
    if raw.len() > MAX_IDENTITY_KEY_BYTES {
        return Ok(IdentityKeyStatus::Invalid(format!(
            "identity.key exceeds the {MAX_IDENTITY_KEY_BYTES}-byte maximum"
        )));
    }
    let Ok(text) = std::str::from_utf8(&raw) else {
        return Ok(IdentityKeyStatus::Invalid(
            "identity.key is non-UTF-8; expected base64 text".to_string(),
        ));
    };
    match decode_seed_from_base64_text(text, path) {
        Ok(_seed) => Ok(IdentityKeyStatus::Valid),
        Err(err) => Ok(IdentityKeyStatus::Invalid(err.to_string())),
    }
}

enum KeyFileOpen {
    Missing,
    NonRegular,
    Opened(File),
}

/// Open an existing `identity.key` without symlink/FIFO TOCTOU races using
/// `O_NOFOLLOW | O_NONBLOCK` and post-open `fstat` verification.
fn open_regular_key_file(path: &Path) -> Result<KeyFileOpen> {
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.file_type().is_file() => return Ok(KeyFileOpen::NonRegular),
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(KeyFileOpen::Missing),
        Err(err) => {
            return Err(err).with_context(|| format!("failed to inspect {}", path.display()));
        }
    }
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(KeyFileOpen::Missing),
        Err(err) if err.raw_os_error() == Some(libc::ELOOP) => return Ok(KeyFileOpen::NonRegular),
        Err(err) => return Err(err).with_context(|| format!("failed to read {}", path.display())),
    };
    let meta = file
        .metadata()
        .with_context(|| format!("failed to inspect {}", path.display()))?;
    if !meta.file_type().is_file() {
        return Ok(KeyFileOpen::NonRegular);
    }
    Ok(KeyFileOpen::Opened(file))
}

fn load_existing_seed(path: &Path) -> Result<Option<Zeroizing<[u8; 32]>>> {
    let file = match open_regular_key_file(path)? {
        KeyFileOpen::Missing => return Ok(None),
        KeyFileOpen::NonRegular => {
            anyhow::bail!(
                "refusing to load non-regular identity.key file: {}. \
                 Remove identity.key and identity.pub from this root to re-initialize identity.",
                path.display()
            );
        }
        KeyFileOpen::Opened(file) => file,
    };
    // fchmod on the verified open descriptor: immune to symlink swap TOCTOU.
    file.set_permissions(fs::Permissions::from_mode(0o600))
        .with_context(|| format!("failed to set key permissions: {}", path.display()))?;

    let mut raw = Zeroizing::new(Vec::new());
    file.take(MAX_IDENTITY_KEY_BYTES as u64 + 1)
        .read_to_end(&mut raw)
        .with_context(|| format!("failed to read {}", path.display()))?;
    if raw.len() > MAX_IDENTITY_KEY_BYTES {
        anyhow::bail!(
            "identity.key at {} exceeds the {MAX_IDENTITY_KEY_BYTES}-byte maximum; \
             refusing to decode. Remove identity.key and identity.pub from this root to re-initialize identity.",
            path.display()
        );
    }

    let text = std::str::from_utf8(&raw).map_err(|_| {
        anyhow!(
            "invalid identity.key format at {}: expected base64 text containing a 32-byte seed; \
             non-text key data is unsupported. \
             Remove identity.key and identity.pub from this root to re-initialize identity.",
            path.display()
        )
    })?;
    let seed = decode_seed_from_base64_text(text, path)?;
    Ok(Some(seed))
}

fn load_or_generate_seed(path: &Path) -> Result<Zeroizing<[u8; 32]>> {
    match load_existing_seed(path)? {
        Some(seed) => Ok(seed),
        None => {
            let mut seed = Zeroizing::new([0u8; 32]);
            SystemRandom::new()
                .fill(&mut *seed)
                .map_err(|_| anyhow!("failed to gather randomness"))?;
            write_seed_as_base64(path, &seed)?;
            Ok(seed)
        }
    }
}

fn derive_mldsa65_public_key_from_seed(seed: &[u8; 32]) -> Result<[u8; MLDSA65_PUBKEY_LEN]> {
    let sk = ExpandedSigningKey::<MlDsa65>::from_seed(&(*seed).into());
    let vk_bytes = sk.verifying_key().encode();
    let out: [u8; MLDSA65_PUBKEY_LEN] = vk_bytes
        .as_slice()
        .try_into()
        .map_err(|_| anyhow!("unexpected ML-DSA-65 verifying key length"))?;
    Ok(out)
}

fn derive_public_key_from_seed(seed: &[u8; 32]) -> Result<[u8; 32]> {
    let key_pair = Ed25519KeyPair::from_seed_unchecked(seed)
        .map_err(|_| anyhow!("failed to derive Ed25519 public key from seed"))?;
    let bytes: [u8; 32] = key_pair
        .public_key()
        .as_ref()
        .try_into()
        .map_err(|_| anyhow!("unexpected Ed25519 public key length"))?;
    Ok(bytes)
}

/// Ensure `identity.pub` holds `pubkey_b64` without following symlinks or
/// blocking on FIFOs. Skips disk writes when already up to date.
fn sync_public_key_file(path: &Path, pubkey_b64: &str) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.file_type().is_file() => {
            anyhow::bail!(
                "refusing to use non-regular identity.pub: {}",
                path.display()
            );
        }
        Ok(_) => {
            if let Ok(file) = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path)
                && file.metadata().is_ok_and(|m| m.file_type().is_file())
            {
                let mut existing = String::new();
                if file
                    .take((pubkey_b64.len() as u64).saturating_add(16))
                    .read_to_string(&mut existing)
                    .is_ok()
                    && existing == pubkey_b64
                {
                    return Ok(());
                }
            }
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => {
            return Err(err).with_context(|| format!("failed to inspect {}", path.display()));
        }
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o644)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .with_context(|| format!("failed to write public key: {}", path.display()))?;
    file.write_all(pubkey_b64.as_bytes())
        .with_context(|| format!("failed to write public key: {}", path.display()))?;
    Ok(())
}

fn decode_seed_from_base64_text(text: &str, path: &Path) -> Result<Zeroizing<[u8; 32]>> {
    let bytes = Zeroizing::new(STANDARD.decode(text.trim()).map_err(|err| {
        anyhow!(
            "invalid identity.key contents at {}: expected base64 text containing a 32-byte seed ({err}). \
             Remove identity.key and identity.pub from this root to re-initialize identity.",
            path.display()
        )
    })?);
    let seed: [u8; 32] = bytes.as_slice().try_into().map_err(|_| {
        anyhow!(
            "invalid identity.key length at {}: expected 32 decoded bytes, got {}. \
             Remove identity.key and identity.pub from this root to re-initialize identity.",
            path.display(),
            bytes.len()
        )
    })?;
    Ok(Zeroizing::new(seed))
}

fn write_seed_as_base64(path: &Path, seed: &[u8; 32]) -> Result<()> {
    let key_b64 = Zeroizing::new(STANDARD.encode(seed));
    let mut file = create_private_key_file(path)
        .with_context(|| format!("failed to write private key: {}", path.display()))?;
    file.write_all(key_b64.as_bytes())
        .with_context(|| format!("failed to write private key: {}", path.display()))?;
    file.sync_all()
        .with_context(|| format!("failed to sync private key: {}", path.display()))?;
    Ok(())
}

/// Create the private key file with mode 0600 applied at `open(2)` time and
/// `O_EXCL` semantics. Writing the seed first and chmod-ing afterwards (the
/// previous shape) left the seed readable at 0644 for a window under a
/// permissive umask; `create_new` also refuses to clobber an existing key.
fn create_private_key_file(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

/// PKCS#8 v2 (RFC 8410) wrapping of Ed25519 seed + public key for `rcgen` /
/// `rustls`.
fn ed25519_pkcs8_v2(seed: &[u8; 32], public_key: &[u8; 32]) -> Vec<u8> {
    let mut der = Vec::with_capacity(85);
    der.extend_from_slice(&[
        0x30, 0x53, // SEQUENCE, 83 bytes
        0x02, 0x01, 0x01, // INTEGER 1
        0x30, 0x05, // SEQUENCE, 5 bytes
        0x06, 0x03, 0x2b, 0x65, 0x70, // OID 1.3.101.112 (Ed25519)
        0x04, 0x22, // OCTET STRING, 34 bytes
        0x04, 0x20, // OCTET STRING, 32 bytes (the seed)
    ]);
    der.extend_from_slice(seed);
    der.extend_from_slice(&[
        0xa1, 0x23, // [1] EXPLICIT, 35 bytes
        0x03, 0x21, 0x00, // BIT STRING, 33 bytes (0 unused bits)
    ]);
    der.extend_from_slice(public_key);
    der
}

pub fn derive_agent_id(public_key: &[u8; 32]) -> String {
    AgentId::from_pubkey_bytes(public_key)
        .expect("Ed25519 public keys are exactly 32 bytes")
        .to_string()
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
