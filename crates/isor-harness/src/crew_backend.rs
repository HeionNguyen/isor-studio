//! Composite `StudioCrewBackend` (`Clone + StudioBackendHandle`) combining [`SessionBackend`]
//! with [`McpSocketCluster`], [`AcpSessionPool`], and [`CrewRouter`] behind non-blocking
//! 3-lane foreground-pure dispatch (`AGENTS.md §3.1`, `§4.2`, `§4.3`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use isor_protocol::{
    AcpHarnessConfig, AcpHarnessKind, BackendEvent, CrewChatRequest, CrewRole, CrewTurnEvent,
    ProjectCommand, ProtocolError, QuickChoiceReply, RealtimeTelemetryReader, StudioBackendHandle,
    TurnId,
};
use isor_session::SessionBackend;
use tokio::task::JoinHandle;

use crate::acp_client::AcpCliProvider;
use crate::error::HarnessError;
use crate::mcp_server::McpSocketCluster;
use crate::pool::{AcpSessionPool, AcpSessionPoolConfig};
use crate::provider::AgentProvider;
use crate::router::{CrewRouter, TurnCancellationToken};

/// Bounded FIFO queue capacity for ordered harness switches and Studio Crew turns.
const ORCHESTRATOR_QUEUE_CAPACITY: usize = 64;

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn absolutize_dir(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    match std::env::current_dir() {
        Ok(cwd) => cwd.join(path),
        Err(_) => PathBuf::from("/tmp").join(path),
    }
}

fn resolve_default_project_cwd(session: &SessionBackend) -> PathBuf {
    if let Some(proj) = session.project_path() {
        return absolutize_dir(&proj);
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/tmp"))
}

fn resolve_default_mcp_bridge_exe() -> PathBuf {
    if let Ok(explicit) = std::env::var("ISOR_MCP_BRIDGE_EXE") {
        let p = PathBuf::from(explicit.trim());
        if p.is_absolute() {
            return p;
        }
    }
    if let Ok(cur_exe) = std::env::current_exe() {
        if let Some(parent) = cur_exe.parent() {
            let sibling_cli = parent.join("isor-cli");
            if sibling_cli.is_absolute() && sibling_cli.exists() {
                return sibling_cli;
            }
        }
        if cur_exe.is_absolute() {
            return cur_exe;
        }
    }
    PathBuf::from("/usr/bin/env")
}

/// Boot configuration for [`StudioCrewBackend`].
#[derive(Clone, Debug, Default)]
pub struct StudioCrewConfig {
    pub harness: AcpHarnessConfig,
    pub mcp_bridge_exe_abs: Option<PathBuf>,
    pub runtime_dir: Option<PathBuf>,
    pub warm_producer_on_boot: bool,
}

impl StudioCrewConfig {
    #[must_use]
    pub fn new(harness: AcpHarnessConfig) -> Self {
        Self {
            harness,
            mcp_bridge_exe_abs: None,
            runtime_dir: None,
            warm_producer_on_boot: false,
        }
    }

    #[must_use]
    pub fn with_mcp_bridge_exe(mut self, exe_abs: impl Into<PathBuf>) -> Self {
        self.mcp_bridge_exe_abs = Some(exe_abs.into());
        self
    }

    #[must_use]
    pub fn with_runtime_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.runtime_dir = Some(dir.into());
        self
    }

    #[must_use]
    pub const fn with_warm_producer_on_boot(mut self, warm: bool) -> Self {
        self.warm_producer_on_boot = warm;
        self
    }
}

enum OrchestratorOp {
    SwitchHarness(AcpHarnessKind),
    UpdateProjectCwd(PathBuf),
    RunTurn {
        turn_id: TurnId,
        req: CrewChatRequest,
        cancel_token: Arc<TurnCancellationToken>,
    },
}

