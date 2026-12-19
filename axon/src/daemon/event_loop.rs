//! Main daemon event loop and unified typed IPC command scheduler.
//!
//! Every IPC command is scheduled in one exhaustive `match` on [`IpcCommand`]:
//! - Fast in-memory control commands (`status`, `peers`, `whoami`, `serve`,
//!   `reply`) run inline.
//! - Network-bound commands (`send`, `who_can`) acquire an unwind-safe
//!   [`Semaphore`] permit from their respective budgets and run on `send_tasks`.
//! - Persistent peer mutations (`add_peer`, `remove_peer`) enqueue onto one
//!   bounded FIFO worker (`peer_edit_tx`) so slow disk saves never stall
//!   unrelated clients; pipelined commands from the same client defer in FIFO
//!   order until that client's edit finishes.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::Value;
use tokio::sync::{Semaphore, broadcast, mpsc};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, trace, warn};
use uuid::Uuid;

use crate::discovery::DiscoveryEvent;
use crate::ipc::{
    CommandEvent, DaemonReply, IpcCommand, IpcErrorCode, IpcReplyKind, IpcSendKind, IpcServer,
};
use crate::manifest::Manifest;
use crate::message::{AgentId, Envelope};
use crate::peer_directory::OBSERVATION_STALE_TIMEOUT;
use crate::transport::{InboundReceiver, PairRequest};

use super::candidates::{
    CandidateBroadcast, flush_candidates, handle_pair_request, observe_and_publish,
};
use super::commands::enrollment::{PeerEdit, PeerEditJob};
use super::commands::{
    Counters, DaemonContext, broker_failure, capabilities, error_reply, peers, reserve_permit, send,
};
use super::handler_lifecycle::{reconcile_after_lag, release_lease_if_client_gone};

/// Maximum pipelined commands buffered for one client while its peer edit is
/// in flight. Bounds memory against a hostile client that pipelines without
/// awaiting replies.
const MAX_DEFERRED_PER_CLIENT: usize = 64;

pub(super) struct EventLoopChannels {
    pub(super) command_rx: mpsc::Receiver<CommandEvent>,
    pub(super) inbound_rx: InboundReceiver,
    pub(super) pair_request_rx: broadcast::Receiver<PairRequest>,
    pub(super) disconnect_rx: broadcast::Receiver<u64>,
    pub(super) discovery_rx: Option<mpsc::Receiver<DiscoveryEvent>>,
    pub(super) peer_edit_tx: mpsc::Sender<PeerEditJob>,
    pub(super) peer_edit_done_rx: mpsc::Receiver<u64>,
}

pub(super) struct EventLoopBudgets {
    pub(super) send_budget: Arc<Semaphore>,
    pub(super) who_can_budget: Arc<Semaphore>,
}

pub(super) struct EventLoopInputs {
    pub(super) ctx: DaemonContext,
    pub(super) cancel: CancellationToken,
    pub(super) channels: EventLoopChannels,
    pub(super) budgets: EventLoopBudgets,
}

struct SendRequest {
    to: AgentId,
    kind: IpcSendKind,
    payload: Value,
    timeout_secs: Option<u64>,
    ref_id: Option<Uuid>,
    req_id: Option<String>,
}

struct ReplyRequest {
    request_id: Uuid,
    peer: Option<AgentId>,
    kind: IpcReplyKind,
    payload: Value,
    req_id: Option<String>,
}

struct Scheduler {
    ctx: DaemonContext,
    budgets: EventLoopBudgets,
    peer_edit_tx: mpsc::Sender<PeerEditJob>,
    send_tasks: JoinSet<()>,
    /// Clients currently waiting for one in-flight peer edit on the FIFO worker.
    active_edit_clients: HashSet<u64>,
    /// Pipelined commands received from a client while its edit is in flight.
    deferred_by_client: HashMap<u64, VecDeque<CommandEvent>>,
}

