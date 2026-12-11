//! `agent-client-protocol` v5.8.0 CLI provider (`AcpCliProvider`), role session driver,
//! and POSIX process-group reaper (`ProcessGroupGuard`).

use std::collections::VecDeque;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{
    CancelNotification, ClientCapabilities, ContentBlock, ContentChunk, EnvVariable,
    Implementation, InitializeRequest, McpServer, McpServerStdio, NewSessionRequest,
    PermissionOptionId, PromptRequest, RequestPermissionOutcome, RequestPermissionRequest,
    RequestPermissionResponse, SelectedPermissionOutcome, SessionId, SessionNotification,
    SessionUpdate, StopReason, TextContent, ToolCallStatus,
};
use agent_client_protocol::{
    Agent, ByteStreams, Client, on_receive_notification, on_receive_request,
};
use isor_protocol::{
    CrewRole, MAX_QUICK_CHOICE_OPTIONS, ProviderKind, QuickChoiceOption, QuickChoicePrompt, TurnId,
};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

use crate::error::HarnessError;
use crate::provider::{
    AgentProvider, RolePromptOutcome, RoleSession, RoleSessionConfig, RoleSessionUpdate,
    RoleStopReason,
};

/// Canonical embedded MCP server name passed in `NewSessionRequest::mcp_servers`.
pub const SCOPED_MCP_SERVER_NAME: &str = "isor-mcp-scoped";

/// Maximum wait window for a non-blocking Quick-Choice permission selection before auto-cancelling.
const MAX_PERMISSION_WAIT: Duration = Duration::from_secs(120);

/// Maximum concurrent pending permission prompts queued per role session.
const MAX_PENDING_PERMISSIONS: usize = 8;

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// Builds the single role-scoped `McpServer::Stdio` descriptor restricted strictly to
/// [`SCOPED_MCP_SERVER_NAME`] (`AGENTS.md §4.3`).
pub fn build_scoped_mcp_server(
    role: CrewRole,
    mcp_bridge_exe_abs: &Path,
    socket_path: &Path,
) -> Result<McpServer, HarnessError> {
    if !mcp_bridge_exe_abs.is_absolute() {
        return Err(HarnessError::InvalidSessionConfig(format!(
            "MCP bridge executable must be absolute, got '{}'",
            mcp_bridge_exe_abs.display()
        )));
    }
    let socket_str = socket_path.to_string_lossy().into_owned();
    let stdio = McpServerStdio::new(SCOPED_MCP_SERVER_NAME, mcp_bridge_exe_abs.to_path_buf())
        .args(vec![
            "mcp-stdio".to_owned(),
            "--socket".to_owned(),
            socket_str.clone(),
        ])
        .env(vec![
            EnvVariable::new("ISOR_SESSION_SOCKET", socket_str),
            EnvVariable::new("ISOR_CREW_ROLE", role.as_str()),
        ]);
    Ok(McpServer::Stdio(stdio))
}

/// RAII guard reaping an entire POSIX process group (`setpgid(0, 0)`) on drop so zero
/// orphan CLI or MCP grandchild processes survive session close, cancellation, or drop.
#[derive(Debug)]
pub struct ProcessGroupGuard {
    pgid: Option<libc::pid_t>,
}

impl ProcessGroupGuard {
    pub fn new(child_pid: u32) -> Result<Self, HarnessError> {
        let pgid = libc::pid_t::try_from(child_pid).map_err(|err| {
            HarnessError::InvalidSessionConfig(format!("invalid child OS pid {child_pid}: {err}"))
        })?;
        if pgid <= 0 {
            return Err(HarnessError::InvalidSessionConfig(format!(
                "child OS pid must be positive, got {pgid}"
            )));
        }
        Ok(Self { pgid: Some(pgid) })
    }

    #[must_use]
    pub const fn pgid(&self) -> Option<libc::pid_t> {
        self.pgid
    }

