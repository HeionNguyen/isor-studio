//! Composite `StudioCrewBackend` (`Clone + StudioBackendHandle`) combining [`SessionBackend`]
//! with [`McpSocketCluster`], [`AcpSessionPool`], and [`CrewRouter`] behind non-blocking
//! 3-lane foreground-pure dispatch (`AGENTS.md §3.1`, `§4.2`, `§4.3`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak, mpsc};

use isor_catalog::{CatalogError, SampleCatalogDb, SampleIndexer};
use isor_protocol::{
    AcpHarnessConfig, AcpHarnessKind, BackendEvent, CatalogIndexStatus, CrewChatRequest, CrewRole,
    CrewTurnEvent, FormatError, JobId, ProjectCommand, ProtocolError, QuickChoiceReply,
    RealtimeTelemetryReader, SampleCatalogQuery, SampleCatalogState, StudioBackendHandle, TurnId,
};
use isor_session::SessionBackend;
use tokio::task::JoinHandle;

use crate::acp_client::AcpCliProvider;
use crate::catalog::McpCatalogStore;
use crate::error::HarnessError;
use crate::mcp_server::McpSocketCluster;
use crate::pool::{AcpSessionPool, AcpSessionPoolConfig};
use crate::provider::AgentProvider;
use crate::router::{CrewRouter, TurnCancellationToken};

/// Bounded FIFO queue capacity for ordered harness switches and Studio Crew turns.
const ORCHESTRATOR_QUEUE_CAPACITY: usize = 64;
/// Bounded FIFO queue capacity for background local sample catalog scan requests.
const CATALOG_SCAN_QUEUE_CAPACITY: usize = 32;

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

fn open_catalog_db(explicit_path: Option<&Path>) -> Result<SampleCatalogDb, HarnessError> {
    if let Some(path) = explicit_path {
        return Ok(SampleCatalogDb::open(path)?);
    }
    match SampleCatalogDb::open_default() {
        Ok(db) => Ok(db),
        Err(_) => Ok(SampleCatalogDb::open_in_memory()?),
    }
}

/// Boot configuration for [`StudioCrewBackend`].
#[derive(Clone, Debug, Default)]
pub struct StudioCrewConfig {
    pub harness: AcpHarnessConfig,
    pub mcp_bridge_exe_abs: Option<PathBuf>,
    pub runtime_dir: Option<PathBuf>,
    pub catalog_db_path: Option<PathBuf>,
    pub warm_producer_on_boot: bool,
}

