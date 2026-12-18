//! Daemon composition and startup/shutdown lifecycle.
//!
//! Startup follows the normative order in `spec/SPEC.md` §8 (DEC-027):
//! state-root checks and single-instance lock -> config -> identity -> clock
//! sanity -> peer directory -> IPC server -> QUIC transport -> discovery and
//! event loop. Event routing and typed command scheduling live in
//! `event_loop.rs`.

mod candidates;
mod commands;
mod event_loop;
mod handler_lifecycle;
mod lockfile;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use commands::enrollment::{PeerEditWorker, spawn_peer_edit_worker};
use commands::{Counters, DaemonContext};
use event_loop::{EventLoopBudgets, EventLoopChannels, EventLoopInputs};
use handler_lifecycle::make_response_handler;
use lockfile::DaemonLock;
pub use lockfile::{
    MAX_LOCK_PID_BYTES, path_refers_to_same_file, pid_is_alive, try_lock_exclusive,
};

use crate::config::{AxonPaths, Config, CryptoPolicy};
use crate::discovery::{DiscoveryEvent, MdnsAdvertisement, run_mdns_discovery};
use crate::identity::Identity;
use crate::ipc::{IpcServer, IpcServerConfig};
use crate::manifest::ManifestCache;
use crate::message::AgentId;
use crate::peer_directory::{PeerDirectory, PeerStore};
use crate::request_broker::RequestBroker;
use crate::transport::{ConnectionManager, InboundReceiver, TransportConfig};

const MAX_CONNECTIONS: usize = 128;
const KEEPALIVE: Duration = Duration::from_secs(15);
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const INBOUND_READ_TIMEOUT: Duration = Duration::from_secs(10);
const INBOUND_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_IPC_CLIENTS: usize = 64;
const MAX_CLIENT_QUEUE: usize = 1024;
const MAX_INFLIGHT_SENDS: usize = 256;
const MAX_INFLIGHT_WHO_CAN: usize = 8;

/// Upper bound waiting for already-accepted peer edits to finish persisting
/// and tearing down connections before releasing the daemon lock.
const PEER_EDIT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Default)]
pub struct DaemonOptions {
    pub port: Option<u16>,
    pub disable_mdns: bool,
    pub pqc_only: bool,
    pub axon_root: Option<PathBuf>,
    pub cancel: Option<CancellationToken>,
    /// Overrides MAX_INFLIGHT_SENDS; intended for tests that need a small,
    /// deterministic saturation budget.
    pub max_inflight_sends: Option<usize>,
}

pub async fn run_daemon(opts: DaemonOptions) -> Result<()> {
    run_daemon_inner(
        opts,
        #[cfg(test)]
        None,
    )
    .await
}

#[cfg(test)]
pub(crate) async fn run_daemon_with_save_pause(
    opts: DaemonOptions,
    save_pause: Arc<crate::peer_directory::SavePause>,
) -> Result<()> {
    run_daemon_inner(opts, Some(save_pause)).await
}

struct ShutdownState {
    cancel: CancellationToken,
    peer_edit_worker: PeerEditWorker,
    directory: PeerDirectory,
    transport: ConnectionManager,
    send_tasks: JoinSet<()>,
    tasks: JoinSet<Result<()>>,
    ipc: IpcServer,
    daemon_lock: DaemonLock,
}

