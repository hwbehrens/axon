use tempfile::tempdir;

use super::*;

#[tokio::test]
async fn missing_config_uses_local_defaults() {
    let root = tempdir().expect("tempdir");

    let config = Config::load(&root.path().join("config.yaml"))
        .await
        .expect("load missing config");

    assert_eq!(config, Config::default());
    assert_eq!(config.effective_port(None), 7100);
}

#[tokio::test]
async fn config_contains_only_local_daemon_settings() {
    let root = tempdir().expect("tempdir");
    let path = root.path().join("config.yaml");
    tokio::fs::write(
        &path,
        "name: alice\nport: 7200\nadvertise_addr: alice.local:7200\n",
    )
    .await
    .expect("write config");

    let config = Config::load(&path).await.expect("load config");

    assert_eq!(config.name.as_deref(), Some("alice"));
    assert_eq!(config.port, Some(7200));
    assert_eq!(config.advertise_addr.as_deref(), Some("alice.local:7200"));
}

#[tokio::test]
async fn legacy_peer_entries_are_rejected_instead_of_imported() {
    let root = tempdir().expect("tempdir");
    let path = root.path().join("config.yaml");
    tokio::fs::write(
        &path,
        "peers:\n  - agent_id: ed25519.aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n    addr: 127.0.0.1:7100\n    pubkey: invalid\n",
    )
    .await
    .expect("write config");

    let error = Config::load(&path)
        .await
        .expect_err("legacy peers must fail closed");

    assert!(error.to_string().contains("Legacy `peers` entries"));
}

#[tokio::test]
async fn config_load_rejects_semantically_invalid_values() {
    let root = tempdir().expect("tempdir");
    let path = root.path().join("config.yaml");
    tokio::fs::write(&path, "port: 0\n")
        .await
        .expect("write config");
    let error = Config::load(&path)
        .await
        .expect_err("port 0 must not load as a valid config");
    assert!(format!("{error:#}").contains("port 0"), "error: {error:#}");

    tokio::fs::write(&path, "name: \"   \"\n")
        .await
        .expect("write config");
    let error = Config::load(&path)
        .await
        .expect_err("blank name must not load as a valid config");
    assert!(
        format!("{error:#}").contains("name must not be empty"),
        "error: {error:#}"
    );
}

#[test]
fn persisted_config_validate_accepts_defaults_and_boundaries() {
    PersistedConfig::default().validate().expect("defaults");
    PersistedConfig {
        name: Some("alice".to_string()),
        port: Some(1),
        advertise_addr: Some("alice.local:7100".to_string()),
    }
    .validate()
    .expect("boundary values");
}

#[tokio::test]
async fn save_persisted_config_replaces_atomically_and_leaves_no_temp_files() {
    let root = tempdir().expect("tempdir");
    let path = root.path().join("config.yaml");
    tokio::fs::write(&path, "name: old\n")
        .await
        .expect("seed config");
    let replacement = PersistedConfig {
        name: Some("new".to_string()),
        port: Some(7200),
        advertise_addr: None,
    };

    save_persisted_config(&path, &replacement)
        .await
        .expect("save config");

    assert_eq!(
        load_persisted_config(&path).await.expect("load config"),
        replacement
    );
    let leftovers: Vec<_> = std::fs::read_dir(root.path())
        .expect("read dir")
        .map(|entry| entry.expect("dir entry").file_name())
        .filter(|name| name != "config.yaml")
        .collect();
    assert!(
        leftovers.is_empty(),
        "atomic save must not leave temporary files: {leftovers:?}"
    );
}

#[tokio::test]
async fn parse_error_context_is_accurate_without_legacy_peers() {
    let root = tempdir().expect("tempdir");
    let path = root.path().join("config.yaml");
    tokio::fs::write(&path, "name: [unclosed\n")
        .await
        .expect("write config");

    let error = load_persisted_config(&path)
        .await
        .expect_err("invalid YAML must fail");
    assert!(
        !error.to_string().contains("Legacy `peers` entries"),
        "generic parse errors must not carry legacy-peer guidance: {error}"
    );
}