impl Scheduler {
    fn new(
        ctx: DaemonContext,
        budgets: EventLoopBudgets,
        peer_edit_tx: mpsc::Sender<PeerEditJob>,
    ) -> Self {
        Self {
            ctx,
            budgets,
            peer_edit_tx,
            send_tasks: JoinSet::new(),
            active_edit_clients: HashSet::new(),
            deferred_by_client: HashMap::new(),
        }
    }

    async fn accept(&mut self, event: CommandEvent) {
        if !self.active_edit_clients.contains(&event.client_id) {
            self.dispatch(event).await;
            return;
        }
        let queue = self.deferred_by_client.entry(event.client_id).or_default();
        if queue.len() < MAX_DEFERRED_PER_CLIENT {
            queue.push_back(event);
            return;
        }
        let reply = DaemonReply::Error {
            ok: false,
            error: IpcErrorCode::SendCapacityExceeded,
            message: "too many commands queued behind an in-flight peer edit; retry shortly"
                .to_string(),
            req_id: event.command.req_id().map(str::to_string),
        };
        send_reply_logged(&self.ctx.ipc, event.client_id, &reply, "deferred overflow").await;
    }

    async fn on_edit_done(&mut self, client_id: u64) {
        self.active_edit_clients.remove(&client_id);
        if self.deferred_by_client.contains_key(&client_id)
            && !self
                .ctx
                .ipc
                .connected_client_ids()
                .await
                .contains(&client_id)
        {
            self.deferred_by_client.remove(&client_id);
            return;
        }
        while !self.active_edit_clients.contains(&client_id) {
            let next = self
                .deferred_by_client
                .get_mut(&client_id)
                .and_then(VecDeque::pop_front);
            let Some(event) = next else {
                self.deferred_by_client.remove(&client_id);
                break;
            };
            self.dispatch(event).await;
        }
    }

    fn on_client_disconnected(&mut self, client_id: u64) {
        self.deferred_by_client.remove(&client_id);
    }

    async fn retain_live_deferred(&mut self) {
        if self.deferred_by_client.is_empty() {
            return;
        }
        let live: HashSet<u64> = self
            .ctx
            .ipc
            .connected_client_ids()
            .await
            .into_iter()
            .collect();
        self.deferred_by_client
            .retain(|client_id, _| live.contains(client_id));
    }

    /// Single exhaustive scheduling switch for every typed IPC command.
    async fn dispatch(&mut self, event: CommandEvent) {
        let client_id = event.client_id;
        match event.command {
            IpcCommand::Send {
                to,
                kind,
                payload,
                timeout_secs,
                ref_id,
                req_id,
            } => {
                self.dispatch_send(
                    client_id,
                    SendRequest {
                        to,
                        kind,
                        payload,
                        timeout_secs,
                        ref_id,
                        req_id,
                    },
                )
                .await;
            }
            IpcCommand::WhoCan { query, req_id } => {
                self.dispatch_who_can(client_id, query, req_id).await;
            }
            IpcCommand::AddPeer {
                agent_id,
                token,
                req_id,
            } => {
                let edit = PeerEdit::Add {
                    agent_id,
                    token,
                    req_id: req_id.clone(),
                };
                self.enqueue_peer_edit(client_id, req_id, edit).await;
            }
            IpcCommand::RemovePeer { agent_id, req_id } => {
                let edit = PeerEdit::Remove {
                    agent_id,
                    req_id: req_id.clone(),
                };
                self.enqueue_peer_edit(client_id, req_id, edit).await;
            }
            IpcCommand::Serve { manifest, req_id } => {
                self.dispatch_serve(client_id, manifest, req_id).await;
            }
            IpcCommand::Reply {
                request_id,
                peer,
                kind,
                payload,
                req_id,
            } => {
                self.dispatch_reply(
                    client_id,
                    ReplyRequest {
                        request_id,
                        peer,
                        kind,
                        payload,
                        req_id,
                    },
                )
                .await;
            }
            IpcCommand::Peers { req_id } => {
                let reply = peers::handle_peers(&self.ctx, req_id).await;
                send_reply_logged(&self.ctx.ipc, client_id, &reply, "peers").await;
            }
            IpcCommand::Status { req_id } => {
                let reply = peers::handle_status(&self.ctx, req_id).await;
                send_reply_logged(&self.ctx.ipc, client_id, &reply, "status").await;
            }
            IpcCommand::Whoami { req_id } => {
                let reply = peers::handle_whoami(&self.ctx, req_id);
                send_reply_logged(&self.ctx.ipc, client_id, &reply, "whoami").await;
            }
        }
    }

