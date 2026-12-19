use super::*;
use crate::config::AxonPaths;
use std::path::PathBuf;
use tempfile::tempdir;

#[test]
fn derive_agent_id_is_40_chars_with_prefix() {
    let mut seed = [7u8; 32];
    let key = derive_public_key_from_seed(&seed).expect("derive pubkey");
    let id = derive_agent_id(&key);
    assert_eq!(id.len(), 40);
    assert!(id.starts_with("ed25519."));
    assert!(id[8..].chars().all(|c| c.is_ascii_hexdigit()));

    seed[0] = 8;
    let other = derive_public_key_from_seed(&seed).expect("derive other pubkey");
    assert_ne!(id, derive_agent_id(&other));
}

/// Pins seed -> public key -> Agent ID to literal values computed outside
/// this crate. RFC 8032 section 7.1 TEST 1 fixes the key pair; the Agent ID is
/// `ed25519.` + hex(SHA-256(public key)[..16]). A drift here would silently
/// rotate every Agent ID and invalidate every enrolled pin.
#[test]
fn derive_agent_id_matches_known_vector() {
    fn hex(text: &str) -> [u8; 32] {
        let mut bytes = [0u8; 32];
        for (byte, pair) in bytes.iter_mut().zip(text.as_bytes().chunks(2)) {
            *byte = u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap();
        }
        bytes
    }
    let seed = hex("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60");
    let public_key = hex("d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a");

    let derived_key = derive_public_key_from_seed(&seed).expect("derive RFC 8032 pubkey");

    assert_eq!(derived_key, public_key);
    assert_eq!(
        derive_agent_id(&derived_key),
        "ed25519.21fe31dfa154a261626bf854046fd227"
    );
    let advertised = "11qYAYKxCrfVS/7TyWQHOg7hcvPapiMlrwIaaPcHURo=";
    assert_eq!(STANDARD.encode(public_key), advertised);
    let agent_id = AgentId::from_pubkey_base64(advertised).expect("valid base64 public key");
    assert_eq!(
        agent_id.as_str(),
        "ed25519.21fe31dfa154a261626bf854046fd227"
    );
}

#[test]
fn derive_agent_id_is_deterministic() {
    let key = derive_public_key_from_seed(&[42u8; 32]).expect("derive pubkey");
    let id1 = derive_agent_id(&key);
    let id2 = derive_agent_id(&key);
    assert_eq!(id1, id2);
}

#[test]
fn load_or_generate_roundtrip_persists_identity() {
    let dir = tempdir().expect("tempdir");
    let paths = AxonPaths::from_root(PathBuf::from(dir.path()));

    let first = Identity::load_or_generate(&paths).expect("first load");
    let second = Identity::load_or_generate(&paths).expect("second load");

    assert_eq!(first.agent_id(), second.agent_id());
    assert_eq!(first.public_key_base64(), second.public_key_base64());
}

