use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, anyhow};
#[cfg(feature = "generate-docs")]
use clap::CommandFactory;
use clap::{Parser, Subcommand};
use serde_json::{Value, json};
use tracing_subscriber::filter::Targets;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use axon::config::{AxonPaths, Config};
use axon::daemon::{DaemonOptions, run_daemon};
use axon::identity::Identity;
use axon::ipc::{IpcCommand, IpcSendKind};
use axon::message::AgentId;
use axon::peer_directory::PeerLocator;
use axon::peer_token;

use super::cli::ipc_client::{
    DaemonOutcome, PeerChangedReply, PeersReply, SendMessageReply, SendRequestReply, StatusReply,
    WhoamiReply, send_typed,
};
use super::{cli, doctor, examples};

#[derive(Debug, Parser)]
#[command(
    name = "axon",
    about = "AXON — Agent eXchange Over Network",
    version = env!("CARGO_PKG_VERSION"),
    propagate_version = true
)]
pub(crate) struct Cli {
    /// AXON state root directory (socket/identity/config/peers).
    /// Falls back to AXON_ROOT, then ~/.axon.
    #[arg(
        long = "state-root",
        visible_aliases = ["state", "root"],
        global = true,
        value_name = "DIR"
    )]
    pub state_root: Option<PathBuf>,

    /// Increase log verbosity (-v = debug, -vv = trace). Conflicts with --quiet.
    #[arg(long, short = 'v', global = true, action = clap::ArgAction::Count, conflicts_with = "quiet")]
    pub verbose: u8,

    /// Suppress per-message logs (warn-level only). Conflicts with -v.
    #[arg(long, short = 'q', global = true, conflicts_with = "verbose")]
    pub quiet: bool,

    #[command(subcommand)]
    command: Commands,
}

impl Cli {
    pub(crate) fn is_daemon(&self) -> bool {
        matches!(self.command, Commands::Daemon { .. })
    }
}

