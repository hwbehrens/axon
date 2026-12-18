use std::env;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tracing::warn;

/// Transport cryptographic transition policy.
///
/// - [`CryptoPolicy::Hybrid`] (default): prefers hybrid post-quantum key
///   exchange (`X25519MLKEM768`) and hybrid PQC authentication while still
///   allowing rolling upgrades from classical peers.
/// - [`CryptoPolicy::PqcOnly`]: enforces post-quantum hybrid cryptography
///   exclusively and rejects classical-only key exchanges or peers, enabling
///   accelerated retirement of non-quantum methods.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CryptoPolicy {
    #[default]
    Hybrid,
    PqcOnly,
}

impl CryptoPolicy {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Hybrid => "hybrid",
            Self::PqcOnly => "pqc_only",
        }
    }
}

impl fmt::Display for CryptoPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for CryptoPolicy {
    type Err = anyhow::Error;

    fn from_str(input: &str) -> Result<Self> {
        match input.trim().to_ascii_lowercase().as_str() {
            "hybrid" => Ok(Self::Hybrid),
            "pqc_only" | "pqc-only" => Ok(Self::PqcOnly),
            other => {
                anyhow::bail!("invalid crypto_policy '{other}'; expected 'hybrid' or 'pqc_only'")
            }
        }
    }
}

/// Hard read cap on `config.yaml`. The schema holds only three short scalar
/// keys (`name`, `port`, `advertise_addr`), so 64 KiB leaves ample headroom
/// for comments while refusing unbounded reads on corrupt or hostile files.
pub const MAX_CONFIG_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone)]
pub struct AxonPaths {
    pub root: PathBuf,
    pub identity_key: PathBuf,
    pub identity_pub: PathBuf,
    pub pqc_identity_key: PathBuf,
    pub pqc_identity_pub: PathBuf,
    pub config: PathBuf,
    pub peers: PathBuf,
    pub legacy_known_peers: PathBuf,
    pub socket: PathBuf,
    /// Runtime single-instance lock file (`daemon.pid`).
    pub daemon_lock: PathBuf,
}

impl AxonPaths {
    pub fn discover_with_override(override_root: Option<&Path>) -> Result<Self> {
        let axon_root = env::var("AXON_ROOT").ok();
        let home = env::var("HOME").ok();
        Self::resolve_root(override_root, axon_root.as_deref(), home.as_deref())
    }

    pub fn discover() -> Result<Self> {
        let home = env::var("HOME").ok();
        Self::resolve_root(None, None, home.as_deref())
    }

    /// Pure state-root precedence resolver (`override_root` -> non-blank
    /// `AXON_ROOT` -> `$HOME/.axon`). Separated from `std::env::var` so
    /// precedence rules are testable without mutating process-wide
    /// environment state.
    pub(crate) fn resolve_root(
        override_root: Option<&Path>,
        axon_root_env: Option<&str>,
        home_env: Option<&str>,
    ) -> Result<Self> {
        if let Some(root) = override_root {
            return Ok(Self::from_root(root.to_path_buf()));
        }
        if let Some(root) = axon_root_env.filter(|value| !value.trim().is_empty()) {
            return Ok(Self::from_root(PathBuf::from(root)));
        }
        let home = home_env
            .filter(|value| !value.is_empty())
            .context("HOME is not set")?;
        Ok(Self::from_root(Path::new(home).join(".axon")))
    }

    pub fn from_root(root: PathBuf) -> Self {
        Self {
            identity_key: root.join("identity.key"),
            identity_pub: root.join("identity.pub"),
            pqc_identity_key: root.join("identity.pqc.key"),
            pqc_identity_pub: root.join("identity.pqc.pub"),
            config: root.join("config.yaml"),
            peers: root.join("peers.json"),
            legacy_known_peers: root.join("known_peers.json"),
            socket: root.join("axon.sock"),
            daemon_lock: root.join("daemon.pid"),
            root,
        }
    }