struct ActiveClusterTurnGuard<'a> {
    active_turn_cell: &'a AtomicU64,
    turn_registry: &'a Mutex<BTreeMap<TurnId, Arc<TurnCancellationToken>>>,
    turn_id: TurnId,
}

impl<'a> ActiveClusterTurnGuard<'a> {
    fn enter(
        active_turn_cell: &'a AtomicU64,
        turn_registry: &'a Mutex<BTreeMap<TurnId, Arc<TurnCancellationToken>>>,
        turn_id: TurnId,
    ) -> Self {
        active_turn_cell.store(turn_id.as_u64(), Ordering::Release);
        Self {
            active_turn_cell,
            turn_registry,
            turn_id,
        }
    }
}

impl Drop for ActiveClusterTurnGuard<'_> {
    fn drop(&mut self) {
        let _ = self.active_turn_cell.compare_exchange(
            self.turn_id.as_u64(),
            0,
            Ordering::AcqRel,
            Ordering::Relaxed,
        );
        let mut reg = lock_unpoisoned(self.turn_registry);
        let _ = reg.remove(&self.turn_id);
    }
}

/// Non-cyclic inner orchestrator state shared via [`Weak`] with the background worker loop
/// so dropping all external [`StudioCrewBackend`] / [`CrewOrchestrator`] handles closes `op_tx`
/// and triggers full RAII subprocess + socket teardown without leaking `worker_task`.
struct CrewOrchestratorState {
    session: Arc<SessionBackend>,
    cluster: Mutex<Option<McpSocketCluster>>,
    sockets: [(CrewRole, PathBuf); 4],
    runtime_dir: PathBuf,
    cluster_active_turn: Arc<AtomicU64>,
    pool: Arc<AcpSessionPool>,
    router: Arc<CrewRouter>,
    staged_harness: Mutex<AcpHarnessKind>,
    turn_tokens: Arc<Mutex<BTreeMap<TurnId, Arc<TurnCancellationToken>>>>,
    is_shut_down: AtomicBool,
}

impl CrewOrchestratorState {
    fn cancel_turn(&self, turn_id: Option<TurnId>) {
        let tokens: Vec<Arc<TurnCancellationToken>> = {
            let guard = lock_unpoisoned(&self.turn_tokens);
            match turn_id {
                Some(id) => guard.get(&id).cloned().into_iter().collect(),
                None => guard.values().cloned().collect(),
            }
        };
        for token in tokens {
            token.cancel();
        }
        let active_raw = self.cluster_active_turn.load(Ordering::Acquire);
        let should_cancel_pool = match turn_id {
            None => true,
            Some(id) => active_raw != 0 && id.as_u64() == active_raw,
        };
        if should_cancel_pool {
            self.pool.cancel_all_active();
        }
    }

    async fn execute_op(&self, op: OrchestratorOp) {
        if self.is_shut_down.load(Ordering::Acquire) {
            return;
        }
        match op {
            OrchestratorOp::SwitchHarness(kind) => {
                let _ = self.pool.switch_harness(kind).await;
            }
            OrchestratorOp::UpdateProjectCwd(cwd_abs) => {
                let _ = self.pool.set_project_cwd(cwd_abs).await;
            }
            OrchestratorOp::RunTurn {
                turn_id,
                req,
                cancel_token,
            } => {
                let _turn_guard = ActiveClusterTurnGuard::enter(
                    &self.cluster_active_turn,
                    &self.turn_tokens,
                    turn_id,
                );

                let (_, initial_role, _) = CrewRouter::classify_request(&req);
                let res = self
                    .router
                    .execute_turn_with_cancel(turn_id, req, false, cancel_token)
                    .await;

                if let Err(err) = res {
                    let role_opt = match &err {
                        HarnessError::AcpSpawn { role, .. }
                        | HarnessError::AcpProtocol { role, .. }
                        | HarnessError::SessionClosed { role, .. } => Some(*role),
                        HarnessError::TurnCancelled { .. } => Some(initial_role),
                        _ => None,
                    };
                    let msg = err.to_string();
                    self.session
                        .emit_crew_turn_event(CrewTurnEvent::TurnFailed {
                            turn_id,
                            role: role_opt,
                            message: Arc::from(if msg.trim().is_empty() {
                                "Crew turn failed".to_owned()
                            } else {
                                msg
                            }),
                        });
                }
                self.session.emit_turn_completed(turn_id);
            }
        }
    }
}