#[derive(Debug, Subcommand)]
pub(crate) enum Commands {
    /// Start the daemon (runs in foreground).
    Daemon {
        #[arg(long)]
        port: Option<u16>,
        /// Disable mDNS discovery (use enrolled peers' configured locators only).
        #[arg(long)]
        disable_mdns: bool,
        /// Enforce hybrid post-quantum cryptography exclusively, rejecting
        /// classical-only key exchanges and peers.
        #[arg(long)]
        pqc_only: bool,
    },
    /// Send a request to another agent and wait for a response.
    Request {
        #[arg(value_parser = parse_agent_id_arg)]
        agent_id: String,
        /// Timeout in seconds while waiting for a response.
        #[arg(
            long,
            value_name = "SECONDS",
            default_value_t = 30,
            value_parser = clap::value_parser!(u64).range(1..)
        )]
        timeout: u64,
        /// Text payload (sent as {"message":"<TEXT>"} on the wire).
        message: String,
    },
    /// Send a fire-and-forget message to another agent.
    Notify {
        #[arg(value_parser = parse_agent_id_arg)]
        agent_id: String,
        /// Parse payload as JSON (default sends literal text). Payload is sent as {"data": <value>}.
        #[arg(long)]
        json: bool,
        /// Payload data (sent as {"data":"<TEXT>"}, or {"data":<JSON>} with --json).
        data: String,
    },
    /// List discovered and connected peers.
    Peers {
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show daemon status.
    Status {
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Print this agent's identity.
    Identity {
        /// Print rich identity metadata as JSON.
        #[arg(long)]
        json: bool,
        /// Override address used for URI output (`host:port` or `ip:port`).
        #[arg(long, value_name = "ADDR")]
        addr: Option<String>,
        /// Print the legacy classical Ed25519 `axon://` URI instead of the
        /// default hybrid PQC `axon://pq1...` URI.
        #[arg(long)]
        legacy: bool,
    },
    /// Enroll an observed Agent ID or an `axon://` peer token.
    Connect { peer: String },
    /// Revoke an enrolled peer.
    Forget {
        #[arg(value_parser = parse_agent_id_arg)]
        agent_id: String,
    },
    /// Print running daemon identity and metadata via IPC.
    Whoami {
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Diagnose local AXON state and optionally apply safe repairs.
    Doctor(doctor::DoctorArgs),
    /// Read/write scalar config values.
    Config(cli::config_cmd::ConfigArgs),
    /// Print example interactions.
    Examples,
    /// Generate shell completions and man page (internal, for packaging).
    #[cfg(feature = "generate-docs")]
    #[command(hide = true)]
    GenDocs {
        /// Output directory (creates completions/ and man/ inside it).
        #[arg(long, value_name = "DIR")]
        out_dir: PathBuf,
    },
}

pub(crate) async fn run(cli: Cli) -> Result<ExitCode> {
    let Cli {
        state_root,
        verbose: _,
        quiet: _,
        command,
    } = cli;
    let resolve_paths = || AxonPaths::discover_with_override(state_root.as_deref());

    match command {
        Commands::Daemon {
            port,
            disable_mdns,
            pqc_only,
        } => {
            let paths = resolve_paths()?;
            run_daemon(DaemonOptions {
                port,
                disable_mdns,
                pqc_only,
                axon_root: Some(paths.root.clone()),
                cancel: None,
                max_inflight_sends: None,
            })
            .await?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::Request {
            agent_id,
            timeout,
            message,
        } => run_request(&resolve_paths()?, &agent_id, timeout, message).await,
        Commands::Notify {
            agent_id,
            json,
            data,
        } => run_notify(&resolve_paths()?, &agent_id, json, &data).await,
        Commands::Peers { json } => {
            run_renderable_ipc::<PeersReply>(
                &resolve_paths()?,
                &IpcCommand::Peers { req_id: None },
                json,
                cli::format::render_peers_human,
            )
            .await
        }
        Commands::Status { json } => {
            run_renderable_ipc::<StatusReply>(
                &resolve_paths()?,
                &IpcCommand::Status { req_id: None },
                json,
                cli::format::render_status_human,
            )
            .await
        }
        Commands::Whoami { json } => {
            run_renderable_ipc::<WhoamiReply>(
                &resolve_paths()?,
                &IpcCommand::Whoami { req_id: None },
                json,
                cli::format::render_whoami_human,
            )
            .await
        }
        Commands::Identity { json, addr, legacy } => {
            run_identity(&resolve_paths()?, json, addr.as_deref(), legacy).await
        }
        Commands::Connect { peer } => run_connect(&resolve_paths()?, peer).await,
        Commands::Forget { agent_id } => run_forget(&resolve_paths()?, &agent_id).await,
        Commands::Doctor(args) => run_doctor(&resolve_paths()?, &args).await,
        Commands::Config(args) => cli::config_cmd::run(&resolve_paths()?, args).await,
        Commands::Examples => {
            examples::print_annotated_examples();
            Ok(ExitCode::SUCCESS)
        }
        #[cfg(feature = "generate-docs")]
        Commands::GenDocs { out_dir } => {
            generate_docs(&out_dir)?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

async fn run_send_json<T: serde::de::DeserializeOwned>(
    paths: &AxonPaths,
    command: &IpcCommand,
    ok_exit_code: fn(&T) -> ExitCode,
) -> Result<ExitCode> {
    match send_typed::<T>(paths, command).await? {
        DaemonOutcome::Ok { raw, data } => {
            print_json_value(&raw)?;
            Ok(ok_exit_code(&data))
        }
        DaemonOutcome::Err { raw, exit_code } => {
            print_json_value(&raw)?;
            Ok(exit_code)
        }
    }
}

async fn run_request(
    paths: &AxonPaths,
    agent_id: &str,
    timeout: u64,
    message: String,
) -> Result<ExitCode> {
    let command = IpcCommand::Send {
        to: AgentId::parse(agent_id)?,
        kind: IpcSendKind::Request,
        payload: json!({ "message": message }),
        timeout_secs: Some(timeout),
        ref_id: None,
        req_id: None,
    };
    run_send_json::<SendRequestReply>(paths, &command, SendRequestReply::exit_code).await
}

async fn run_notify(paths: &AxonPaths, agent_id: &str, json: bool, data: &str) -> Result<ExitCode> {
    let parsed_data = parse_notify_payload(data, json)?;
    let command = IpcCommand::Send {
        to: AgentId::parse(agent_id)?,
        kind: IpcSendKind::Message,
        payload: json!({ "data": parsed_data }),
        timeout_secs: None,
        ref_id: None,
        req_id: None,
    };
    run_send_json::<SendMessageReply>(paths, &command, |_| ExitCode::SUCCESS).await
}

async fn run_renderable_ipc<T: serde::de::DeserializeOwned>(
    paths: &AxonPaths,
    command: &IpcCommand,
    json: bool,
    render_human: fn(&T) -> String,
) -> Result<ExitCode> {
    match send_typed::<T>(paths, command).await? {
        DaemonOutcome::Ok { raw, data } => {
            if json {
                print_json_value(&raw)?;
            } else {
                println!("{}", render_human(&data));
            }
            Ok(ExitCode::SUCCESS)
        }
        DaemonOutcome::Err { raw, exit_code } => {
            print_json_value(&raw)?;
            Ok(exit_code)
        }
    }
}

async fn run_identity(
    paths: &AxonPaths,
    json: bool,
    addr: Option<&str>,
    legacy: bool,
) -> Result<ExitCode> {
    let identity = Identity::load_or_generate(paths)?;
    let config = Config::load(&paths.config).await?;
    let port = config.effective_port(None);
    let addr = select_identity_addr(addr, config.advertise_addr.as_deref(), port)
        .context("failed to determine identity advertise address")?;
    let pq_uri = peer_token::encode_pq(identity.pq_agent_id(), &addr)
        .context("failed to construct hybrid PQC peer URI")?;
    let legacy_uri = peer_token::encode(identity.public_key_base64(), &addr)
        .context("failed to construct legacy peer URI")?;
    let primary_uri = if legacy { &legacy_uri } else { &pq_uri };
    if json {
        let (addr_host, addr_port) = split_addr_port(&addr)?;
        let rendered = cli::format::render_identity_json(cli::format::IdentityJsonFields {
            agent_id: identity.agent_id(),
            pq_agent_id: identity.pq_agent_id(),
            public_key: identity.public_key_base64(),
            addr: &addr_host,
            port: addr_port,
            uri: primary_uri,
            pq_uri: &pq_uri,
            legacy_uri: &legacy_uri,
        })?;
        println!("{rendered}");
    } else {
        println!("{}", cli::format::render_identity_human(primary_uri));
    }
    Ok(ExitCode::SUCCESS)
}

async fn run_connect(paths: &AxonPaths, peer: String) -> Result<ExitCode> {
    let (command, label) = if peer.starts_with("axon://") {
        let decoded = peer_token::decode(&peer).context("failed to parse peer token")?;
        (
            IpcCommand::AddPeer {
                agent_id: None,
                token: Some(peer),
                req_id: None,
            },
            decoded.agent_id.to_string(),
        )
    } else {
        let agent_id = AgentId::parse(&peer).context("failed to parse candidate Agent ID")?;
        (
            IpcCommand::AddPeer {
                agent_id: Some(agent_id.clone()),
                token: None,
                req_id: None,
            },
            agent_id.to_string(),
        )
    };
    match send_typed::<PeerChangedReply>(paths, &command).await? {
        DaemonOutcome::Ok { .. } => {
            println!("✓ Enrolled peer {label}");
            Ok(ExitCode::SUCCESS)
        }
        DaemonOutcome::Err { raw, exit_code } => {
            print_json_value(&raw)?;
            Ok(exit_code)
        }
    }
}

async fn run_forget(paths: &AxonPaths, agent_id: &str) -> Result<ExitCode> {
    let command = IpcCommand::RemovePeer {
        agent_id: AgentId::parse(agent_id)?,
        req_id: None,
    };
    match send_typed::<PeerChangedReply>(paths, &command).await? {
        DaemonOutcome::Ok { .. } => {
            println!("✓ Revoked peer {agent_id}");
            Ok(ExitCode::SUCCESS)
        }
        DaemonOutcome::Err { raw, exit_code } => {
            print_json_value(&raw)?;
            Ok(exit_code)
        }
    }
}

async fn run_doctor(paths: &AxonPaths, args: &doctor::DoctorArgs) -> Result<ExitCode> {
    let report = doctor::run(paths, args).await?;
    if args.json {
        let rendered =
            serde_json::to_string_pretty(&report).context("failed to encode doctor output")?;
        println!("{rendered}");
    } else {
        println!("{}", cli::format::render_doctor_human(&report));
    }
    Ok(if report.ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(2)
    })
}

fn print_json_value(value: &Value) -> Result<()> {
    println!("{}", cli::ipc_client::render_json(value)?);
    Ok(())
}

fn parse_notify_payload(data: &str, parse_json: bool) -> Result<Value> {
    if !parse_json {
        return Ok(json!(data));
    }
    serde_json::from_str(data).map_err(|err| anyhow!("invalid JSON for --json payload: {err}"))
}

#[cfg(feature = "generate-docs")]
fn generate_docs(out_dir: &std::path::Path) -> Result<()> {
    use clap_complete::{Shell, generate_to};
    use clap_mangen::Man;
    use std::fs;

    let completions_dir = out_dir.join("completions");
    let man_dir = out_dir.join("man");

    fs::create_dir_all(&completions_dir)
        .with_context(|| format!("failed to create {}", completions_dir.display()))?;
    fs::create_dir_all(&man_dir)
        .with_context(|| format!("failed to create {}", man_dir.display()))?;

    let mut cmd = Cli::command();
    let bin_name = cmd.get_name().to_string();

    for shell in [Shell::Bash, Shell::Zsh, Shell::Fish] {
        generate_to(shell, &mut cmd, &bin_name, &completions_dir)
            .with_context(|| format!("failed generating {shell:?} completion"))?;
    }

    let man = Man::new(Cli::command());
    let mut buffer: Vec<u8> = Vec::new();
    man.render(&mut buffer)
        .context("failed rendering man page")?;
    let man_path = man_dir.join("axon.1");
    fs::write(&man_path, &buffer)
        .with_context(|| format!("failed writing {}", man_path.display()))?;

    eprintln!(
        "Generated completions and man page in {}",
        out_dir.display()
    );
    Ok(())
}

fn build_log_filter(verbose: u8, quiet: bool, rust_log: Option<&str>) -> Targets {
    let level = if quiet {
        "warn"
    } else {
        match verbose {
            0 => "info",
            1 => "debug",
            _ => "trace",
        }
    };
    let default = format!("{level},mdns_sd=warn");
    rust_log
        .and_then(|spec| spec.parse().ok())
        .unwrap_or_else(|| default.parse().expect("valid default log filter"))
}

pub(crate) fn init_tracing(verbose: u8, quiet: bool) {
    let rust_log = std::env::var("RUST_LOG").ok();
    let filter = build_log_filter(verbose, quiet, rust_log.as_deref());
    // Logs go to stderr so stdout stays reserved for command output; otherwise
    // `-v` interleaves log lines with `--json` on machine-readable commands.
    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(std::io::stderr),
        )
        .try_init();
}

fn parse_agent_id_arg(input: &str) -> std::result::Result<String, String> {
    canonicalize_agent_id(input).ok_or_else(|| {
        format!("invalid agent_id '{input}'; expected pq1.<52 base32> or ed25519.<32 hex>")
    })
}

fn canonicalize_agent_id(input: &str) -> Option<String> {
    AgentId::parse(input).ok().map(|id| id.to_string())
}

fn select_identity_addr(
    addr_override: Option<&str>,
    advertise_addr: Option<&str>,
    port: u16,
) -> Result<String> {
    if let Some(addr) = addr_override {
        return normalize_addr(addr);
    }
    if let Some(addr) = advertise_addr {
        return normalize_addr(addr);
    }

    normalize_addr(&format!("{}:{port}", default_identity_host()))
}

fn normalize_addr(input: &str) -> Result<String> {
    let parsed = PeerLocator::parse(input)?;
    Ok(parsed.to_string())
}

fn split_addr_port(addr: &str) -> Result<(String, u16)> {
    let parsed = PeerLocator::parse(addr)?;
    match parsed {
        PeerLocator::Socket(socket) => Ok((socket.ip().to_string(), socket.port())),
        PeerLocator::Host { host, port } => Ok((host.into(), port)),
    }
}

fn default_identity_host() -> String {
    for key in ["HOSTNAME", "COMPUTERNAME"] {
        if let Ok(value) = std::env::var(key) {
            let value = value.trim();
            if !value.is_empty() && !value.contains(':') {
                return value.to_string();
            }
        }
    }

    "localhost".to_string()
}

#[cfg(test)]
#[path = "run_tests.rs"]
mod tests;
