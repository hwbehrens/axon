use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, anyhow};
#[cfg(feature = "generate-docs")]
use clap::CommandFactory;
use clap::{Parser, Subcommand};
use serde_json::{Value, json};
use tracing_subscriber::EnvFilter;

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
        Commands::Daemon { port, disable_mdns } => {
            let paths = resolve_paths()?;
            run_daemon(DaemonOptions {
                port,
                disable_mdns,
                axon_root: Some(paths.root.clone()),
                cancel: None,
                max_inflight_sends: None,
            })
            .await?;
        }
        Commands::Request {
            agent_id,
            timeout,
            message,
        } => {
            let paths = resolve_paths()?;
            let to = AgentId::parse(&agent_id)?;
            let command = IpcCommand::Send {
                to,
                kind: IpcSendKind::Request,
                payload: json!({ "message": message }),
                timeout_secs: Some(timeout),
                ref_id: None,
                req_id: None,
            };
            return match send_typed::<SendRequestReply>(&paths, &command).await? {
                DaemonOutcome::Ok { raw, data } => {
                    print_json_value(&raw)?;
                    Ok(data.exit_code())
                }
                DaemonOutcome::Err { raw, exit_code } => {
                    print_json_value(&raw)?;
                    Ok(exit_code)
                }
            };
        }
        Commands::Notify {
            agent_id,
            json,
            data,
        } => {
            let paths = resolve_paths()?;
            let to = AgentId::parse(&agent_id)?;
            let parsed_data = parse_notify_payload(&data, json)?;
            let command = IpcCommand::Send {
                to,
                kind: IpcSendKind::Message,
                payload: json!({ "data": parsed_data }),
                timeout_secs: None,
                ref_id: None,
                req_id: None,
            };
            return match send_typed::<SendMessageReply>(&paths, &command).await? {
                DaemonOutcome::Ok { raw, .. } => {
                    print_json_value(&raw)?;
                    Ok(ExitCode::SUCCESS)
                }
                DaemonOutcome::Err { raw, exit_code } => {
                    print_json_value(&raw)?;
                    Ok(exit_code)
                }
            };
        }
        Commands::Peers { json } => {
            let paths = resolve_paths()?;
            return match send_typed::<PeersReply>(&paths, &IpcCommand::Peers { req_id: None })
                .await?
            {
                DaemonOutcome::Ok { raw, data } => {
                    if json {
                        print_json_value(&raw)?;
                    } else {
                        println!("{}", cli::format::render_peers_human(&data));
                    }
                    Ok(ExitCode::SUCCESS)
                }
                DaemonOutcome::Err { raw, exit_code } => {
                    print_json_value(&raw)?;
                    Ok(exit_code)
                }
            };
        }
        Commands::Status { json } => {
            let paths = resolve_paths()?;
            return match send_typed::<StatusReply>(&paths, &IpcCommand::Status { req_id: None })
                .await?
            {
                DaemonOutcome::Ok { raw, data } => {
                    if json {
                        print_json_value(&raw)?;
                    } else {
                        println!("{}", cli::format::render_status_human(&data));
                    }
                    Ok(ExitCode::SUCCESS)
                }
                DaemonOutcome::Err { raw, exit_code } => {
                    print_json_value(&raw)?;
                    Ok(exit_code)
                }
            };
        }
        Commands::Identity { json, addr } => {
            let paths = resolve_paths()?;
            let identity = Identity::load_or_generate(&paths)?;
            let config = Config::load(&paths.config).await?;
            let port = config.effective_port(None);
            let addr =
                select_identity_addr(addr.as_deref(), config.advertise_addr.as_deref(), port)
                    .context("failed to determine identity advertise address")?;
            let uri = peer_token::encode(identity.public_key_base64(), &addr)
                .context("failed to construct peer URI")?;
            if json {
                let (addr_host, addr_port) = split_addr_port(&addr)?;
                let rendered = cli::format::render_identity_json(
                    identity.agent_id(),
                    identity.public_key_base64(),
                    &addr_host,
                    addr_port,
                    &uri,
                )?;
                println!("{rendered}");
            } else {
                println!("{}", cli::format::render_identity_human(&uri));
            }
        }
        Commands::Connect { peer } => {
            let paths = resolve_paths()?;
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
                let agent_id =
                    AgentId::parse(&peer).context("failed to parse candidate Agent ID")?;
                (
                    IpcCommand::AddPeer {
                        agent_id: Some(agent_id.clone()),
                        token: None,
                        req_id: None,
                    },
                    agent_id.to_string(),
                )
            };
            return match send_typed::<PeerChangedReply>(&paths, &command).await? {
                DaemonOutcome::Ok { .. } => {
                    println!("✓ Enrolled peer {label}");
                    Ok(ExitCode::SUCCESS)
                }
                DaemonOutcome::Err { raw, exit_code } => {
                    print_json_value(&raw)?;
                    Ok(exit_code)
                }
            };
        }
        Commands::Forget { agent_id } => {
            let paths = resolve_paths()?;
            let command = IpcCommand::RemovePeer {
                agent_id: AgentId::parse(&agent_id)?,
                req_id: None,
            };
            return match send_typed::<PeerChangedReply>(&paths, &command).await? {
                DaemonOutcome::Ok { .. } => {
                    println!("✓ Revoked peer {agent_id}");
                    Ok(ExitCode::SUCCESS)
                }
                DaemonOutcome::Err { raw, exit_code } => {
                    print_json_value(&raw)?;
                    Ok(exit_code)
                }
            };
        }
        Commands::Whoami { json } => {
            let paths = resolve_paths()?;
            return match send_typed::<WhoamiReply>(&paths, &IpcCommand::Whoami { req_id: None })
                .await?
            {
                DaemonOutcome::Ok { raw, data } => {
                    if json {
                        print_json_value(&raw)?;
                    } else {
                        println!("{}", cli::format::render_whoami_human(&data));
                    }
                    Ok(ExitCode::SUCCESS)
                }
                DaemonOutcome::Err { raw, exit_code } => {
                    print_json_value(&raw)?;
                    Ok(exit_code)
                }
            };
        }
        Commands::Doctor(args) => {
            let paths = resolve_paths()?;
            let report = doctor::run(&paths, &args).await?;
            if args.json {
                let rendered = serde_json::to_string_pretty(&report)
                    .context("failed to encode doctor output")?;
                println!("{rendered}");
            } else {
                println!("{}", cli::format::render_doctor_human(&report));
            }
            if report.ok {
                return Ok(ExitCode::SUCCESS);
            }
            return Ok(ExitCode::from(2));
        }
        Commands::Config(args) => {
            let paths = resolve_paths()?;
            return cli::config_cmd::run(&paths, args).await;
        }
        Commands::Examples => {
            examples::print_annotated_examples();
        }
        #[cfg(feature = "generate-docs")]
        Commands::GenDocs { out_dir } => {
            generate_docs(&out_dir)?;
        }
    }

    Ok(ExitCode::SUCCESS)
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

pub(crate) fn init_tracing(verbose: u8, quiet: bool) {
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
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default));
    // Logs go to stderr so stdout stays reserved for command output; otherwise
    // `-v` interleaves log lines with `--json` on machine-readable commands.
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}

fn parse_agent_id_arg(input: &str) -> std::result::Result<String, String> {
    canonicalize_agent_id(input)
        .ok_or_else(|| format!("invalid agent_id '{input}'; expected format ed25519.<32 hex>"))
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