async fn run_worker_loop(
    weak_state: Weak<CrewOrchestratorState>,
    op_rx: async_channel::Receiver<OrchestratorOp>,
) {
    while let Ok(op) = op_rx.recv().await {
        let Some(state) = weak_state.upgrade() else {
            break;
        };
        if state.is_shut_down.load(Ordering::Acquire) {
            break;
        }
        state.execute_op(op).await;
    }
}

/// Runtime coordinator owning [`McpSocketCluster`], [`AcpSessionPool`], [`CrewRouter`],
/// and the non-blocking background FIFO turn/harness worker loop.
pub struct CrewOrchestrator {
    state: Arc<CrewOrchestratorState>,
    op_tx: Mutex<Option<async_channel::Sender<OrchestratorOp>>>,
    worker_task: Mutex<Option<JoinHandle<()>>>,
    rt_handle: tokio::runtime::Handle,
}

impl CrewOrchestrator {
    async fn boot_internal(
        session: Arc<SessionBackend>,
        config: StudioCrewConfig,
        provider: Arc<dyn AgentProvider>,
    ) -> Result<Arc<Self>, HarnessError> {
        config.harness.validate()?;
        let rt_handle = tokio::runtime::Handle::try_current().map_err(|err| {
            HarnessError::InvalidSessionConfig(format!(
                "StudioCrewBackend::boot requires an active Tokio runtime: {err}"
            ))
        })?;

        let cluster = match config.runtime_dir {
            Some(dir) => McpSocketCluster::bind_in_dir(dir, Arc::clone(&session)).await?,
            None => McpSocketCluster::bind_temp(Arc::clone(&session)).await?,
        };

        let sockets = cluster.socket_paths().clone();
        let runtime_dir = cluster.runtime_dir().to_path_buf();
        let cluster_active_turn = cluster.active_turn_id_handle();
        let project_cwd_abs = resolve_default_project_cwd(&session);
        let mcp_bridge_exe_abs = config
            .mcp_bridge_exe_abs
            .unwrap_or_else(resolve_default_mcp_bridge_exe);

        let pool_cfg = match AcpSessionPoolConfig::new(
            config.harness.clone(),
            project_cwd_abs,
            mcp_bridge_exe_abs,
            sockets.clone(),
        ) {
            Ok(c) => c,
            Err(err) => {
                cluster.shutdown().await?;
                return Err(err);
            }
        };

        let initial_kind = config.harness.kind;
        if session.selected_harness() != initial_kind {
            let _ = session.send_command(ProjectCommand::SetAcpHarness(initial_kind));
        }

        let pool = Arc::new(AcpSessionPool::with_provider(pool_cfg, provider));
        if config.warm_producer_on_boot
            && let Err(err) = pool.warm_producer().await
        {
            let _ = pool.shutdown_all().await;
            let _ = cluster.shutdown().await;
            return Err(err);
        }

        let router = Arc::new(CrewRouter::new(Arc::clone(&session), Arc::clone(&pool)));
        let (op_tx, op_rx) = async_channel::bounded::<OrchestratorOp>(ORCHESTRATOR_QUEUE_CAPACITY);
        let turn_tokens: Arc<Mutex<BTreeMap<TurnId, Arc<TurnCancellationToken>>>> =
            Arc::new(Mutex::new(BTreeMap::new()));

        let state = Arc::new(CrewOrchestratorState {
            session,
            cluster: Mutex::new(Some(cluster)),
            sockets,
            runtime_dir,
            cluster_active_turn,
            pool,
            router,
            staged_harness: Mutex::new(initial_kind),
            turn_tokens,
            is_shut_down: AtomicBool::new(false),
        });

        let weak_for_worker = Arc::downgrade(&state);
        let worker = rt_handle.spawn(async move {
            run_worker_loop(weak_for_worker, op_rx).await;
        });

        Ok(Arc::new(Self {
            state,
            op_tx: Mutex::new(Some(op_tx)),
            worker_task: Mutex::new(Some(worker)),
            rt_handle,
        }))
    }