    pub fn signal_group(&self, sig: libc::c_int) {
        if let Some(pgid) = self.pgid {
            // SAFETY: `pgid` was created as its own process-group leader via `Command::process_group(0)`.
            unsafe {
                let _ = libc::killpg(pgid, sig);
            }
        }
    }

    #[must_use]
    pub fn is_group_alive(&self) -> bool {
        let Some(pgid) = self.pgid else {
            return false;
        };
        // SAFETY: signal `0` probes process-group existence without delivering a signal.
        let rc = unsafe { libc::killpg(pgid, 0) };
        if rc == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }

    pub fn disarm(&mut self) {
        self.pgid = None;
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        self.signal_group(libc::SIGKILL);
    }
}

struct ActivePromptContext {
    turn_id: TurnId,
    event_tx: async_channel::Sender<RoleSessionUpdate>,
    accumulated_text: String,
}

struct PendingPermission {
    valid_option_ids: Vec<String>,
    tx: oneshot::Sender<Option<String>>,
}

#[derive(Default)]
struct ActiveTurnSlot {
    active_prompt: Option<ActivePromptContext>,
    pending_permissions: VecDeque<PendingPermission>,
}

impl ActiveTurnSlot {
    fn cancel_all_permissions(&mut self) {
        while let Some(pending) = self.pending_permissions.pop_front() {
            let _ = pending.tx.send(None);
        }
    }
}

/// RAII guard clearing `ActiveTurnSlot` and cancelling pending permission waiters when `prompt()` exits.
struct PromptSlotGuard {
    slot: Arc<Mutex<ActiveTurnSlot>>,
}

impl Drop for PromptSlotGuard {
    fn drop(&mut self) {
        let mut guard = lock_unpoisoned(&self.slot);
        guard.active_prompt = None;
        guard.cancel_all_permissions();
    }
}

fn format_tool_status(status: ToolCallStatus) -> &'static str {
    match status {
        ToolCallStatus::Pending => "pending",
        ToolCallStatus::InProgress => "in_progress",
        ToolCallStatus::Completed => "completed",
        ToolCallStatus::Failed => "failed",
        _ => "updated",
    }
}

fn map_stop_reason(reason: StopReason) -> RoleStopReason {
    match reason {
        StopReason::EndTurn => RoleStopReason::EndTurn,
        StopReason::Cancelled => RoleStopReason::Cancelled,
        StopReason::MaxTokens => RoleStopReason::MaxTokens,
        StopReason::MaxTurnRequests => RoleStopReason::MaxTurnRequests,
        StopReason::Refusal => RoleStopReason::Refusal,
        other => RoleStopReason::Other(format!("{other:?}")),
    }
}

/// Default MVP [`AgentProvider`] spawning external ACP CLI harnesses (`agy acp`, `codex`, `claude-code`).
#[derive(Copy, Clone, Debug, Default)]
pub struct AcpCliProvider;

impl AcpCliProvider {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

#[async_trait::async_trait]
impl AgentProvider for AcpCliProvider {
    fn provider_kind(&self) -> ProviderKind {
        ProviderKind::AcpCli
    }