    async fn dispatch_send(&mut self, client_id: u64, req: SendRequest) {
        match reserve_permit(
            &self.budgets.send_budget,
            IpcErrorCode::SendCapacityExceeded.message(),
            req.req_id.clone(),
        ) {
            Ok(permit) => {
                let ctx = self.ctx.clone();
                self.send_tasks.spawn(async move {
                    let _permit = permit;
                    let reply = send::handle(
                        &ctx,
                        req.to,
                        req.kind,
                        req.payload,
                        req.timeout_secs,
                        req.ref_id,
                        req.req_id,
                    )
                    .await;
                    send_reply_logged(&ctx.ipc, client_id, &reply, "send").await;
                });
            }
            Err(reply) => {
                send_reply_logged(&self.ctx.ipc, client_id, &reply, "send capacity").await;
            }
        }
    }

    async fn dispatch_who_can(
        &mut self,
        client_id: u64,
        query: Option<String>,
        req_id: Option<String>,
    ) {
        match reserve_permit(
            &self.budgets.who_can_budget,
            "too many concurrent who_can queries; retry shortly",
            req_id.clone(),
        ) {
            Ok(permit) => {
                let ctx = self.ctx.clone();
                self.send_tasks.spawn(async move {
                    let _permit = permit;
                    let reply = capabilities::handle(&ctx, query, req_id).await;
                    send_reply_logged(&ctx.ipc, client_id, &reply, "who_can").await;
                });
            }
            Err(reply) => {
                send_reply_logged(&self.ctx.ipc, client_id, &reply, "who_can capacity").await;
            }
        }
    }

    async fn dispatch_serve(
        &self,
        client_id: u64,
        manifest: Option<Manifest>,
        req_id: Option<String>,
    ) {
        let reply = match self.ctx.broker.register(client_id, manifest).await {
            Ok(()) => DaemonReply::Serving {
                ok: true,
                serving: true,
                req_id,
            },
            Err(err) => error_reply(broker_failure(err), req_id),
        };
        send_reply_logged(&self.ctx.ipc, client_id, &reply, "serve").await;
        release_lease_if_client_gone(&self.ctx.ipc, &self.ctx.broker, client_id).await;
    }

    async fn dispatch_reply(&self, client_id: u64, req: ReplyRequest) {
        let reply = match self
            .ctx
            .broker
            .reply(
                client_id,
                req.request_id,
                req.kind.as_message_kind(),
                req.payload,
                req.peer,
            )
            .await
        {
            Ok(()) => DaemonReply::Replied {
                ok: true,
                request_id: req.request_id,
                req_id: req.req_id,
            },
            Err(err) => error_reply(broker_failure(err), req.req_id),
        };
        send_reply_logged(&self.ctx.ipc, client_id, &reply, "reply").await;
    }

    async fn enqueue_peer_edit(&mut self, client_id: u64, req_id: Option<String>, edit: PeerEdit) {
        match self.peer_edit_tx.try_send(PeerEditJob { client_id, edit }) {
            Ok(()) => {
                self.active_edit_clients.insert(client_id);
            }
            Err(_) => {
                let reply = DaemonReply::Error {
                    ok: false,
                    error: IpcErrorCode::SendCapacityExceeded,
                    message: "too many peer updates queued; retry shortly".to_string(),
                    req_id,
                };
                send_reply_logged(&self.ctx.ipc, client_id, &reply, "peer-edit capacity").await;
            }
        }
    }
}