    #[must_use]
    pub fn pool(&self) -> &Arc<AcpSessionPool> {
        &self.state.pool
    }

    #[must_use]
    pub fn router(&self) -> &Arc<CrewRouter> {
        &self.state.router
    }

    #[must_use]
    pub const fn runtime_handle(&self) -> &tokio::runtime::Handle {
        &self.rt_handle
    }

    #[must_use]
    pub fn runtime_dir(&self) -> &Path {
        &self.state.runtime_dir
    }

    #[must_use]
    pub fn socket_path(&self, role: CrewRole) -> &Path {
        for (r, p) in &self.state.sockets {
            if *r == role {
                return p.as_path();
            }
        }
        self.state.sockets[0].1.as_path()
    }

    #[must_use]
    pub fn staged_harness_kind(&self) -> AcpHarnessKind {
        *lock_unpoisoned(&self.state.staged_harness)
    }

    /// Reads the currently active Studio Crew [`TurnId`] shared with [`McpSocketCluster`].
    #[must_use]
    pub fn active_cluster_turn_id(&self) -> Option<TurnId> {
        let raw = self.state.cluster_active_turn.load(Ordering::Acquire);
        (raw != 0).then(|| TurnId::new(raw))
    }

    fn enqueue_op(&self, op: OrchestratorOp) -> Result<(), ProtocolError> {
        if self.state.is_shut_down.load(Ordering::Acquire) {
            return Err(ProtocolError::ChannelClosed);
        }
        let guard = lock_unpoisoned(&self.op_tx);
        let Some(ref tx) = *guard else {
            return Err(ProtocolError::ChannelClosed);
        };
        tx.try_send(op).map_err(|err| match err {
            async_channel::TrySendError::Full(_) => ProtocolError::ChannelFull {
                capacity: ORCHESTRATOR_QUEUE_CAPACITY,
            },
            async_channel::TrySendError::Closed(_) => ProtocolError::ChannelClosed,
        })
    }

    pub fn enqueue_switch_harness(&self, kind: AcpHarnessKind) -> Result<(), ProtocolError> {
        {
            let mut staged = lock_unpoisoned(&self.state.staged_harness);
            *staged = kind;
        }
        self.cancel_turn(None);
        self.enqueue_op(OrchestratorOp::SwitchHarness(kind))
    }

    pub fn enqueue_project_cwd_update(&self, path: &Path) {
        let abs = absolutize_dir(path);
        let _ = self.enqueue_op(OrchestratorOp::UpdateProjectCwd(abs));
    }

    #[must_use]
    pub fn resolve_quick_choice(&self, reply: &QuickChoiceReply) -> bool {
        self.state
            .pool
            .resolve_quick_choice(reply.role, &reply.option_id)
    }

    pub fn cancel_turn(&self, turn_id: Option<TurnId>) {
        self.state.cancel_turn(turn_id);
    }

    pub async fn shutdown(&self) -> Result<(), HarnessError> {
        if self.state.is_shut_down.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        {
            let mut tx_guard = lock_unpoisoned(&self.op_tx);
            let _ = tx_guard.take();
        }
        self.cancel_turn(None);

        let worker_opt = {
            let mut guard = lock_unpoisoned(&self.worker_task);
            guard.take()
        };
        if let Some(worker) = worker_opt {
            let _ = worker.await;
        }

        self.state.cluster_active_turn.store(0, Ordering::Release);
        let pool_res = self.state.pool.shutdown_all().await;

        let cluster_opt = {
            let mut guard = lock_unpoisoned(&self.state.cluster);
            guard.take()
        };
        let cluster_res = match cluster_opt {
            Some(mut cluster) => cluster.shutdown_in_place().await,
            None => Ok(()),
        };

        pool_res?;
        cluster_res
    }
}