async fn run_daemon_inner(
    opts: DaemonOptions,
    #[cfg(test)] save_pause: Option<Arc<crate::peer_directory::SavePause>>,
) -> Result<()> {
    let paths = match opts.axon_root {
        Some(ref root) => AxonPaths::from_root(root.clone()),
        None => AxonPaths::discover()?,
    };
    paths.ensure_root_exists()?;
    paths.reject_legacy_peer_state()?;
    let daemon_lock = DaemonLock::acquire(&paths.daemon_lock)?;
    let config = Config::load(&paths.config).await?;
    let port = config.effective_port(opts.port);
    let crypto_policy = config.effective_crypto_policy(opts.pqc_only);
    let identity = Identity::load_or_generate(&paths)?;
    let local_agent_id = AgentId::parse(identity.agent_id())?;
    let local_pq_agent_id = AgentId::parse(identity.pq_agent_id())?;
    if crate::message::now_millis() == 0 {
        anyhow::bail!("system clock appears invalid; configure system time before starting AXON");
    }

    let cancel = opts.cancel.clone().unwrap_or_default();
    let start = Instant::now();
    let directory = load_directory(
        &paths,
        local_agent_id.clone(),
        local_pq_agent_id.clone(),
        #[cfg(test)]
        save_pause,
    )
    .await?;
    let (ipc, command_rx) = bind_ipc(&paths, &identity, &config, crypto_policy, start).await?;
    let broker = RequestBroker::new(local_agent_id.clone());
    let transport = bind_transport(
        port,
        crypto_policy,
        &identity,
        &cancel,
        &ipc,
        &broker,
        &directory,
    )
    .await?;

    let bound_port = transport.local_addr().map_or(port, |addr| addr.port());
    info!(
        agent_id = %local_agent_id,
        pq_agent_id = %local_pq_agent_id,
        port = bound_port,
        crypto_policy = %crypto_policy,
        "starting AXON daemon"
    );

    let (discovery_rx, mut tasks) = spawn_background_tasks(
        &opts,
        &local_agent_id,
        &local_pq_agent_id,
        crypto_policy,
        &identity,
        bound_port,
        cancel.clone(),
    );
    let ctx = DaemonContext {
        ipc: ipc.clone(),
        directory: directory.clone(),
        transport: transport.clone(),
        broker,
        local_agent_id,
        local_pq_agent_id,
        counters: Arc::new(Counters::default()),
        start,
        manifest_cache: ManifestCache::new(),
        who_can_gate: Arc::new(tokio::sync::Mutex::new(())),
    };
    let (peer_edit_tx, peer_edit_done_rx, peer_edit_worker) = spawn_peer_edit_worker(ctx.clone());
    let inputs = EventLoopInputs {
        ctx,
        cancel: cancel.clone(),
        channels: EventLoopChannels {
            command_rx,
            inbound_rx: subscribe_inbound_counted(&transport),
            pair_request_rx: transport.subscribe_pair_requests(),
            disconnect_rx: ipc.subscribe_disconnects(),
            discovery_rx,
            peer_edit_tx,
            peer_edit_done_rx,
        },
        budgets: EventLoopBudgets {
            send_budget: Arc::new(Semaphore::new(
                opts.max_inflight_sends.unwrap_or(MAX_INFLIGHT_SENDS),
            )),
            who_can_budget: Arc::new(Semaphore::new(MAX_INFLIGHT_WHO_CAN)),
        },
    };

    let send_tasks = event_loop::run(inputs, &mut tasks).await;
    shutdown_daemon(ShutdownState {
        cancel,
        peer_edit_worker,
        directory,
        transport,
        send_tasks,
        tasks,
        ipc,
        daemon_lock,
    })
    .await
}

async fn load_directory(
    paths: &AxonPaths,
    local_agent_id: AgentId,
    local_pq_agent_id: AgentId,
    #[cfg(test)] save_pause: Option<Arc<crate::peer_directory::SavePause>>,
) -> Result<PeerDirectory> {
    #[cfg(test)]
    let store = match save_pause {
        Some(pause) => PeerStore::with_save_pause(paths.peers.clone(), pause),
        None => PeerStore::new(paths.peers.clone()),
    };
    #[cfg(not(test))]
    let store = PeerStore::new(paths.peers.clone());
    PeerDirectory::load(local_agent_id, store)
        .await?
        .with_local_pq_id(local_pq_agent_id)
        .await
}

async fn bind_ipc(
    paths: &AxonPaths,
    identity: &Identity,
    config: &Config,
    crypto_policy: CryptoPolicy,
    start: Instant,
) -> Result<(IpcServer, mpsc::Receiver<crate::ipc::CommandEvent>)> {
    let ipc_config = IpcServerConfig {
        agent_id: identity.agent_id().to_string(),
        public_key: identity.public_key_base64().to_string(),
        pq_agent_id: Some(identity.pq_agent_id().to_string()),
        crypto_policy: Some(crypto_policy.as_str().to_string()),
        name: config.name.clone(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        max_client_queue: MAX_CLIENT_QUEUE,
        uptime_secs: Arc::new(move || start.elapsed().as_secs()),
    };
    IpcServer::bind(paths.socket.clone(), MAX_IPC_CLIENTS, ipc_config).await
}

struct TransportBindParams<'a> {
    port: u16,
    crypto_policy: CryptoPolicy,
    identity: &'a Identity,
    cancel: &'a CancellationToken,
    ipc: &'a IpcServer,
    broker: &'a RequestBroker,
    directory: &'a PeerDirectory,
}

async fn bind_transport(
    port: u16,
    crypto_policy: CryptoPolicy,
    identity: &Identity,
    cancel: &CancellationToken,
    ipc: &IpcServer,
    broker: &RequestBroker,
    directory: &PeerDirectory,
) -> Result<ConnectionManager> {
    bind_transport_inner(TransportBindParams {
        port,
        crypto_policy,
        identity,
        cancel,
        ipc,
        broker,
        directory,
    })
    .await
}