    pub fn ensure_root_exists(&self) -> Result<()> {
        match fs::symlink_metadata(&self.root) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    anyhow::bail!(
                        "AXON root directory is a symlink: {}. Remove it and restart.",
                        self.root.display()
                    );
                }
                if !metadata.file_type().is_dir() {
                    anyhow::bail!(
                        "AXON root path is not a directory: {}. Remove it and restart.",
                        self.root.display()
                    );
                }
                if metadata.permissions().mode() & 0o777 != 0o700 {
                    warn!(
                        root = %self.root.display(),
                        "normalizing existing AXON root permissions to 0700"
                    );
                }
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {
                fs::create_dir_all(&self.root).with_context(|| {
                    format!("failed to create AXON root: {}", self.root.display())
                })?;
            }
            Err(err) => {
                return Err(err).with_context(|| {
                    format!("failed to inspect AXON root: {}", self.root.display())
                });
            }
        }
        fs::set_permissions(&self.root, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("failed to secure AXON root: {}", self.root.display()))?;
        Ok(())
    }

    pub fn reject_legacy_peer_state(&self) -> Result<()> {
        if self.legacy_known_peers.exists() {
            anyhow::bail!(
                "unsupported legacy peer state at {}. Remove known_peers.json and intentionally re-enroll peers with `axon connect`.",
                self.legacy_known_peers.display()
            );
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Config {
    pub name: Option<String>,
    pub port: Option<u16>,
    pub advertise_addr: Option<String>,
    pub crypto_policy: Option<CryptoPolicy>,
}

impl Config {
    pub async fn load(path: &Path) -> Result<Self> {
        let persisted = load_persisted_config(path).await?;
        persisted
            .validate()
            .with_context(|| format!("invalid config: {}", path.display()))?;
        Ok(Self {
            name: persisted.name,
            port: persisted.port,
            advertise_addr: persisted.advertise_addr,
            crypto_policy: persisted.crypto_policy,
        })
    }

    pub fn effective_port(&self, cli_override: Option<u16>) -> u16 {
        cli_override.or(self.port).unwrap_or(7100)
    }

    pub fn effective_crypto_policy(&self, cli_pqc_only: bool) -> CryptoPolicy {
        if cli_pqc_only {
            CryptoPolicy::PqcOnly
        } else {
            self.crypto_policy.unwrap_or(CryptoPolicy::Hybrid)
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PersistedConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advertise_addr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crypto_policy: Option<CryptoPolicy>,
}

impl PersistedConfig {
    /// Semantic validation for values that deserialize successfully but would
    /// break daemon consumers (port 0 binds an ephemeral endpoint, an empty
    /// display name reaches mDNS/IPC views).
    pub fn validate(&self) -> Result<()> {
        if let Some(name) = &self.name
            && name.trim().is_empty()
        {
            anyhow::bail!("name must not be empty");
        }
        if self.port == Some(0) {
            anyhow::bail!(
                "port 0 is not valid; QUIC requires a non-zero port for peer connections"
            );
        }
        if let Some(addr) = &self.advertise_addr {
            crate::peer_directory::PeerLocator::parse(addr).with_context(|| {
                format!("invalid advertise_addr '{addr}'; expected host:port or ip:port")
            })?;
        }
        Ok(())
    }
}

pub async fn load_persisted_config(path: &Path) -> Result<PersistedConfig> {
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.file_type().is_file() => {
            anyhow::bail!(
                "refusing to load non-regular config file: {}",
                path.display()
            );
        }
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(PersistedConfig::default()),
        Err(err) => {
            return Err(err)
                .with_context(|| format!("failed to inspect config: {}", path.display()));
        }
    }
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(PersistedConfig::default()),
        Err(err) => {
            return Err(err).with_context(|| format!("failed to read config: {}", path.display()));
        }
    };
    let meta = file
        .metadata()
        .with_context(|| format!("failed to inspect config: {}", path.display()))?;
    if !meta.file_type().is_file() {
        anyhow::bail!(
            "refusing to load non-regular config file: {}",
            path.display()
        );
    }
    let mut bytes = Vec::new();
    file.take(MAX_CONFIG_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("failed to read config: {}", path.display()))?;
    if bytes.len() > MAX_CONFIG_BYTES {
        anyhow::bail!(
            "config file {} exceeds the {MAX_CONFIG_BYTES}-byte maximum",
            path.display()
        );
    }
    let raw = String::from_utf8(bytes)
        .with_context(|| format!("config file {} is not valid UTF-8", path.display()))?;
    serde_saphyr::from_str(&raw).map_err(|err| {
        let message = format!("failed to parse config: {}: {err}", path.display());
        // Only mention the legacy `peers` migration path when that is actually
        // what failed; generic YAML errors must not carry misleading guidance.
        // Match the structured error: the rendered message embeds source
        // lines, so any config whose text mentions the field would match.
        if is_legacy_peers_error(&err) {
            // The rendered error ends in an annotated source snippet, so the
            // hint goes on its own line rather than trailing the snippet.
            anyhow::anyhow!(
                "{message}\nLegacy `peers` entries are unsupported; re-enroll peers with `axon connect`."
            )
        } else {
            anyhow::anyhow!(message)
        }
    })
}

/// Whether parsing failed on the removed top-level `peers` field.
fn is_legacy_peers_error(err: &serde_saphyr::Error) -> bool {
    matches!(
        err.without_snippet(),
        serde_saphyr::Error::SerdeUnknownField { field, .. } if field == "peers"
    )
}

pub async fn save_persisted_config(path: &Path, config: &PersistedConfig) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create config directory: {}", parent.display()))?;
    }
    let serialized = serde_saphyr::to_string(config)
        .with_context(|| format!("failed to serialize config: {}", path.display()))?;

    // Temp-file + rename: a crash between write and replace must never leave a
    // truncated config.yaml, which the daemon would refuse on next startup.
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("config.yaml");
    let temp_path = path.with_file_name(format!(".{file_name}.{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| -> Result<()> {
        fs::write(&temp_path, serialized)
            .with_context(|| format!("failed to write config: {}", temp_path.display()))?;
        fs::rename(&temp_path, path).with_context(|| {
            format!(
                "failed to atomically replace config {} with {}",
                path.display(),
                temp_path.display()
            )
        })
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    result
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