impl Drop for CrewOrchestrator {
    fn drop(&mut self) {
        self.state.is_shut_down.store(true, Ordering::Release);
        {
            let mut tx_guard = lock_unpoisoned(&self.op_tx);
            let _ = tx_guard.take();
        }
        self.state.cancel_turn(None);
        if let Some(worker) = lock_unpoisoned(&self.worker_task).take() {
            worker.abort();
        }
        self.state.cluster_active_turn.store(0, Ordering::Release);
        self.state.pool.abort_all_sync();
        let _ = lock_unpoisoned(&self.state.cluster).take();
    }
}

/// Production `StudioBackendHandle` wrapping [`SessionBackend`] + [`CrewOrchestrator`]
/// (`McpSocketCluster` + `AcpSessionPool` + 3-mode `CrewRouter`).
#[derive(Clone)]
pub struct StudioCrewBackend {
    session: Arc<SessionBackend>,
    orchestrator: Arc<CrewOrchestrator>,
}

impl StudioCrewBackend {
    /// Boots [`McpSocketCluster`] and [`AcpSessionPool`] backed by [`AcpCliProvider`] on the current Tokio runtime.
    pub async fn boot(
        session: Arc<SessionBackend>,
        config: StudioCrewConfig,
    ) -> Result<Self, HarnessError> {
        Self::boot_with_provider(session, config, Arc::new(AcpCliProvider::new())).await
    }

    /// Boots [`StudioCrewBackend`] with default configuration (`AcpHarnessKind::AgyAcp`).
    pub async fn boot_default(session: Arc<SessionBackend>) -> Result<Self, HarnessError> {
        Self::boot(session, StudioCrewConfig::default()).await
    }

    /// Boots [`StudioCrewBackend`] using an explicit [`AgentProvider`] implementation.
    pub async fn boot_with_provider(
        session: Arc<SessionBackend>,
        config: StudioCrewConfig,
        provider: Arc<dyn AgentProvider>,
    ) -> Result<Self, HarnessError> {
        let orchestrator =
            CrewOrchestrator::boot_internal(Arc::clone(&session), config, provider).await?;
        Ok(Self {
            session,
            orchestrator,
        })
    }

    #[must_use]
    pub const fn session_backend(&self) -> &Arc<SessionBackend> {
        &self.session
    }

    #[must_use]
    pub const fn orchestrator(&self) -> &Arc<CrewOrchestrator> {
        &self.orchestrator
    }

    #[must_use]
    pub fn pool(&self) -> &Arc<AcpSessionPool> {
        self.orchestrator.pool()
    }

    #[must_use]
    pub fn router(&self) -> &Arc<CrewRouter> {
        self.orchestrator.router()
    }

    #[must_use]
    pub fn socket_path(&self, role: CrewRole) -> &Path {
        self.orchestrator.socket_path(role)
    }

    #[must_use]
    pub fn runtime_dir(&self) -> &Path {
        self.orchestrator.runtime_dir()
    }

    #[must_use]
    pub fn active_pids(&self) -> Vec<(CrewRole, u32)> {
        self.orchestrator.pool().active_pids()
    }

    #[must_use]
    pub fn is_role_warm(&self, role: CrewRole) -> bool {
        self.orchestrator.pool().is_role_warm(role)
    }

    /// Pre-warms `@producer` on demand.
    pub async fn warm_producer(&self) -> Result<bool, HarnessError> {
        self.orchestrator.pool().warm_producer().await
    }