#[test]
fn private_key_file_permissions() {
    let dir = tempdir().expect("tempdir");
    let paths = AxonPaths::from_root(PathBuf::from(dir.path()));
    Identity::load_or_generate(&paths).expect("generate");

    let mode = fs::metadata(&paths.identity_key)
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[test]
fn existing_private_key_permissions_are_normalized() {
    let dir = tempdir().expect("tempdir");
    let paths = AxonPaths::from_root(PathBuf::from(dir.path()));
    paths.ensure_root_exists().expect("ensure root");

    let seed = [9u8; 32];
    fs::write(&paths.identity_key, STANDARD.encode(seed)).expect("write key");
    fs::set_permissions(&paths.identity_key, fs::Permissions::from_mode(0o644))
        .expect("set permissive mode");

    Identity::load_or_generate(&paths).expect("load existing key");

    let mode = fs::metadata(&paths.identity_key)
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[test]
fn public_key_file_is_valid_base64() {
    let dir = tempdir().expect("tempdir");
    let paths = AxonPaths::from_root(PathBuf::from(dir.path()));
    let identity = Identity::load_or_generate(&paths).expect("generate");

    let pub_b64 = fs::read_to_string(&paths.identity_pub).expect("read pub");
    let decoded = STANDARD.decode(pub_b64.trim()).expect("decode");
    assert_eq!(decoded.len(), 32);
    assert_eq!(decoded, identity.public_key_bytes());
}

#[test]
fn cert_generation_produces_material() {
    let dir = tempdir().expect("tempdir");
    let paths = AxonPaths::from_root(PathBuf::from(dir.path()));
    let identity = Identity::load_or_generate(&paths).expect("generate");
    let cert = identity.make_quic_certificate().expect("cert");

    assert!(!cert.cert_der.is_empty());
    assert!(!cert.key_der.is_empty());
}

#[test]
fn invalid_key_length_is_rejected() {
    let dir = tempdir().expect("tempdir");
    let paths = AxonPaths::from_root(PathBuf::from(dir.path()));
    paths.ensure_root_exists().expect("ensure root");

    let bad_b64 = STANDARD.encode([1u8; 16]);
    fs::write(&paths.identity_key, &bad_b64).expect("write bad key");

    let result = Identity::load_or_generate(&paths);
    assert!(result.is_err());
    let msg = result.unwrap_err().to_string();
    assert!(msg.contains("expected 32 decoded bytes"));
}

#[test]
fn legacy_raw_key_is_rejected() {
    let dir = tempdir().expect("tempdir");
    let paths = AxonPaths::from_root(PathBuf::from(dir.path()));
    paths.ensure_root_exists().expect("ensure root");

    let raw_seed = [7u8; 32];
    fs::write(&paths.identity_key, raw_seed).expect("write raw key");

    let result = Identity::load_or_generate(&paths);
    assert!(result.is_err());
    let msg = result.unwrap_err().to_string();
    assert!(msg.contains("invalid identity.key"));
}

#[test]
fn private_key_is_created_at_0600_before_any_bytes_exist() {
    // A test that only inspects the final mode cannot catch the
    // write-then-chmod window: the file must be restrictive from the moment
    // it exists (mode applies at open(2)), while it is still empty.
    let dir = tempdir().expect("tempdir");
    let path = PathBuf::from(dir.path()).join("identity.key");

    let file = create_private_key_file(&path).expect("create key file");
    let meta = file.metadata().expect("metadata");
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    assert_eq!(meta.len(), 0, "the file must be observed before content");
}

#[test]
fn private_key_creation_refuses_to_clobber_an_existing_key() {
    let dir = tempdir().expect("tempdir");
    let path = PathBuf::from(dir.path()).join("identity.key");
    fs::write(&path, "preexisting").expect("seed file");

    let err = write_seed_as_base64(&path, &[1u8; 32]).expect_err("clobber must fail");
    assert!(
        err.to_string().contains("failed to write private key"),
        "unexpected error: {err:#}"
    );
    assert_eq!(fs::read_to_string(&path).expect("read"), "preexisting");
}

#[test]
fn load_refuses_symlinked_identity_key() {
    let dir = tempdir().expect("tempdir");
    let paths = AxonPaths::from_root(PathBuf::from(dir.path()));
    paths.ensure_root_exists().expect("ensure root");

    let target = PathBuf::from(dir.path()).join("real-identity.key");
    fs::write(&target, STANDARD.encode([3u8; 32])).expect("seed target");
    std::os::unix::fs::symlink(&target, &paths.identity_key).expect("symlink");

    let err = Identity::load_or_generate(&paths).expect_err("symlink must be refused");
    assert!(
        err.to_string().contains("non-regular identity.key"),
        "unexpected error: {err:#}"
    );
}

#[test]
fn load_refuses_fifo_identity_key_without_blocking() {
    use std::time::Duration;

    let dir = tempdir().expect("tempdir");
    let paths = AxonPaths::from_root(PathBuf::from(dir.path()));
    paths.ensure_root_exists().expect("ensure root");
    let fifo_c =
        std::ffi::CString::new(paths.identity_key.to_str().expect("utf8 path")).expect("cstring");
    assert_eq!(
        unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) },
        0,
        "mkfifo fixture"
    );

    // Regression shape: an identity.key FIFO must be refused by the type
    // check, never opened (an open with no writer would block forever). The
    // timeout converts that hang into a test failure.
    let probe_paths = AxonPaths::from_root(PathBuf::from(dir.path()));
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(Identity::load_or_generate(&probe_paths).map(|_| ()));
    });
    let result = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("load must not hang on a FIFO identity.key");
    let err = result.expect_err("FIFO identity.key must be refused");
    assert!(
        err.to_string().contains("non-regular identity.key"),
        "unexpected error: {err:#}"
    );
}