    async fn spawn_role_session(
        &self,
        cfg: RoleSessionConfig,
    ) -> Result<Box<dyn RoleSession>, HarnessError> {
        let session = AcpCliRoleSession::spawn(cfg).await?;
        Ok(Box::new(session))
    }
}

/// Long-lived pooled ACP v1 client session managing a single role subprocess and its process group.
pub struct AcpCliRoleSession {
    role: CrewRole,
    pid: u32,
    session_id: SessionId,
    conn: ConnectionTo<Agent>,
    slot: Arc<Mutex<ActiveTurnSlot>>,
    alive: Arc<AtomicBool>,
    soul_markdown: String,
    soul_sent: AtomicBool,
    shutdown_grace_ms: u64,
    shutdown_tx: Option<oneshot::Sender<()>>,
    driver_task: Option<JoinHandle<Result<(), agent_client_protocol::Error>>>,
    stderr_task: Option<JoinHandle<()>>,
    child: Mutex<Option<Child>>,
    pg_guard: Mutex<ProcessGroupGuard>,
}

impl AcpCliRoleSession {
    pub async fn spawn(cfg: RoleSessionConfig) -> Result<Self, HarnessError> {
        cfg.validate()?;

        let role = cfg.role;
        let program = cfg.harness.effective_program();
        let args = cfg.harness.effective_args();
        let socket_str = cfg.socket_path.to_string_lossy().into_owned();
        let scoped_mcp = build_scoped_mcp_server(role, &cfg.mcp_bridge_exe_abs, &cfg.socket_path)?;

        let mut cmd = Command::new(&program);
        cmd.args(&args)
            .current_dir(&cfg.project_cwd_abs)
            .env("ISOR_SESSION_SOCKET", &socket_str)
            .env("ISOR_CREW_ROLE", role.as_str())
            .env("ISOR_CREW_SOUL", &cfg.soul_markdown)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true);

        let mut child = cmd.spawn().map_err(|err| HarnessError::AcpSpawn {
            role,
            program: program.clone(),
            reason: err.to_string(),
        })?;

        let pid = child.id().ok_or_else(|| HarnessError::AcpSpawn {
            role,
            program: program.clone(),
            reason: "spawned ACP subprocess missing OS pid".to_owned(),
        })?;
        let pg_guard = ProcessGroupGuard::new(pid)?;

        let child_stdin = child.stdin.take().ok_or_else(|| HarnessError::AcpSpawn {
            role,
            program: program.clone(),
            reason: "missing child stdin pipe".to_owned(),
        })?;
        let child_stdout = child.stdout.take().ok_or_else(|| HarnessError::AcpSpawn {
            role,
            program: program.clone(),
            reason: "missing child stdout pipe".to_owned(),
        })?;
        let child_stderr = child.stderr.take().ok_or_else(|| HarnessError::AcpSpawn {
            role,
            program: program.clone(),
            reason: "missing child stderr pipe".to_owned(),
        })?;

        // Drain stderr asynchronously so OS pipe backpressure can never block the ACP subprocess.
        let stderr_task = tokio::spawn(async move {
            let mut lines = BufReader::new(child_stderr).lines();
            while let Ok(Some(_)) = lines.next_line().await {}
        });

        let transport = ByteStreams::new(child_stdin.compat_write(), child_stdout.compat());
        let slot = Arc::new(Mutex::new(ActiveTurnSlot::default()));
        let alive = Arc::new(AtomicBool::new(true));

        let slot_for_notif = Arc::clone(&slot);
        let slot_for_perm = Arc::clone(&slot);
        let alive_for_driver = Arc::clone(&alive);
        let cwd_buf = cfg.project_cwd_abs.clone();

        let (ready_tx, ready_rx) =
            oneshot::channel::<Result<(ConnectionTo<Agent>, SessionId), HarnessError>>();
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