#[tokio::test]
async fn legacy_peer_hint_ignores_field_name_in_source_text() {
    let root = tempdir().expect("tempdir");
    let path = root.path().join("config.yaml");
    // The rendered parse error quotes this line, comment included.
    tokio::fs::write(&path, "port: nope # unknown field `peers`\n")
        .await
        .expect("write config");

    let error = load_persisted_config(&path)
        .await
        .expect_err("invalid port must fail");
    assert!(
        !error.to_string().contains("Legacy `peers` entries"),
        "hint must key on the structured error, not rendered text: {error}"
    );
}

#[tokio::test]
async fn duplicate_keys_are_rejected() {
    let root = tempdir().expect("tempdir");
    let path = root.path().join("config.yaml");
    tokio::fs::write(&path, "port: 7200\nport: 7300\n")
        .await
        .expect("write config");

    load_persisted_config(&path)
        .await
        .expect_err("duplicate keys must fail closed");
}

/// Pins every observable difference from `serde_yaml` 0.9 found by the
/// differential probe for the `serde-saphyr` swap (DEC-030), so a future
/// parser change surfaces here instead of in a user's `config.yaml`. `name`
/// and `port` values still pass through [`PersistedConfig::validate`];
/// `advertise_addr` has no semantic gate.
#[tokio::test]
async fn yaml_semantics_that_changed_with_the_parser_swap() {
    let alice_7200 = PersistedConfig {
        name: Some("alice".to_string()),
        port: Some(7200),
        advertise_addr: None,
    };
    let port_7200 = PersistedConfig {
        port: Some(7200),
        ..PersistedConfig::default()
    };
    let cases: [(&str, Option<PersistedConfig>); 8] = [
        // Previously rejected, now coerced or accepted.
        ("name: 'alice'\nport: \"7200\"\n", Some(alice_7200)),
        ("port: \"+7200\"\n", Some(port_7200.clone())),
        ("port: 7_200\n", Some(port_7200.clone())),
        ("\tport: 7200\n", Some(port_7200.clone())),
        ("<<: {port: 7200}\n", Some(port_7200)),
        ("null\n", Some(PersistedConfig::default())),
        // Previously the raw base64 text, now decoded.
        (
            "name: !!binary YWxpY2U=\n",
            Some(PersistedConfig {
                name: Some("alice".to_string()),
                ..PersistedConfig::default()
            }),
        ),
        // Previously loaded as port 7200, now refuses to load (fail closed).
        ("port: !!str 7200\n", None),
    ];

    let root = tempdir().expect("tempdir");
    let path = root.path().join("config.yaml");
    for (document, expected) in cases {
        tokio::fs::write(&path, document)
            .await
            .expect("write config");
        let loaded = load_persisted_config(&path).await;
        match expected {
            Some(expected) => {
                let config = loaded.unwrap_or_else(|err| panic!("{document:?} must load: {err}"));
                assert_eq!(config, expected, "{document:?}");
                config.validate().expect("coerced values pass validation");
            }
            None => {
                loaded.expect_err(&format!("{document:?} must be rejected"));
            }
        }
    }
}

#[tokio::test]
async fn persisted_config_roundtrips() {
    let root = tempdir().expect("tempdir");
    let path = root.path().join("config.yaml");
    let expected = PersistedConfig {
        name: Some("alice".to_string()),
        port: Some(7200),
        advertise_addr: Some("alice.local:7200".to_string()),
    };

    save_persisted_config(&path, &expected)
        .await
        .expect("save config");
    let loaded = load_persisted_config(&path).await.expect("load config");

    assert_eq!(loaded, expected);
}

#[test]
fn paths_separate_peer_store_from_legacy_cache() {
    let root = std::path::PathBuf::from("/tmp/axon-path-test");
    let paths = AxonPaths::from_root(root.clone());

    assert_eq!(paths.peers, root.join("peers.json"));
    assert_eq!(paths.legacy_known_peers, root.join("known_peers.json"));
}