    /// Replaces the active [`AcpHarnessConfig`] and syncs `SessionBackend::selected_harness`.
    pub async fn set_harness_config(&self, cfg: AcpHarnessConfig) -> Result<(), HarnessError> {
        cfg.validate()?;
        let kind = cfg.kind;
        {
            let mut staged = lock_unpoisoned(&self.orchestrator.state.staged_harness);
            *staged = kind;
        }
        self.session
            .send_command(ProjectCommand::SetAcpHarness(kind))?;
        self.orchestrator.pool().set_harness_config(cfg).await
    }

    /// Gracefully shuts down all ACP role subprocesses and the 4-role `McpSocketCluster` with `0` orphan processes.
    pub async fn shutdown(&self) -> Result<(), HarnessError> {
        self.orchestrator.shutdown().await
    }
}

impl StudioBackendHandle for StudioCrewBackend {
    fn telemetry(&self) -> Arc<dyn RealtimeTelemetryReader> {
        self.session.telemetry()
    }

    fn send_command(&self, cmd: ProjectCommand) -> Result<(), ProtocolError> {
        match cmd {
            ProjectCommand::SetAcpHarness(kind) => {
                self.session
                    .send_command(ProjectCommand::SetAcpHarness(kind))?;
                self.orchestrator.enqueue_switch_harness(kind)
            }
            ProjectCommand::SelectQuickChoice(reply) => {
                self.session
                    .send_command(ProjectCommand::SelectQuickChoice(reply.clone()))?;
                let _ = self.orchestrator.resolve_quick_choice(&reply);
                Ok(())
            }
            ProjectCommand::CancelCrewTurn { turn_id } => {
                self.session
                    .send_command(ProjectCommand::CancelCrewTurn { turn_id })?;
                self.orchestrator.cancel_turn(turn_id);
                Ok(())
            }
            ProjectCommand::OpenProject { path } => {
                self.session
                    .send_command(ProjectCommand::OpenProject { path: path.clone() })?;
                self.orchestrator.enqueue_project_cwd_update(&path);
                Ok(())
            }
            other => self.session.send_command(other),
        }
    }

    fn submit_chat_turn(&self, req: CrewChatRequest) -> Result<TurnId, ProtocolError> {
        if req.prompt.trim().is_empty() {
            return Err(ProtocolError::InvalidCommand(
                "chat prompt must not be empty".to_owned(),
            ));
        }
        req.validate()?;
        if self.orchestrator.state.is_shut_down.load(Ordering::Acquire) {
            return Err(ProtocolError::BackendUnavailable(
                "Studio Crew backend is shut down".to_owned(),
            ));
        }

        let (initial_mode, initial_role, _) = CrewRouter::classify_request(&req);
        let harness = self.orchestrator.staged_harness_kind();
        let turn_id = self.session.allocate_turn_id();

        let cancel_token = Arc::new(TurnCancellationToken::new());
        {
            let mut guard = lock_unpoisoned(&self.orchestrator.state.turn_tokens);
            guard.insert(turn_id, Arc::clone(&cancel_token));
        }

        self.session.emit_turn_started(turn_id, initial_role);
        self.session
            .emit_crew_turn_event(CrewTurnEvent::TurnRouted {
                turn_id,
                mode: initial_mode,
                initial_role,
                harness,
            });

        if let Err(err) = self.orchestrator.enqueue_op(OrchestratorOp::RunTurn {
            turn_id,
            req,
            cancel_token,
        }) {
            let mut guard = lock_unpoisoned(&self.orchestrator.state.turn_tokens);
            let _ = guard.remove(&turn_id);
            self.session
                .emit_crew_turn_event(CrewTurnEvent::TurnFailed {
                    turn_id,
                    role: Some(initial_role),
                    message: Arc::from(err.to_string()),
                });
            self.session.emit_turn_completed(turn_id);
            return Err(err);
        }

        Ok(turn_id)
    }

    fn subscribe_events(&self) -> async_channel::Receiver<BackendEvent> {
        self.session.subscribe_events()
    }
}