        let driver_task = tokio::spawn(async move {
            let run_res = Client
                .v1()
                .name("isor-harness")
                .on_receive_notification(
                    async move |notif: SessionNotification, _cx| {
                        let maybe_update = match notif.update {
                            SessionUpdate::AgentMessageChunk(ContentChunk {
                                content: ContentBlock::Text(text),
                                ..
                            }) => {
                                if text.text.is_empty() {
                                    None
                                } else {
                                    let mut guard = lock_unpoisoned(&slot_for_notif);
                                    if let Some(ref mut active) = guard.active_prompt {
                                        active.accumulated_text.push_str(&text.text);
                                        let tx = active.event_tx.clone();
                                        let upd = RoleSessionUpdate::MessageChunk {
                                            turn_id: active.turn_id,
                                            role,
                                            text: Arc::from(text.text.as_str()),
                                            is_thought: false,
                                        };
                                        Some((tx, upd))
                                    } else {
                                        None
                                    }
                                }
                            }
                            SessionUpdate::AgentThoughtChunk(ContentChunk {
                                content: ContentBlock::Text(text),
                                ..
                            }) => {
                                if text.text.is_empty() {
                                    None
                                } else {
                                    let guard = lock_unpoisoned(&slot_for_notif);
                                    guard.active_prompt.as_ref().map(|active| {
                                        (
                                            active.event_tx.clone(),
                                            RoleSessionUpdate::MessageChunk {
                                                turn_id: active.turn_id,
                                                role,
                                                text: Arc::from(text.text.as_str()),
                                                is_thought: true,
                                            },
                                        )
                                    })
                                }
                            }
                            SessionUpdate::ToolCall(tc) => {
                                let raw_name = tc
                                    .name
                                    .as_deref()
                                    .filter(|s| !s.trim().is_empty())
                                    .unwrap_or_else(|| {
                                        if tc.title.trim().is_empty() {
                                            "tool"
                                        } else {
                                            tc.title.trim()
                                        }
                                    });
                                let status_str = format_tool_status(tc.status);
                                let guard = lock_unpoisoned(&slot_for_notif);
                                guard.active_prompt.as_ref().map(|active| {
                                    (
                                        active.event_tx.clone(),
                                        RoleSessionUpdate::ToolActivity {
                                            turn_id: active.turn_id,
                                            role,
                                            tool_name: Arc::from(raw_name),
                                            status: Arc::from(status_str),
                                        },
                                    )
                                })
                            }
                            SessionUpdate::ToolCallUpdate(tcu) => {
                                let fallback_id = tcu.tool_call_id.to_string();
                                let raw_name = tcu
                                    .fields
                                    .name
                                    .as_deref()
                                    .filter(|s| !s.trim().is_empty())
                                    .or_else(|| {
                                        tcu.fields.title.as_deref().filter(|s| !s.trim().is_empty())
                                    })
                                    .unwrap_or_else(|| {
                                        if fallback_id.trim().is_empty() {
                                            "tool"
                                        } else {
                                            fallback_id.trim()
                                        }
                                    });
                                let status_str =
                                    tcu.fields.status.map_or("updated", format_tool_status);
                                let guard = lock_unpoisoned(&slot_for_notif);
                                guard.active_prompt.as_ref().map(|active| {
                                    (
                                        active.event_tx.clone(),
                                        RoleSessionUpdate::ToolActivity {
                                            turn_id: active.turn_id,
                                            role,
                                            tool_name: Arc::from(raw_name),
                                            status: Arc::from(status_str),
                                        },
                                    )
                                })
                            }
                            _ => None,
                        };

                        if let Some((tx, upd)) = maybe_update {
                            let _ = tx.send(upd).await;
                        }
                        Ok(())
                    },
                    on_receive_notification!(),
                )
                .on_receive_request(
                    async move |req: RequestPermissionRequest, responder, cx| {
                        let question = req
                            .tool_call
                            .fields
                            .title
                            .as_deref()
                            .filter(|s| !s.trim().is_empty())
                            .or_else(|| {
                                req.tool_call
                                    .fields
                                    .name
                                    .as_deref()
                                    .filter(|s| !s.trim().is_empty())
                            })
                            .map_or_else(
                                || {
                                    format!(
                                        "Approve requested action ({})?",
                                        req.tool_call.tool_call_id
                                    )
                                },
                                str::to_owned,
                            );

                        let mut qc_options = Vec::new();
                        let mut valid_ids = Vec::new();
                        for opt in req.options.iter().take(MAX_QUICK_CHOICE_OPTIONS) {
                            let id_str = opt.option_id.0.to_string();
                            let label_str = if opt.name.trim().is_empty() {
                                id_str.clone()
                            } else {
                                opt.name.clone()
                            };
                            if let Ok(qc_opt) =
                                QuickChoiceOption::new(id_str.clone(), label_str, None)
                            {
                                valid_ids.push(id_str);
                                qc_options.push(qc_opt);
                            }
                        }

                        let registered = {
                            let mut guard = lock_unpoisoned(&slot_for_perm);
                            let active_info = guard
                                .active_prompt
                                .as_ref()
                                .map(|active| (active.turn_id, active.event_tx.clone()));
                            if let Some((active_turn_id, active_tx)) = active_info
                                && !qc_options.is_empty()
                                && let Ok(prompt) = QuickChoicePrompt::new(
                                    Some(active_turn_id),
                                    role,
                                    question,
                                    qc_options,
                                )
                            {
                                let (perm_tx, perm_rx) = oneshot::channel::<Option<String>>();
                                if guard.pending_permissions.len() >= MAX_PENDING_PERMISSIONS
                                    && let Some(evicted) = guard.pending_permissions.pop_front()
                                {
                                    let _ = evicted.tx.send(None);
                                }
                                guard.pending_permissions.push_back(PendingPermission {
                                    valid_option_ids: valid_ids,
                                    tx: perm_tx,
                                });
                                Some((active_tx, prompt, perm_rx))
                            } else {
                                None
                            }
                        };

                        let Some((event_tx, qc_prompt, perm_rx)) = registered else {
                            return responder.respond(RequestPermissionResponse::new(
                                RequestPermissionOutcome::Cancelled,
                            ));
                        };

                        // Escape the ordered ACP dispatch loop via `cx.spawn` so incoming
                        // cancellation notifications and user Quick-Choice selections never deadlock.
                        cx.spawn(async move {
                            let _ = event_tx
                                .send(RoleSessionUpdate::QuickChoiceRequested(qc_prompt))
                                .await;

                            let outcome = match tokio::time::timeout(MAX_PERMISSION_WAIT, perm_rx)
                                .await
                            {
                                Ok(Ok(Some(selected_id))) => RequestPermissionOutcome::Selected(
                                    SelectedPermissionOutcome::new(PermissionOptionId::new(
                                        selected_id,
                                    )),
                                ),
                                Ok(Ok(None)) | Ok(Err(_)) | Err(_) => {
                                    RequestPermissionOutcome::Cancelled
                                }
                            };
                            responder.respond(RequestPermissionResponse::new(outcome))
                        })
                    },
                    on_receive_request!(),
                )
                .connect_with(transport, async move |cx| {
                    let init_req = InitializeRequest::new(ProtocolVersion::V1)
                        .client_capabilities(ClientCapabilities::default())
                        .client_info(Implementation::new(
                            "isor-studio",
                            env!("CARGO_PKG_VERSION"),
                        ));
                    if let Err(err) = cx.send_request(init_req).block_task().await {
                        let _ = ready_tx.send(Err(HarnessError::AcpProtocol {
                            role,
                            reason: format!("ACP initialize failed: {err}"),
                        }));
                        return Ok(());
                    }

                    let sess_req = NewSessionRequest::new(cwd_buf).mcp_servers(vec![scoped_mcp]);
                    match cx.send_request(sess_req).block_task().await {
                        Ok(resp) => {
                            let _ = ready_tx.send(Ok((cx.clone(), resp.session_id)));
                        }
                        Err(err) => {
                            let _ = ready_tx.send(Err(HarnessError::AcpProtocol {
                                role,
                                reason: format!("ACP session/new failed: {err}"),
                            }));
                            return Ok(());
                        }
                    }

                    tokio::select! {
                        _ = shutdown_rx => {}
                        _ = cx.incoming_closed() => {}
                    }
                    Ok(())
                })
                .await;

            alive_for_driver.store(false, Ordering::Release);
            run_res
        });