#[test]
fn legacy_known_peers_file_is_reported() {
    let root = tempdir().expect("tempdir");
    let paths = AxonPaths::from_root(root.path().to_path_buf());
    std::fs::write(&paths.legacy_known_peers, b"[]").expect("write legacy file");

    let error = paths
        .reject_legacy_peer_state()
        .expect_err("legacy peer state must be rejected");

    assert!(error.to_string().contains("intentionally re-enroll"));
}

#[tokio::test]
async fn unreadable_config_fails_closed_instead_of_using_defaults() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    let root = tempdir().expect("tempdir");
    let path = root.path().join("config.yaml");
    fs::write(&path, "name: alice\n").expect("seed config");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).expect("chmod");
    // Root (and some sandboxes) bypass permission bits; skip when the
    // property cannot be exercised.
    if fs::read(&path).is_ok() {
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o644));
        return;
    }

    let result = load_persisted_config(&path).await;
    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o644));

    assert!(
        result.is_err(),
        "an unreadable config must fail closed, not silently use defaults"
    );
}

#[test]
fn ensure_root_exists_creates_and_secures_the_root() {
    let root = tempdir().expect("tempdir");
    let nested = root.path().join("axon-state");
    let paths = AxonPaths::from_root(nested.clone());

    paths.ensure_root_exists().expect("create missing root");
    assert!(nested.is_dir());
    let mode = fs::symlink_metadata(&nested).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700, "AXON root must be owner-only");

    // Idempotent on an existing directory.
    paths
        .ensure_root_exists()
        .expect("existing root stays acceptable");
}

#[test]
fn ensure_root_exists_rejects_symlinked_root() {
    let root = tempdir().expect("tempdir");
    let real = root.path().join("real");
    std::fs::create_dir_all(&real).expect("real dir");
    let link = root.path().join("link");
    std::os::unix::fs::symlink(&real, &link).expect("symlink");
    AxonPaths::from_root(link.clone())
        .ensure_root_exists()
        .expect_err("symlinked AXON root must be rejected");
}

#[test]
fn resolve_root_enforces_override_env_and_home_precedence() {
    let override_path = std::path::Path::new("/tmp/cli-override");

    // CLI override beats AXON_ROOT and HOME.
    let overridden =
        AxonPaths::resolve_root(Some(override_path), Some("/tmp/env-root"), Some("/home/u"))
            .expect("override wins");
    assert_eq!(overridden.root, override_path);

    // Non-blank AXON_ROOT beats HOME when no CLI override is present.
    let from_env =
        AxonPaths::resolve_root(None, Some("/tmp/env-root"), Some("/home/u")).expect("env wins");
    assert_eq!(from_env.root, std::path::Path::new("/tmp/env-root"));

    // Blank/whitespace AXON_ROOT falls through to HOME/.axon.
    let from_home = AxonPaths::resolve_root(None, Some("   \t"), Some("/home/u"))
        .expect("blank AXON_ROOT falls through to HOME");
    assert_eq!(from_home.root, std::path::Path::new("/home/u/.axon"));

    // Missing or empty HOME errors clearly when neither override nor AXON_ROOT is set.
    assert!(AxonPaths::resolve_root(None, None, None).is_err());
    assert!(AxonPaths::resolve_root(None, Some("  "), Some("")).is_err());
}

#[test]
fn persisted_config_validate_rejects_invalid_advertise_addr() {
    let bad = PersistedConfig {
        name: None,
        port: None,
        advertise_addr: Some("not-a-valid-locator".to_string()),
    };
    assert!(bad.validate().is_err());

    let port_zero = PersistedConfig {
        name: None,
        port: None,
        advertise_addr: Some("127.0.0.1:0".to_string()),
    };
    assert!(port_zero.validate().is_err());

    let valid = PersistedConfig {
        name: None,
        port: None,
        advertise_addr: Some("alice.tailnet:7100".to_string()),
    };
    assert!(valid.validate().is_ok());
}