async fn bind_transport_inner(params: TransportBindParams<'_>) -> Result<ConnectionManager> {
    let response_handler = make_response_handler(params.ipc.clone(), params.broker.clone());
    let bind_addr = format!("0.0.0.0:{}", params.port)
        .parse()
        .context("invalid QUIC bind address")?;
    let config = TransportConfig {
        cancel: params.cancel.clone(),
        max_connections: MAX_CONNECTIONS,
        keepalive: KEEPALIVE,
        idle_timeout: IDLE_TIMEOUT,
        response_handler: Some(response_handler),
        inbound_read_timeout: INBOUND_READ_TIMEOUT,
        crypto_policy: params.crypto_policy,
    };
    match ConnectionManager::bind_cancellable(
        bind_addr,
        params.identity,
        params.directory.clone(),
        config,
    )
    .await
    {
        Ok(transport) => Ok(transport),
        Err(error) => {
            if let Err(cleanup_error) = params.ipc.shutdown().await {
                warn!(error = %cleanup_error, "failed cleaning IPC after transport startup error");
            }
            Err(error)
        }
    }
}

fn spawn_background_tasks(
    opts: &DaemonOptions,
    local_agent_id: &AgentId,
    local_pq_agent_id: &AgentId,
    crypto_policy: CryptoPolicy,
    identity: &Identity,
    bound_port: u16,
    cancel: CancellationToken,
) -> (Option<mpsc::Receiver<DiscoveryEvent>>, JoinSet<Result<()>>) {
    let mut tasks = JoinSet::new();
    tasks.spawn(wait_for_shutdown_signal(cancel.clone()));
    let discovery_rx = if opts.disable_mdns {
        None
    } else {
        let (discovery_tx, discovery_rx) = mpsc::channel(256);
        let advertisement = MdnsAdvertisement {
            agent_id: local_agent_id.clone(),
            pubkey: identity.public_key_base64().to_string(),
            pq_agent_id: Some(local_pq_agent_id.clone()),
            crypto_policy,
            port: bound_port,
        };
        tasks.spawn(run_mdns_discovery(advertisement, discovery_tx, cancel));
        Some(discovery_rx)
    };
    (discovery_rx, tasks)
}

async fn shutdown_daemon(mut state: ShutdownState) -> Result<()> {
    info!("shutting down AXON daemon");
    state.cancel.cancel();

    let edit_drain_error = state
        .peer_edit_worker
        .drain(PEER_EDIT_SHUTDOWN_TIMEOUT)
        .await;
    let saves_drained = state
        .directory
        .wait_pending_saves(Duration::from_secs(1))
        .await;

    state.transport.close_all().await;
    drain_join_set(&mut state.send_tasks, Duration::from_secs(2)).await;
    drain_join_set(&mut state.tasks, Duration::from_secs(2)).await;
    let cleanup_result = state.ipc.shutdown().await;
    if saves_drained {
        if let Err(err) = state.daemon_lock.release() {
            warn!(error = %err, "failed to remove daemon lock file");
        }
    } else {
        warn!(
            "a peer-store save is still in flight during shutdown; keeping daemon.pid flock held until process exit"
        );
        std::mem::forget(state.daemon_lock);
    }
    cleanup_result?;
    if let Some(err) = edit_drain_error {
        return Err(err);
    }
    info!("shutdown complete");
    Ok(())
}

async fn drain_join_set<T: 'static>(set: &mut JoinSet<T>, timeout: Duration) {
    let _ = tokio::time::timeout(timeout, async { while set.join_next().await.is_some() {} }).await;
    set.abort_all();
    while set.join_next().await.is_some() {}
}

/// Subscribe with inbound gap accounting so lagged evictions are visible.
fn subscribe_inbound_counted(transport: &ConnectionManager) -> InboundReceiver {
    transport.subscribe_inbound_counted()
}

#[cfg(unix)]
async fn wait_for_shutdown_signal(cancel: CancellationToken) -> Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut sigterm =
        signal(SignalKind::terminate()).context("failed to install SIGTERM handler")?;
    let mut sigint = signal(SignalKind::interrupt()).context("failed to install SIGINT handler")?;
    tokio::select! {
        _ = cancel.cancelled() => {}
        _ = sigterm.recv() => cancel.cancel(),
        _ = sigint.recv() => cancel.cancel(),
    }
    Ok(())
}

#[cfg(not(unix))]
async fn wait_for_shutdown_signal(cancel: CancellationToken) -> Result<()> {
    tokio::select! {
        _ = cancel.cancelled() => {}
        result = tokio::signal::ctrl_c() => result.context("failed to install Ctrl-C handler")?,
    }
    cancel.cancel();
    Ok(())
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;

#[cfg(test)]
#[path = "persistence_scheduling_tests.rs"]
mod persistence_scheduling_tests;