        let handshake_res = ready_rx.await.map_err(|err| HarnessError::AcpProtocol {
            role,
            reason: format!("ACP handshake channel closed prematurely: {err}"),
        });

        let (conn, session_id) = match handshake_res {
            Ok(Ok(pair)) => pair,
            Ok(Err(err)) | Err(err) => {
                alive.store(false, Ordering::Release);
                pg_guard.signal_group(libc::SIGKILL);
                let _ = child.wait().await;
                let _ = driver_task.await;
                let _ = stderr_task.await;
                return Err(err);
            }
        };

        Ok(Self {
            role,
            pid,
            session_id,
            conn,
            slot,
            alive,
            soul_markdown: cfg.soul_markdown,
            soul_sent: AtomicBool::new(false),
            shutdown_grace_ms: cfg.harness.shutdown_grace_ms,
            shutdown_tx: Some(shutdown_tx),
            driver_task: Some(driver_task),
            stderr_task: Some(stderr_task),
            child: Mutex::new(Some(child)),
            pg_guard: Mutex::new(pg_guard),
        })
    }

    fn signal_pg(&self, sig: libc::c_int) {
        lock_unpoisoned(&self.pg_guard).signal_group(sig);
    }

    fn is_pg_alive(&self) -> bool {
        lock_unpoisoned(&self.pg_guard).is_group_alive()
    }