#[test]
fn load_refuses_oversized_identity_key_before_decoding() {
    let dir = tempdir().expect("tempdir");
    let paths = AxonPaths::from_root(PathBuf::from(dir.path()));
    paths.ensure_root_exists().expect("ensure root");

    let oversized = "A".repeat(MAX_IDENTITY_KEY_BYTES + 1);
    fs::write(&paths.identity_key, oversized).expect("write oversized key");

    let err = Identity::load_or_generate(&paths).expect_err("oversized key must be refused");
    assert!(
        err.to_string().contains("exceeds the"),
        "oversized input must be refused before decoding, got: {err:#}"
    );
}

#[test]
fn inspect_identity_key_rejects_symlinks_and_oversized_files() {
    let dir = tempdir().expect("tempdir");
    let target = dir.path().join("real.key");
    let valid_b64 = STANDARD.encode([7u8; 32]);
    fs::write(&target, &valid_b64).expect("write target");

    let link = dir.path().join("symlink.key");
    std::os::unix::fs::symlink(&target, &link).expect("symlink");
    assert!(
        matches!(
            inspect_identity_key(&link).expect("inspect symlink"),
            IdentityKeyStatus::Invalid(reason) if reason.contains("not a regular file")
        ),
        "doctor inspection must reject symlinked identity.key"
    );

    let big = dir.path().join("big.key");
    fs::write(&big, "A".repeat(MAX_IDENTITY_KEY_BYTES + 1)).expect("write big");
    assert!(
        matches!(
            inspect_identity_key(&big).expect("inspect oversized"),
            IdentityKeyStatus::Invalid(reason) if reason.contains("exceeds")
        ),
        "doctor inspection must cap identity.key reads"
    );

    assert_eq!(
        inspect_identity_key(&target).expect("inspect valid"),
        IdentityKeyStatus::Valid
    );
    assert_eq!(
        inspect_identity_key(&dir.path().join("missing.key")).expect("inspect missing"),
        IdentityKeyStatus::Missing
    );
}

#[test]
fn identity_debug_redacts_private_seed() {
    let dir = tempdir().expect("tempdir");
    let paths = AxonPaths::from_root(PathBuf::from(dir.path()));
    paths.ensure_root_exists().expect("root");
    let seed = [0x42u8; 32];
    let seed_b64 = STANDARD.encode(seed);
    let mldsa_seed = [0x53u8; 32];
    let mldsa_seed_b64 = STANDARD.encode(mldsa_seed);
    fs::write(&paths.identity_key, &seed_b64).expect("write seed");
    fs::write(&paths.pqc_identity_key, &mldsa_seed_b64).expect("write pqc seed");

    let identity = Identity::load_or_generate(&paths).expect("load");
    let debug = format!("{identity:?}");
    assert!(debug.contains(identity.agent_id()));
    assert!(debug.contains(identity.pq_agent_id()));
    assert!(
        !debug.contains(&seed_b64)
            && !debug.contains(&mldsa_seed_b64)
            && !debug.contains("66, 66, 66")
            && !debug.contains("83, 83, 83"),
        "Debug output must never leak private seed material: {debug}"
    );
}

#[test]
fn hybrid_pqc_identity_persists_with_0600_key_and_deterministic_id() {
    let dir = tempdir().expect("tempdir");
    let paths = AxonPaths::from_root(PathBuf::from(dir.path()));

    let first = Identity::load_or_generate(&paths).expect("first load");
    let second = Identity::load_or_generate(&paths).expect("second load");

    assert!(first.pq_agent_id().starts_with("pq1."));
    assert_eq!(first.pq_agent_id(), second.pq_agent_id());
    assert_eq!(
        first.hybrid_public_key_base64(),
        second.hybrid_public_key_base64()
    );
    let mode = fs::metadata(&paths.pqc_identity_key)
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    let pub_b64 = fs::read_to_string(&paths.pqc_identity_pub).expect("read pqc pub");
    assert_eq!(pub_b64, first.hybrid_public_key_base64());
}