impl StudioCrewConfig {
    #[must_use]
    pub fn new(harness: AcpHarnessConfig) -> Self {
        Self {
            harness,
            mcp_bridge_exe_abs: None,
            runtime_dir: None,
            catalog_db_path: None,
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
    pub fn with_catalog_db_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.catalog_db_path = Some(path.into());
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

#[derive(Clone)]
struct ActiveCatalogScan {
    job_id: Option<JobId>,
    cancel: Arc<AtomicBool>,
}

struct CatalogScanRequest {
    scan_seq: u64,
    job_id: Option<JobId>,
    cancel: Arc<AtomicBool>,
}

/// RAII cleanup guard ensuring every queued or active background catalog scan removes its
/// tracking entry and emits a terminal `is_scanning = false` update even on cancellation or error.
struct ActiveCatalogScanGuard {
    state: Arc<CrewOrchestratorState>,
    scan_seq: u64,
    removed: bool,
    emitted_terminal: bool,
}

impl ActiveCatalogScanGuard {
    fn new(state: Arc<CrewOrchestratorState>, scan_seq: u64) -> Self {
        Self {
            state,
            scan_seq,
            removed: false,
            emitted_terminal: false,
        }
    }

    /// Removes this scan from `active_catalog_scans` and returns `Some(next_job_id)` if another
    /// scan is still queued behind it, or `None` if no scans remain active.
    fn finish_and_peek_next(&mut self) -> Option<Option<JobId>> {
        let mut guard = lock_unpoisoned(&self.state.active_catalog_scans);
        let _ = guard.remove(&self.scan_seq);
        self.removed = true;
        guard.values().next().map(|entry| entry.job_id)
    }

    fn mark_terminal_emitted(&mut self) {
        self.emitted_terminal = true;
    }
}

impl Drop for ActiveCatalogScanGuard {
    fn drop(&mut self) {
        let has_remaining = {
            let mut guard = lock_unpoisoned(&self.state.active_catalog_scans);
            if !self.removed {
                let _ = guard.remove(&self.scan_seq);
                self.removed = true;
            }
            !guard.is_empty()
        };
        if !self.emitted_terminal
            && !has_remaining
            && !self.state.is_shut_down.load(Ordering::Acquire)
        {
            let fallback = {
                let db = lock_unpoisoned(&self.state.catalog_db);
                let indexed = db.sample_count().unwrap_or(0);
                let status = CatalogIndexStatus {
                    is_scanning: false,
                    active_job_id: None,
                    scanned_files: 0,
                    total_files: 0,
                    indexed_samples: indexed,
                    error_count: 0,
                    last_error: None,
                };
                db.catalog_state(status).ok()
            };
            if let Some(cat_state) = fallback {
                self.state.session.emit_sample_catalog_updated(cat_state);
            }
        }
    }
}

/// Non-cyclic inner orchestrator state shared via [`Weak`] with the background worker loops
/// so dropping all external [`StudioCrewBackend`] / [`CrewOrchestrator`] handles closes channels
/// and triggers full RAII subprocess, scan thread, and socket teardown without leaks.
struct CrewOrchestratorState {
    session: Arc<SessionBackend>,
    cluster: Mutex<Option<McpSocketCluster>>,
    sockets: [(CrewRole, PathBuf); 4],
    runtime_dir: PathBuf,
    cluster_active_turn: Arc<AtomicU64>,
    catalog_db: Arc<Mutex<SampleCatalogDb>>,
    catalog_db_path: Option<PathBuf>,
    catalog_store: Arc<McpCatalogStore>,
    active_catalog_scans: Mutex<BTreeMap<u64, ActiveCatalogScan>>,
    next_scan_seq: AtomicU64,
    pool: Arc<AcpSessionPool>,
    router: Arc<CrewRouter>,
    staged_harness: Mutex<AcpHarnessKind>,
    turn_tokens: Arc<Mutex<BTreeMap<TurnId, Arc<TurnCancellationToken>>>>,
    is_shut_down: AtomicBool,
}

impl CrewOrchestratorState {
    fn cancel_catalog_scan_by_job_id(&self, job_id: JobId) -> bool {
        let guard = lock_unpoisoned(&self.active_catalog_scans);
        let mut matched = false;
        for entry in guard.values() {
            if entry.job_id == Some(job_id) {
                entry.cancel.store(true, Ordering::Release);
                matched = true;
            }
        }
        matched
    }

    fn cancel_all_catalog_scans(&self) {
        let guard = lock_unpoisoned(&self.active_catalog_scans);
        for entry in guard.values() {
            entry.cancel.store(true, Ordering::Release);
        }
    }

    fn current_catalog_status(&self, db: &SampleCatalogDb) -> CatalogIndexStatus {
        let (is_scanning, active_job_id) = {
            let guard = lock_unpoisoned(&self.active_catalog_scans);
            match guard.values().next() {
                Some(entry) => (true, entry.job_id),
                None => (false, None),
            }
        };
        let indexed_samples = db.sample_count().unwrap_or(0);
        CatalogIndexStatus {
            is_scanning,
            active_job_id,
            scanned_files: 0,
            total_files: 0,
            indexed_samples,
            error_count: 0,
            last_error: None,
        }
    }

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

fn run_catalog_scan_worker(
    weak_state: Weak<CrewOrchestratorState>,
    scan_rx: mpsc::Receiver<CatalogScanRequest>,
) {
    while let Ok(req) = scan_rx.recv() {
        let Some(state) = weak_state.upgrade() else {
            break;
        };
        if state.is_shut_down.load(Ordering::Acquire) {
            break;
        }
        run_catalog_scan_request(state, req);
    }
}

fn run_catalog_scan_request(state: Arc<CrewOrchestratorState>, req: CatalogScanRequest) {
    let mut scan_guard = ActiveCatalogScanGuard::new(Arc::clone(&state), req.scan_seq);

    if req.cancel.load(Ordering::Acquire) || state.is_shut_down.load(Ordering::Acquire) {
        let next_queued = scan_guard.finish_and_peek_next();
        if next_queued.is_none() && !state.is_shut_down.load(Ordering::Acquire) {
            let cancelled_state = {
                let db = lock_unpoisoned(&state.catalog_db);
                let indexed = db.sample_count().unwrap_or(0);
                let status = CatalogIndexStatus {
                    is_scanning: false,
                    active_job_id: None,
                    scanned_files: 0,
                    total_files: 0,
                    indexed_samples: indexed,
                    error_count: 0,
                    last_error: None,
                };
                db.catalog_state(status).ok()
            };
            if let Some(cat_state) = cancelled_state {
                state.session.emit_sample_catalog_updated(cat_state);
            }
        }
        scan_guard.mark_terminal_emitted();
        return;
    }

    let folders_snapshot = {
        let db = lock_unpoisoned(&state.catalog_db);
        db.list_folders().unwrap_or_default()
    };

    let indexer = SampleIndexer::new();
    let scan_result: Result<
        (Vec<isor_protocol::SampleFolderSpec>, CatalogIndexStatus),
        CatalogError,
    > = if let Some(ref db_path) = state.catalog_db_path {
        // Open a dedicated WAL connection so concurrent FTS5 searches (`QuerySampleCatalog`
        // and `@sound` `catalog.search_samples`) never block on the background scan.
        match SampleCatalogDb::open(db_path) {
            Ok(mut scan_db) => {
                let report_res =
                    indexer.scan_catalog(&mut scan_db, req.job_id, &req.cancel, |status| {
                        if status.is_scanning
                            && !state.is_shut_down.load(Ordering::Acquire)
                            && let Ok(cat_state) =
                                SampleCatalogState::new(folders_snapshot.clone(), status)
                        {
                            state.session.emit_sample_catalog_updated(cat_state);
                        }
                    });
                let final_res = match report_res {
                    Ok(report) => match scan_db.list_folders() {
                        Ok(folders) => Ok((folders, report.status)),
                        Err(err) => Err(err),
                    },
                    Err(err) => Err(err),
                };
                let _ = scan_db.close();
                final_res
            }
            Err(err) => Err(err),
        }
    } else {
        let mut db = lock_unpoisoned(&state.catalog_db);
        let report_res = indexer.scan_catalog(&mut db, req.job_id, &req.cancel, |status| {
            if status.is_scanning
                && !state.is_shut_down.load(Ordering::Acquire)
                && let Ok(cat_state) = SampleCatalogState::new(folders_snapshot.clone(), status)
            {
                state.session.emit_sample_catalog_updated(cat_state);
            }
        });
        match report_res {
            Ok(report) => match db.list_folders() {
                Ok(folders) => Ok((folders, report.status)),
                Err(err) => Err(err),
            },
            Err(err) => Err(err),
        }
    };

    let next_queued = scan_guard.finish_and_peek_next();
    if !state.is_shut_down.load(Ordering::Acquire) {
        match (scan_result, next_queued) {
            (Ok((folders, status)), None) => {
                if let Ok(cat_state) = SampleCatalogState::new(folders, status) {
                    state.session.emit_sample_catalog_updated(cat_state);
                }
            }
            (Ok((folders, status)), Some(next_job_id)) => {
                let ongoing = CatalogIndexStatus {
                    is_scanning: true,
                    active_job_id: next_job_id,
                    scanned_files: status.scanned_files,
                    total_files: status.total_files,
                    indexed_samples: status.indexed_samples,
                    error_count: status.error_count,
                    last_error: status.last_error,
                };
                if let Ok(cat_state) = SampleCatalogState::new(folders, ongoing) {
                    state.session.emit_sample_catalog_updated(cat_state);
                }
            }
            (Err(err), None) => {
                let err_msg = err.to_string();
                let err_arc = (!err_msg.trim().is_empty()).then(|| Arc::<str>::from(err_msg));
                let err_state = {
                    let db = lock_unpoisoned(&state.catalog_db);
                    let indexed = db.sample_count().unwrap_or(0);
                    let status = CatalogIndexStatus {
                        is_scanning: false,
                        active_job_id: None,
                        scanned_files: 0,
                        total_files: 0,
                        indexed_samples: indexed,
                        error_count: 1,
                        last_error: err_arc,
                    };
                    db.catalog_state(status).ok()
                };
                if let Some(cat_state) = err_state {
                    state.session.emit_sample_catalog_updated(cat_state);
                }
            }
            (Err(_), Some(_)) => {}
        }
    }
    scan_guard.mark_terminal_emitted();
}

/// Runtime coordinator owning [`McpSocketCluster`], [`AcpSessionPool`], [`CrewRouter`],
/// the shared local [`SampleCatalogDb`], and non-blocking background workers.
pub struct CrewOrchestrator {
    state: Arc<CrewOrchestratorState>,
    op_tx: Mutex<Option<async_channel::Sender<OrchestratorOp>>>,
    worker_task: Mutex<Option<JoinHandle<()>>>,
    scan_tx: Mutex<Option<mpsc::SyncSender<CatalogScanRequest>>>,
    scan_worker: Mutex<Option<std::thread::JoinHandle<()>>>,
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

        let db = open_catalog_db(config.catalog_db_path.as_deref())?;
        let catalog_db_path = db.db_path().map(Path::to_path_buf);
        let catalog_db = Arc::new(Mutex::new(db));
        let catalog_store = Arc::new(McpCatalogStore::with_catalog_db(Arc::clone(&catalog_db)));

        let cluster = match config.runtime_dir {
            Some(dir) => {
                McpSocketCluster::bind_with_catalog(
                    dir,
                    Arc::clone(&session),
                    Arc::clone(&catalog_store),
                )
                .await?
            }
            None => {
                McpSocketCluster::bind_temp_with_catalog(
                    Arc::clone(&session),
                    Arc::clone(&catalog_store),
                )
                .await?
            }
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
            catalog_db,
            catalog_db_path,
            catalog_store,
            active_catalog_scans: Mutex::new(BTreeMap::new()),
            next_scan_seq: AtomicU64::new(1),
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
            scan_tx: Mutex::new(None),
            scan_worker: Mutex::new(None),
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

    /// Returns the shared local SQLite WAL + FTS5 [`SampleCatalogDb`] handle.
    #[must_use]
    pub fn catalog_db(&self) -> &Arc<Mutex<SampleCatalogDb>> {
        &self.state.catalog_db
    }

    /// Returns the shared [`McpCatalogStore`] wired to `@sound`'s MCP socket.
    #[must_use]
    pub fn catalog_store(&self) -> &Arc<McpCatalogStore> {
        &self.state.catalog_store
    }

    /// Returns a current [`SampleCatalogState`] snapshot from the local SQLite catalog.
    pub fn catalog_state(&self) -> Result<SampleCatalogState, ProtocolError> {
        let db = lock_unpoisoned(&self.state.catalog_db);
        let status = self.state.current_catalog_status(&db);
        db.catalog_state(status)
            .map_err(|err| ProtocolError::from(HarnessError::from(err)))
    }

    /// Returns `true` while any local sample catalog scan is queued or running.
    #[must_use]
    pub fn is_catalog_scan_active(&self) -> bool {
        !lock_unpoisoned(&self.state.active_catalog_scans).is_empty()
    }

    fn enqueue_catalog_scan(
        &self,
        job_id: Option<JobId>,
        supersede_untracked: bool,
    ) -> Result<(), ProtocolError> {
        if self.state.is_shut_down.load(Ordering::Acquire) {
            return Err(ProtocolError::BackendUnavailable(
                "Studio Crew backend is shut down".to_owned(),
            ));
        }

        let mut scan_tx_guard = lock_unpoisoned(&self.scan_tx);
        if self.state.is_shut_down.load(Ordering::Acquire) {
            return Err(ProtocolError::BackendUnavailable(
                "Studio Crew backend is shut down".to_owned(),
            ));
        }

        if scan_tx_guard.is_none() {
            let (tx, rx) = mpsc::sync_channel::<CatalogScanRequest>(CATALOG_SCAN_QUEUE_CAPACITY);
            let weak_state = Arc::downgrade(&self.state);
            let handle = std::thread::Builder::new()
                .name("isor-catalog-scan".to_owned())
                .spawn(move || run_catalog_scan_worker(weak_state, rx))
                .map_err(|err| {
                    ProtocolError::BackendUnavailable(format!(
                        "failed to spawn sample catalog scan worker: {err}"
                    ))
                })?;
            *lock_unpoisoned(&self.scan_worker) = Some(handle);
            *scan_tx_guard = Some(tx);
        }

        let scan_seq = self.state.next_scan_seq.fetch_add(1, Ordering::Relaxed);
        let cancel = Arc::new(AtomicBool::new(false));
        {
            let mut active = lock_unpoisoned(&self.state.active_catalog_scans);
            if supersede_untracked {
                for entry in active.values() {
                    if entry.job_id.is_none() {
                        entry.cancel.store(true, Ordering::Release);
                    }
                }
            }
            active.insert(
                scan_seq,
                ActiveCatalogScan {
                    job_id,
                    cancel: Arc::clone(&cancel),
                },
            );
        }

        // Emit the initial `is_scanning = true` update strictly BEFORE releasing the request
        // to the worker thread so a fast scan cannot emit `is_scanning = false` out of order.
        let initial_state = {
            let db = lock_unpoisoned(&self.state.catalog_db);
            let indexed = db.sample_count().unwrap_or(0);
            let status = CatalogIndexStatus {
                is_scanning: true,
                active_job_id: job_id,
                scanned_files: 0,
                total_files: 0,
                indexed_samples: indexed,
                error_count: 0,
                last_error: None,
            };
            db.catalog_state(status)
                .map_err(|err| ProtocolError::from(HarnessError::from(err)))
        };

        let initial_state = match initial_state {
            Ok(state) => state,
            Err(err) => {
                let _ = lock_unpoisoned(&self.state.active_catalog_scans).remove(&scan_seq);
                return Err(err);
            }
        };
        self.state
            .session
            .emit_sample_catalog_updated(initial_state);

        let send_res = match scan_tx_guard.as_ref() {
            Some(tx) => tx.try_send(CatalogScanRequest {
                scan_seq,
                job_id,
                cancel,
            }),
            None => Err(mpsc::TrySendError::Disconnected(CatalogScanRequest {
                scan_seq,
                job_id,
                cancel,
            })),
        };
        drop(scan_tx_guard);

        if let Err(err) = send_res {
            let has_remaining = {
                let mut active = lock_unpoisoned(&self.state.active_catalog_scans);
                let _ = active.remove(&scan_seq);
                !active.is_empty()
            };
            if !has_remaining && let Ok(corrected) = self.catalog_state() {
                self.state.session.emit_sample_catalog_updated(corrected);
            }
            return Err(match err {
                mpsc::TrySendError::Full(_) => ProtocolError::ChannelFull {
                    capacity: CATALOG_SCAN_QUEUE_CAPACITY,
                },
                mpsc::TrySendError::Disconnected(_) => ProtocolError::ChannelClosed,
            });
        }

        Ok(())
    }

    pub fn handle_add_sample_folder(&self, path: PathBuf) -> Result<(), ProtocolError> {
        if path.as_os_str().is_empty() || path.to_str().is_some_and(|s| s.trim().is_empty()) {
            return Err(ProtocolError::Format(FormatError::EmptyField {
                field: "sample_folder.path",
            }));
        }
        if self.state.is_shut_down.load(Ordering::Acquire) {
            return Err(ProtocolError::BackendUnavailable(
                "Studio Crew backend is shut down".to_owned(),
            ));
        }
        {
            let db = lock_unpoisoned(&self.state.catalog_db);
            let _ = db
                .add_folder(&path)
                .map_err(|err| ProtocolError::from(HarnessError::from(err)))?;
        }
        self.enqueue_catalog_scan(None, true)
    }

    pub fn handle_remove_sample_folder(&self, folder_id: String) -> Result<(), ProtocolError> {
        if folder_id.trim().is_empty() {
            return Err(ProtocolError::Format(FormatError::EmptyField {
                field: "sample_folder.folder_id",
            }));
        }
        if self.state.is_shut_down.load(Ordering::Acquire) {
            return Err(ProtocolError::BackendUnavailable(
                "Studio Crew backend is shut down".to_owned(),
            ));
        }
        let updated_state = {
            let db = lock_unpoisoned(&self.state.catalog_db);
            let _ = db
                .remove_folder(&folder_id)
                .map_err(|err| ProtocolError::from(HarnessError::from(err)))?;
            let status = self.state.current_catalog_status(&db);
            db.catalog_state(status)
                .map_err(|err| ProtocolError::from(HarnessError::from(err)))?
        };
        self.state
            .session
            .emit_sample_catalog_updated(updated_state);
        Ok(())
    }

    pub fn handle_rescan_sample_catalog(&self, job_id: Option<JobId>) -> Result<(), ProtocolError> {
        if let Some(id) = job_id
            && id.as_u64() == 0
        {
            return Err(ProtocolError::Format(FormatError::InvalidJobSpec(
                "rescan job_id must be >= 1",
            )));
        }
        self.enqueue_catalog_scan(job_id, true)
    }

    pub fn handle_query_sample_catalog(
        &self,
        query: SampleCatalogQuery,
    ) -> Result<(), ProtocolError> {
        query.validate()?;
        if self.state.is_shut_down.load(Ordering::Acquire) {
            return Err(ProtocolError::BackendUnavailable(
                "Studio Crew backend is shut down".to_owned(),
            ));
        }
        let weak_state = Arc::downgrade(&self.state);
        drop(self.rt_handle.spawn_blocking(move || {
            let Some(state) = weak_state.upgrade() else {
                return;
            };
            if state.is_shut_down.load(Ordering::Acquire) {
                return;
            }
            let search_res = {
                let db = lock_unpoisoned(&state.catalog_db);
                db.search(&query)
            };
            if state.is_shut_down.load(Ordering::Acquire) {
                return;
            }
            if let Ok(response) = search_res {
                state.session.emit_sample_search_results(response);
            }
        }));
        Ok(())
    }

    #[must_use]
    pub fn cancel_catalog_scan(&self, job_id: JobId) -> bool {
        self.state.cancel_catalog_scan_by_job_id(job_id)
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
        {
            let mut scan_tx_guard = lock_unpoisoned(&self.scan_tx);
            let _ = scan_tx_guard.take();
        }
        self.cancel_turn(None);
        self.state.cancel_all_catalog_scans();

        let worker_opt = {
            let mut guard = lock_unpoisoned(&self.worker_task);
            guard.take()
        };
        if let Some(worker) = worker_opt {
            let _ = worker.await;
        }

        let scan_worker_opt = {
            let mut guard = lock_unpoisoned(&self.scan_worker);
            guard.take()
        };
        if let Some(scan_worker) = scan_worker_opt {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = scan_worker.join();
            })
            .await;
        }
        lock_unpoisoned(&self.state.active_catalog_scans).clear();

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
        {
            let mut scan_tx_guard = lock_unpoisoned(&self.scan_tx);
            let _ = scan_tx_guard.take();
        }
        self.state.cancel_turn(None);
        self.state.cancel_all_catalog_scans();
        if let Some(worker) = lock_unpoisoned(&self.worker_task).take() {
            worker.abort();
        }
        self.state.cluster_active_turn.store(0, Ordering::Release);
        self.state.pool.abort_all_sync();
        let _ = lock_unpoisoned(&self.state.cluster).take();
        if let Some(scan_worker) = lock_unpoisoned(&self.scan_worker).take() {
            let _ = scan_worker.join();
        }
        lock_unpoisoned(&self.state.active_catalog_scans).clear();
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
    pub fn catalog_db(&self) -> &Arc<Mutex<SampleCatalogDb>> {
        self.orchestrator.catalog_db()
    }

    #[must_use]
    pub fn catalog_store(&self) -> &Arc<McpCatalogStore> {
        self.orchestrator.catalog_store()
    }

    pub fn catalog_state(&self) -> Result<SampleCatalogState, ProtocolError> {
        self.orchestrator.catalog_state()
    }

    #[must_use]
    pub fn is_catalog_scan_active(&self) -> bool {
        self.orchestrator.is_catalog_scan_active()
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
            ProjectCommand::AddSampleFolder { path } => {
                self.orchestrator.handle_add_sample_folder(path)
            }
            ProjectCommand::RemoveSampleFolder { folder_id } => {
                self.orchestrator.handle_remove_sample_folder(folder_id)
            }
            ProjectCommand::RescanSampleCatalog { job_id } => {
                self.orchestrator.handle_rescan_sample_catalog(job_id)
            }
            ProjectCommand::QuerySampleCatalog(query) => {
                self.orchestrator.handle_query_sample_catalog(query)
            }
            ProjectCommand::CancelJob { job_id } => {
                if job_id.as_u64() == 0 {
                    return Err(ProtocolError::Format(FormatError::InvalidJobSpec(
                        "cancel job_id must be >= 1",
                    )));
                }
                if self.orchestrator.cancel_catalog_scan(job_id) {
                    return Ok(());
                }
                self.session
                    .send_command(ProjectCommand::CancelJob { job_id })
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