    fn disarm_pg(&self) {
        lock_unpoisoned(&self.pg_guard).disarm();
    }

    fn kill_and_reap_sync_inner(&self) {
        self.alive.store(false, Ordering::Release);
        {
            let mut guard = lock_unpoisoned(&self.slot);
            guard.active_prompt = None;
            guard.cancel_all_permissions();
        }

        self.signal_pg(libc::SIGKILL);
        let deadline = Instant::now() + Duration::from_millis(200);

        let child_opt = {
            let mut guard = lock_unpoisoned(&self.child);
            guard.take()
        };
        if let Some(mut child) = child_opt
            && child.id().is_some()
        {
            let _ = child.start_kill();
            loop {
                match child.try_wait() {
                    Ok(Some(_)) | Err(_) => break,
                    Ok(None) => {
                        if Instant::now() >= deadline {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(2));
                    }
                }
            }
        }

        while self.is_pg_alive() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        self.disarm_pg();
    }

    fn check_child_still_running(&self) -> bool {
        if !self.alive.load(Ordering::Acquire) {
            return false;
        }
        let mut guard = lock_unpoisoned(&self.child);
        let Some(ref mut child) = *guard else {
            return false;
        };
        match child.try_wait() {
            Ok(None) => true,
            Ok(Some(_)) => {
                *guard = None;
                self.alive.store(false, Ordering::Release);
                false
            }
            Err(_) => {
                self.alive.store(false, Ordering::Release);
                false
            }
        }
    }
}

#[async_trait::async_trait]
impl RoleSession for AcpCliRoleSession {
    fn role(&self) -> CrewRole {
        self.role
    }

    fn pid(&self) -> Option<u32> {
        self.check_child_still_running().then_some(self.pid)
    }

    async fn prompt(
        &self,
        turn_id: TurnId,
        text: String,
        event_tx: async_channel::Sender<RoleSessionUpdate>,
    ) -> Result<RolePromptOutcome, HarnessError> {
        if !self.check_child_still_running() {
            return Err(HarnessError::SessionClosed {
                role: self.role,
                reason: "ACP subprocess is no longer running".to_owned(),
            });
        }

        {
            let mut guard = lock_unpoisoned(&self.slot);
            guard.cancel_all_permissions();
            guard.active_prompt = Some(ActivePromptContext {
                turn_id,
                event_tx,
                accumulated_text: String::new(),
            });
        }
        let _slot_cleanup = PromptSlotGuard {
            slot: Arc::clone(&self.slot),
        };

        let mut blocks = Vec::with_capacity(2);
        if !self.soul_sent.swap(true, Ordering::AcqRel) && !self.soul_markdown.trim().is_empty() {
            blocks.push(ContentBlock::Text(TextContent::new(format!(
                "<!-- isor-role-soul role={} -->\n{}",
                self.role.as_str(),
                self.soul_markdown.trim()
            ))));
        }
        blocks.push(ContentBlock::Text(TextContent::new(text)));

        let req = PromptRequest::new(self.session_id.clone(), blocks);
        let resp = self
            .conn
            .send_request(req)
            .block_task()
            .await
            .map_err(|err| HarnessError::AcpProtocol {
                role: self.role,
                reason: format!("ACP session/prompt failed: {err}"),
            })?;

        let response_text = {
            let mut guard = lock_unpoisoned(&self.slot);
            guard
                .active_prompt
                .as_mut()
                .map_or_else(String::new, |ctx| std::mem::take(&mut ctx.accumulated_text))
        };

        Ok(RolePromptOutcome {
            response_text,
            stop_reason: map_stop_reason(resp.stop_reason),
        })
    }