async fn send_reply_logged(
    ipc: &IpcServer,
    client_id: u64,
    reply: &DaemonReply,
    label: &'static str,
) {
    if let Err(err) = ipc.send_reply(client_id, reply).await {
        warn!(label, error = %err, "failed sending IPC reply");
    }
}

/// Run the main daemon event loop until shutdown cancellation or a fatal
/// channel close. Returns the in-flight `send_tasks` set for bounded drain;
/// drops `peer_edit_tx` on return so the FIFO peer-edit worker finishes all
/// accepted edits and exits cleanly.
pub(super) async fn run(inputs: EventLoopInputs, tasks: &mut JoinSet<Result<()>>) -> JoinSet<()> {
    let EventLoopInputs {
        ctx,
        cancel,
        mut channels,
        budgets,
    } = inputs;
    let mut stale_interval = tokio::time::interval(Duration::from_secs(5));
    stale_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut reconnect_interval = tokio::time::interval(Duration::from_secs(1));
    reconnect_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut candidate_broadcast = CandidateBroadcast::default();
    let mut scheduler = Scheduler::new(ctx.clone(), budgets, channels.peer_edit_tx);

    loop {
        let flush_at = candidate_broadcast.window.unwrap_or_else(Instant::now);
        tokio::select! {
            _ = cancel.cancelled() => {
                info!("shutdown signal received");
                break;
            }
            maybe_command = channels.command_rx.recv() => {
                let Some(command) = maybe_command else { break };
                scheduler.accept(command).await;
            }
            done_client = channels.peer_edit_done_rx.recv() => {
                let Some(client_id) = done_client else { break };
                scheduler.on_edit_done(client_id).await;
            }
            completed = scheduler.send_tasks.join_next(), if !scheduler.send_tasks.is_empty() => {
                if let Some(Err(err)) = completed {
                    warn!(error = %err, "IPC async command task panicked");
                }
            }
            inbound = channels.inbound_rx.recv() => {
                if !handle_inbound_recv(&ctx, inbound).await {
                    break;
                }
            }
            pair_request = channels.pair_request_rx.recv() => {
                if !handle_pair_request_recv(&ctx, pair_request, &mut candidate_broadcast).await {
                    break;
                }
            }
            event = recv_optional(&mut channels.discovery_rx), if channels.discovery_rx.is_some() => {
                if !handle_discovery_recv(&ctx, event, &mut candidate_broadcast).await {
                    channels.discovery_rx = None;
                }
            }
            disconnected = channels.disconnect_rx.recv() => {
                if !handle_disconnect_recv(&ctx, &mut scheduler, disconnected).await {
                    break;
                }
            }
            _ = tokio::time::sleep_until(flush_at.into()), if !candidate_broadcast.pending.is_empty() => {
                let queued = std::mem::take(&mut candidate_broadcast.pending);
                flush_candidates(&ctx.ipc, queued.into_values()).await;
            }
            _ = stale_interval.tick() => {
                expire_stale_candidates(&ctx).await;
            }
            _ = reconnect_interval.tick() => {
                ctx.transport.maintain().await;
            }
            completed = tasks.join_next(), if !tasks.is_empty() => {
                log_background_task_completion(completed);
            }
        }
    }

    scheduler.send_tasks
}

async fn handle_inbound_recv(
    ctx: &DaemonContext,
    inbound: std::result::Result<Arc<Envelope>, broadcast::error::RecvError>,
) -> bool {
    match inbound {
        Ok(envelope) => {
            handle_inbound(&ctx.ipc, &ctx.counters, &envelope).await;
            true
        }
        Err(broadcast::error::RecvError::Lagged(count)) => {
            warn!(
                count,
                dropped = ctx.transport.inbound_gap_count(),
                "inbound transport event gap; clients may have missed events"
            );
            reconcile_after_lag(&ctx.ipc, &ctx.broker).await;
            true
        }
        Err(broadcast::error::RecvError::Closed) => false,
    }
}