    fn cancel(&self) -> Result<(), HarnessError> {
        {
            let mut guard = lock_unpoisoned(&self.slot);
            guard.cancel_all_permissions();
        }
        self.conn
            .send_notification(CancelNotification::new(self.session_id.clone()))
            .map_err(|err| HarnessError::AcpProtocol {
                role: self.role,
                reason: format!("ACP session/cancel failed: {err}"),
            })
    }

    fn resolve_quick_choice(&self, option_id: &str) -> bool {
        let trimmed = option_id.trim();
        if trimmed.is_empty() {
            return false;
        }
        let mut guard = lock_unpoisoned(&self.slot);
        let idx = guard.pending_permissions.iter().position(|entry| {
            entry.valid_option_ids.is_empty()
                || entry.valid_option_ids.iter().any(|id| id == trimmed)
        });

        let Some(pos) = idx else {
            return false;
        };
        let Some(pending) = guard.pending_permissions.remove(pos) else {
            return false;
        };
        pending.tx.send(Some(trimmed.to_owned())).is_ok()
    }

    fn is_alive(&self) -> bool {
        self.check_child_still_running()
    }

    fn abort_sync(&self) {
        self.kill_and_reap_sync_inner();
    }

    async fn shutdown(&mut self) -> Result<(), HarnessError> {
        self.alive.store(false, Ordering::Release);
        {
            let mut guard = lock_unpoisoned(&self.slot);
            guard.active_prompt = None;
            guard.cancel_all_permissions();
        }

        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(driver) = self.driver_task.take() {
            let _ = tokio::time::timeout(Duration::from_millis(150), driver).await;
        }

        let mut child_opt = {
            let mut guard = lock_unpoisoned(&self.child);
            guard.take()
        };

        self.signal_pg(libc::SIGTERM);
        let grace = Duration::from_millis(self.shutdown_grace_ms);
        let deadline = Instant::now() + grace;

        loop {
            if let Some(ref mut child) = child_opt
                && let Ok(Some(_)) = child.try_wait()
            {
                child_opt = None;
            }
            if child_opt.is_none() && !self.is_pg_alive() {
                self.disarm_pg();
                break;
            }
            if Instant::now() >= deadline {
                self.signal_pg(libc::SIGKILL);
                if let Some(mut child) = child_opt.take() {
                    let _ = tokio::time::timeout(Duration::from_millis(200), child.wait()).await;
                }
                let kill_deadline = Instant::now() + Duration::from_millis(150);
                while self.is_pg_alive() && Instant::now() < kill_deadline {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                self.disarm_pg();
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        if let Some(stderr_task) = self.stderr_task.take() {
            let _ = tokio::time::timeout(Duration::from_millis(100), stderr_task).await;
        }
        Ok(())
    }
}

impl Drop for AcpCliRoleSession {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(driver) = self.driver_task.take() {
            driver.abort();
        }
        if let Some(stderr_task) = self.stderr_task.take() {
            stderr_task.abort();
        }
        self.kill_and_reap_sync_inner();
    }
}