async fn handle_pair_request_recv(
    ctx: &DaemonContext,
    pair_request: std::result::Result<PairRequest, broadcast::error::RecvError>,
    candidate_broadcast: &mut CandidateBroadcast,
) -> bool {
    match pair_request {
        Ok(request) => {
            handle_pair_request(&ctx.directory, &ctx.ipc, request, candidate_broadcast).await;
            true
        }
        Err(broadcast::error::RecvError::Lagged(count)) => {
            warn!(
                count,
                "daemon lagged behind rejected handshake observations"
            );
            true
        }
        Err(broadcast::error::RecvError::Closed) => false,
    }
}

async fn recv_optional<T>(rx: &mut Option<mpsc::Receiver<T>>) -> Option<T> {
    match rx.as_mut() {
        Some(channel) => channel.recv().await,
        None => std::future::pending().await,
    }
}

async fn handle_discovery_recv(
    ctx: &DaemonContext,
    event: Option<DiscoveryEvent>,
    candidate_broadcast: &mut CandidateBroadcast,
) -> bool {
    match event {
        Some(DiscoveryEvent::Observed(observation)) => {
            observe_and_publish(&ctx.directory, &ctx.ipc, observation, candidate_broadcast).await;
            true
        }
        Some(DiscoveryEvent::Lost(id)) => {
            ctx.directory.remove_observation(&id).await;
            true
        }
        None => {
            warn!("discovery event channel closed; continuing without discovery");
            false
        }
    }
}

async fn handle_disconnect_recv(
    ctx: &DaemonContext,
    scheduler: &mut Scheduler,
    disconnected: std::result::Result<u64, broadcast::error::RecvError>,
) -> bool {
    match disconnected {
        Ok(client_id) => {
            scheduler.on_client_disconnected(client_id);
            ctx.broker.disconnect(client_id).await;
            true
        }
        Err(broadcast::error::RecvError::Lagged(count)) => {
            warn!(count, "IPC disconnect notifications lagged; reconciling");
            reconcile_after_lag(&ctx.ipc, &ctx.broker).await;
            scheduler.retain_live_deferred().await;
            true
        }
        Err(broadcast::error::RecvError::Closed) => false,
    }
}

async fn expire_stale_candidates(ctx: &DaemonContext) {
    let removed = ctx
        .directory
        .expire_observations(Instant::now(), OBSERVATION_STALE_TIMEOUT)
        .await;
    if !removed.is_empty() {
        debug!(count = removed.len(), "expired stale peer candidates");
    }
}

fn log_background_task_completion(
    completed: Option<std::result::Result<Result<()>, tokio::task::JoinError>>,
) {
    match completed {
        Some(Ok(Ok(()))) | None => {}
        Some(Ok(Err(err))) => warn!(error = %err, "daemon background task stopped"),
        Some(Err(err)) => warn!(error = %err, "daemon background task panicked"),
    }
}

async fn handle_inbound(ipc: &IpcServer, counters: &Counters, envelope: &Envelope) {
    counters.received.fetch_add(1, Ordering::Relaxed);
    let from = envelope.from.as_ref().map_or("unknown", AgentId::as_str);
    let kind = truncate(envelope.kind.as_str(), 64);
    info!(msg_id = %envelope.id, from, kind = %kind, "message received");
    let raw = envelope.payload.get();
    debug!(msg_id = %envelope.id, payload = %truncate(raw, 256), "message payload preview");
    trace!(msg_id = %envelope.id, payload = raw, "message payload");
    if let Err(err) = ipc.broadcast_inbound(envelope).await {
        warn!(error = %err, "failed broadcasting inbound message to IPC clients");
    }
}

pub(super) fn truncate(input: &str, max: usize) -> String {
    if input.len() <= max {
        input.to_string()
    } else {
        let boundary = input.floor_char_boundary(max);
        format!("{}…", &input[..boundary])
    }
}
