# Verified Crate Reference: `agent-client-protocol` v`5.8.0` (Rust 2024 Edition)

Authoritative, compiler-verified API surface for `agent-client-protocol = "5.8.0"` (official Rust SDK for the Agent Client Protocol, locking `agent-client-protocol-schema = "1.24.0"` and `agent-client-protocol-derive = "5.8.0"`), verified on macOS Rust 2024 (`rustc 1.100.1`, `clippy --all-targets -- -D warnings`) against `tokio = "1.54.1"`, `tokio-util = "0.7.20"`, `async-channel = "2.5.0"`, `async-trait = "0.1.92"`, `libc = "0.2.191"`, `serde = "1.0.229"`, `serde_json = "1.0.154"`, `schemars = "1.2.3"`, `thiserror = "2.0.21"`, and `rmcp = "3.12.1"` with zero runtime crate duplicates.

---

## 1. Workspace Dependencies & Feature Flags

```toml
# Workspace root Cargo.toml
agent-client-protocol = "5.8.0"
tokio-util = { version = "0.7.20", features = ["compat"] }
async-trait = "0.1.92"
libc = "0.2.191"

# Note on tokio features for standalone mock-acp-agent test binaries:
# - Client subprocess hosting (`ChildStdin` / `ChildStdout`) works with existing workspace
#   tokio features (`process`, `io-util`, `rt-multi-thread`, `sync`, `time`).
# - A standalone mock-acp-agent process reading/writing OS stdio via `tokio::io::stdin()`
#   and `tokio::io::stdout()` additionally requires tokio feature `"io-std"`.
```

- **Keep default features (`default = []`) on `agent-client-protocol`:**
  - `agent-client-protocol 5.8.0` is runtime-agnostic by default (`default = []`).
  - **Do not** enable `features = ["process"]`: it pulls the `smol` stack (`async-io`, `async-process`, `rustix`) for `AcpAgent`. Spawn CLI subprocesses directly via `tokio::process::Command` with `.process_group(0)` and `.kill_on_drop(true)`.
- **Companion crates (all four already locked in workspace `Cargo.lock`):**
  - `tokio-util = { version = "0.7.20", features = ["compat"] }`: provides `TokioAsyncWriteCompatExt::compat_write()` and `TokioAsyncReadCompatExt::compat()` to bridge `tokio::io::{AsyncWrite, AsyncRead}` into `ByteStreams::new(outgoing, incoming)`. Direct dependency on `futures` is **not** required in `crates/isor-harness/Cargo.toml` (avoids `cargo::unused_dependencies` warnings on Rust `1.100.1`).
  - `async-trait = "0.1.92"`: used for `isor-harness`'s object-safe `#[async_trait::async_trait] pub trait AgentProvider` and `RoleSession` traits (`agent-client-protocol` itself uses native Rust 2024 `AsyncFnMut` / `AsyncFnOnce` closures).
  - `libc = "0.2.191"`: macOS POSIX process-group cleanup via `libc::killpg(pgid, libc::SIGTERM)` and `libc::killpg(pgid, libc::SIGKILL)`.

---

## 2. v5 Architecture & Concurrency Model (`Send + 'static`, Zero `LocalSet`)

`agent-client-protocol` `5.8.0` replaces the legacy `0.x` (`<= 0.15.1`) `!Send` trait/connection API with a `Send`-everywhere role-builder architecture:

| Legacy `0.x` Construct (Removed in `5.x`) | `5.8.0` Verified Equivalent |
| :--- | :--- |
| `ClientSideConnection` + `#[async_trait(?Send)] trait Client` | `Client.v1()` (`v1::Builder<Client>`) + `v1::ConnectionTo<Agent>` (`Clone + Send + Sync + 'static`) |
| `AgentSideConnection` + `#[async_trait(?Send)] trait Agent` | `Agent.v1()` (`v1::Builder<Agent>`) + `v1::ConnectionTo<Client>` (`Clone + Send + Sync + 'static`) |
| `tokio::task::LocalSet` / `spawn_local` (`!Send` futures) | Standard multi-threaded `tokio::spawn` — all builders, handlers, `Responder`s, and connection futures are `Send + 'static` |
| Trait method overrides (`session_notification`, `request_permission`) | Typed chained handlers: `.on_receive_notification(..., on_receive_notification!())` and `.on_receive_request(..., on_receive_request!())` |

---

## 3. Core Verified Signatures

### 3.1 Stdio Byte-Stream Transport (`ByteStreams`)

```rust
use agent_client_protocol::ByteStreams;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

// Signature:
// impl<OB, IB> ByteStreams<OB, IB>
// where
//     OB: futures::io::AsyncWrite + Send + 'static,
//     IB: futures::io::AsyncRead + Send + 'static,
// {
//     pub fn new(outgoing: OB, incoming: IB) -> Self;
// }

// Client side (parent hosting a spawned CLI agent):
let client_transport = ByteStreams::new(
    child_stdin.compat_write(), // outgoing AsyncWrite FIRST
    child_stdout.compat(),      // incoming AsyncRead SECOND
);

// Agent side (standalone mock-acp-agent process over OS stdio; requires `tokio/io-std`):
let agent_transport = ByteStreams::new(
    tokio::io::stdout().compat_write(),
    tokio::io::stdin().compat(),
);
```

### 3.2 Roles, `Builder`, Handler Macros & `v1::ConnectionTo<Peer>`

```rust
use agent_client_protocol::{
    Agent, Builder, Client, ConnectionTermination, Responder, SentRequest, V1,
    on_receive_notification, on_receive_request,
};
use agent_client_protocol::v1::ConnectionTo;

// Entry points:
// Client.v1() -> agent_client_protocol::v1::Builder<Client>
// Agent.v1()  -> agent_client_protocol::v1::Builder<Agent>

// Typed handler registration on Builder<Host, ..., V1>:
// - Requests: closure receives `(Req, Responder<Req::Response, V1>, ConnectionTo<Host::Counterpart>)`
//   and second argument MUST be `on_receive_request!()`.
// - Notifications: closure receives `(Notif, ConnectionTo<Host::Counterpart>)`
//   and second argument MUST be `on_receive_notification!()`.

// Driving a Builder:
// - `builder.connect_to(transport).await -> Result<(), agent_client_protocol::Error>`
//   Reactive server mode: serves incoming traffic until incoming EOF or error.
// - `builder.connect_with(transport, async move |cx: ConnectionTo<Peer>| { ... }).await -> Result<R, Error>`
//   Active client mode: runs `main_fn` concurrently with the JSON-RPC actor loop and shuts down when `main_fn` returns.

// Key methods on `v1::ConnectionTo<Counterpart>` (`Clone + Debug + Send + Sync + 'static`):
// - `cx.send_request(req: Req) -> SentRequest<Req::Response, V1>`
//     `sent.block_task().await -> Result<Req::Response, agent_client_protocol::Error>`
//     `sent.on_receiving_result(async move |res| { ... Ok(()) }) -> Result<(), Error>`
//     `sent.detach()`
// - `cx.send_notification(notif: N) -> Result<(), agent_client_protocol::Error>`
// - `cx.spawn(fut) -> Result<(), agent_client_protocol::Error>`
// - `cx.incoming_closed().await`
// - `cx.terminated().await -> ConnectionTermination`

// Key methods on `Responder<T, V1>` (`Send + 'static` — movable into `cx.spawn(...)`):
// - `responder.respond(value: T) -> Result<(), agent_client_protocol::Error>`
// - `responder.respond_with_error(err: agent_client_protocol::Error) -> Result<(), Error>`
// - `responder.respond_with_internal_error(msg: impl ToString) -> Result<(), Error>`
```

### 3.3 Protocol v1 Schema Types & Builders (`agent_client_protocol::v1::schema`)

```rust
use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema::{
    // Handshake & Session Lifecycle
    ClientCapabilities, Implementation, InitializeRequest, InitializeResponse,
    EnvVariable, McpServer, McpServerStdio, NewSessionRequest, NewSessionResponse, SessionId,
    // Prompting & Cancellation
    CancelNotification, ContentBlock, ContentChunk, PromptRequest, PromptResponse,
    StopReason, TextContent,
    // Streaming Updates & Non-Blocking Permissions
    PermissionOption, PermissionOptionId, PermissionOptionKind,
    RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse,
    SelectedPermissionOutcome, SessionNotification, SessionUpdate,
    ToolCall, ToolCallId, ToolCallUpdate, ToolCallUpdateFields,
};

// 1. Handshake
let init_req = InitializeRequest::new(ProtocolVersion::V1)
    .client_capabilities(ClientCapabilities::default())
    .client_info(Implementation::new("isor-studio", "0.1.0"));

// 2. Scoped NewSessionRequest restricted strictly to 1 local embedded MCP server
//    (`cwd` MUST be an absolute path; `McpServerStdio::command` MUST be an absolute path)
let scoped_mcp = McpServer::Stdio(
    McpServerStdio::new("isor-mcp-scoped", mcp_bridge_exe_abs_path)
        .args(vec!["mcp-stdio".into(), "--socket".into(), socket_str.clone()])
        .env(vec![
            EnvVariable::new("ISOR_SESSION_SOCKET", socket_str),
            EnvVariable::new("ISOR_CREW_ROLE", role_slug),
        ]),
);
let new_session_req = NewSessionRequest::new(project_root_abs_path)
    .mcp_servers(vec![scoped_mcp]);

// 3. Prompt & Mid-Turn Cancellation
let prompt_req = PromptRequest::new(
    session_id.clone(),
    vec![ContentBlock::Text(TextContent::new(prompt_with_musical_sieve))],
);
let cancel_notif = CancelNotification::new(session_id.clone());

// 4. Streaming SessionUpdate (all #[non_exhaustive] — always include `_ => {}`)
// Variants include:
// - SessionUpdate::AgentMessageChunk(ContentChunk)
// - SessionUpdate::AgentThoughtChunk(ContentChunk)
// - SessionUpdate::UserMessageChunk(ContentChunk)
// - SessionUpdate::ToolCall(ToolCall)
// - SessionUpdate::ToolCallUpdate(ToolCallUpdate)
// - SessionUpdate::Plan(Plan) / PlanUpdate(PlanUpdate) / PlanRemoved(PlanRemoved)
// - SessionUpdate::CurrentModeUpdate(..) / AvailableCommandsUpdate(..) / UsageUpdate(..)

// 5. Non-Blocking Permission Outcome
// - RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(option_id))
// - RequestPermissionOutcome::Cancelled
let perm_resp = RequestPermissionResponse::new(RequestPermissionOutcome::Cancelled);
```

---

## 4. Compile-Verified End-to-End Patterns

### 4.1 Long-Lived Pooled ACP Client + macOS Process-Group Cleanup (`crates/isor-harness`)

```rust
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{
    CancelNotification, ClientCapabilities, ContentBlock, ContentChunk, EnvVariable,
    Implementation, InitializeRequest, McpServer, McpServerStdio, NewSessionRequest,
    PermissionOptionKind, PromptRequest, RequestPermissionOutcome, RequestPermissionRequest,
    RequestPermissionResponse, SelectedPermissionOutcome, SessionId, SessionNotification,
    SessionUpdate, StopReason, TextContent,
};
use agent_client_protocol::{
    Agent, ByteStreams, Client, on_receive_notification, on_receive_request,
};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::oneshot;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

/// RAII guard reaping the entire child process group (`setpgid(0, 0)`) on drop.
pub struct ProcessGroupGuard {
    pgid: Option<libc::pid_t>,
}

impl ProcessGroupGuard {
    pub fn new(child_pid: u32) -> Result<Self, String> {
        let pgid = libc::pid_t::try_from(child_pid)
            .map_err(|e| format!("invalid child pid {child_pid}: {e}"))?;
        Ok(Self { pgid: Some(pgid) })
    }

    pub fn signal_group(&self, sig: libc::c_int) {
        if let Some(pgid) = self.pgid {
            // SAFETY: `pgid` was created as group leader via `Command::process_group(0)`.
            unsafe {
                let _ = libc::killpg(pgid, sig);
            }
        }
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

pub struct AcpCliRoleSession {
    session_id: SessionId,
    conn: ConnectionTo<Agent>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    driver_task: Option<tokio::task::JoinHandle<Result<(), agent_client_protocol::Error>>>,
    stderr_task: Option<tokio::task::JoinHandle<()>>,
    child: Child,
    pg_guard: ProcessGroupGuard,
}

impl AcpCliRoleSession {
    pub async fn spawn(
        agent_program: &Path,
        agent_args: &[String],
        cwd_abs: &Path,
        mcp_bin_abs: &Path,
        socket_path: &Path,
        role_slug: &str,
        delta_tx: async_channel::Sender<String>,
    ) -> Result<Self, String> {
        let socket_str = socket_path.to_string_lossy().into_owned();
        let mut cmd = Command::new(agent_program);
        cmd.args(agent_args)
            .current_dir(cwd_abs)
            .env("ISOR_SESSION_SOCKET", &socket_str)
            .env("ISOR_CREW_ROLE", role_slug)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true);

        let mut child = cmd.spawn().map_err(|e| format!("spawn failed: {e}"))?;
        let pid = child
            .id()
            .ok_or_else(|| "spawned child missing OS pid".to_string())?;
        let pg_guard = ProcessGroupGuard::new(pid)?;

        let child_stdin = child.stdin.take().ok_or("missing child stdin")?;
        let child_stdout = child.stdout.take().ok_or("missing child stdout")?;
        let child_stderr = child.stderr.take().ok_or("missing child stderr")?;

        // Always drain stderr asynchronously so OS pipe backpressure cannot stall the agent.
        let stderr_task = tokio::spawn(async move {
            let mut lines = BufReader::new(child_stderr).lines();
            while let Ok(Some(_)) = lines.next_line().await {}
        });

        let transport = ByteStreams::new(child_stdin.compat_write(), child_stdout.compat());
        let mcp_server = McpServer::Stdio(
            McpServerStdio::new("isor-mcp-scoped", mcp_bin_abs.to_path_buf())
                .args(vec!["mcp-stdio".into(), "--socket".into(), socket_str.clone()])
                .env(vec![
                    EnvVariable::new("ISOR_SESSION_SOCKET", socket_str),
                    EnvVariable::new("ISOR_CREW_ROLE", role_slug),
                ]),
        );

        let cwd_buf = cwd_abs.to_path_buf();
        let (ready_tx, ready_rx) =
            oneshot::channel::<Result<(ConnectionTo<Agent>, SessionId), String>>();
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

        let driver_task = tokio::spawn(async move {
            Client
                .v1()
                .name("isor-harness")
                .on_receive_notification(
                    async move |notif: SessionNotification, _cx| {
                        if let SessionUpdate::AgentMessageChunk(ContentChunk {
                            content: ContentBlock::Text(text),
                            ..
                        }) = notif.update
                        {
                            let _ = delta_tx.try_send(text.text);
                        }
                        Ok(())
                    },
                    on_receive_notification!(),
                )
                .on_receive_request(
                    async move |req: RequestPermissionRequest, responder, _cx| {
                        // Non-blocking permission policy (AGENTS.md §4.3):
                        // emit Quick-Choice UI event if desired and immediately decline/cancel
                        // interactive form blocking.
                        let reject_id = req
                            .options
                            .iter()
                            .find(|o| {
                                matches!(
                                    o.kind,
                                    PermissionOptionKind::RejectOnce
                                        | PermissionOptionKind::RejectAlways
                                )
                            })
                            .map(|o| o.option_id.clone());
                        let outcome = match reject_id {
                            Some(id) => RequestPermissionOutcome::Selected(
                                SelectedPermissionOutcome::new(id),
                            ),
                            None => RequestPermissionOutcome::Cancelled,
                        };
                        responder.respond(RequestPermissionResponse::new(outcome))
                    },
                    on_receive_request!(),
                )
                .connect_with(transport, async move |cx| {
                    let init_req = InitializeRequest::new(ProtocolVersion::V1)
                        .client_capabilities(ClientCapabilities::default())
                        .client_info(Implementation::new("isor-studio", "0.1.0"));
                    if let Err(e) = cx.send_request(init_req).block_task().await {
                        let _ = ready_tx.send(Err(format!("initialize failed: {e}")));
                        return Ok(());
                    }

                    let sess_req = NewSessionRequest::new(cwd_buf).mcp_servers(vec![mcp_server]);
                    match cx.send_request(sess_req).block_task().await {
                        Ok(resp) => {
                            let _ = ready_tx.send(Ok((cx.clone(), resp.session_id)));
                        }
                        Err(e) => {
                            let _ = ready_tx.send(Err(format!("session/new failed: {e}")));
                            return Ok(());
                        }
                    }

                    tokio::select! {
                        _ = shutdown_rx => {}
                        _ = cx.incoming_closed() => {}
                    }
                    Ok(())
                })
                .await
        });

        let (conn, session_id) = ready_rx
            .await
            .map_err(|e| format!("handshake channel closed: {e}"))??;

        Ok(Self {
            session_id,
            conn,
            shutdown_tx: Some(shutdown_tx),
            driver_task: Some(driver_task),
            stderr_task: Some(stderr_task),
            child,
            pg_guard,
        })
    }

    pub async fn prompt(&self, text: &str) -> Result<StopReason, String> {
        let req = PromptRequest::new(
            self.session_id.clone(),
            vec![ContentBlock::Text(TextContent::new(text))],
        );
        let resp = self
            .conn
            .send_request(req)
            .block_task()
            .await
            .map_err(|e| format!("prompt failed: {e}"))?;
        Ok(resp.stop_reason)
    }

    pub fn cancel(&self) -> Result<(), String> {
        self.conn
            .send_notification(CancelNotification::new(self.session_id.clone()))
            .map_err(|e| format!("cancel failed: {e}"))
    }

    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(driver) = self.driver_task.take() {
            let _ = tokio::time::timeout(Duration::from_millis(200), driver).await;
        }
        self.pg_guard.signal_group(libc::SIGTERM);
        match tokio::time::timeout(Duration::from_millis(500), self.child.wait()).await {
            Ok(Ok(_)) => self.pg_guard.disarm(),
            _ => {
                self.pg_guard.signal_group(libc::SIGKILL);
                let _ = self.child.wait().await;
                self.pg_guard.disarm();
            }
        }
        if let Some(stderr_task) = self.stderr_task.take() {
            let _ = tokio::time::timeout(Duration::from_millis(100), stderr_task).await;
        }
    }
}
```

### 4.2 Standalone `mock-acp-agent` Server Pattern (`Agent.v1()` over Stdio)

```rust
use agent_client_protocol::v1::schema::{
    CancelNotification, ContentBlock, ContentChunk, Implementation, InitializeRequest,
    InitializeResponse, NewSessionRequest, NewSessionResponse, PromptRequest, PromptResponse,
    SessionNotification, SessionUpdate, StopReason, TextContent,
};
use agent_client_protocol::{
    Agent, ByteStreams, on_receive_notification, on_receive_request,
};
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

pub async fn run_mock_acp_agent() -> Result<(), agent_client_protocol::Error> {
    let transport = ByteStreams::new(
        tokio::io::stdout().compat_write(),
        tokio::io::stdin().compat(),
    );

    Agent
        .v1()
        .name("mock-acp-agent")
        .on_receive_request(
            async move |req: InitializeRequest, responder, _cx| {
                responder.respond(
                    InitializeResponse::new(req.protocol_version)
                        .agent_info(Implementation::new("mock-acp-agent", "0.1.0")),
                )
            },
            on_receive_request!(),
        )
        .on_receive_request(
            async move |req: NewSessionRequest, responder, _cx| {
                if req.mcp_servers.len() != 1 {
                    return responder.respond_with_internal_error("expected 1 scoped MCP server");
                }
                responder.respond(NewSessionResponse::new("sess_mock_01"))
            },
            on_receive_request!(),
        )
        .on_receive_notification(
            async move |_notif: CancelNotification, _cx| {
                // Signal per-session cancellation token / Notify here.
                Ok(())
            },
            on_receive_notification!(),
        )
        .on_receive_request(
            async move |req: PromptRequest, responder, cx| {
                // Escape the ordered dispatch loop via `cx.spawn` so mid-turn
                // `CancelNotification` or outgoing `RequestPermissionRequest` can be processed!
                let cx_turn = cx.clone();
                cx.spawn(async move {
                    cx_turn.send_notification(SessionNotification::new(
                        req.session_id,
                        SessionUpdate::AgentMessageChunk(ContentChunk::new(
                            ContentBlock::Text(TextContent::new("ack")),
                        )),
                    ))?;
                    responder.respond(PromptResponse::new(StopReason::EndTurn))
                })
            },
            on_receive_request!(),
        )
        .connect_to(transport)
        .await
}
```

---

## 5. Verified Pitfalls & Gotchas

1. **`ByteStreams::new(outgoing, incoming)` argument order is `(Write, Read)`:** The outgoing `AsyncWrite` (`child_stdin.compat_write()` or `stdout().compat_write()`) is the **first** parameter and incoming `AsyncRead` (`child_stdout.compat()` or `stdin().compat()`) is the **second** parameter — the reverse of `rmcp`'s `(reader, writer)` tuple transport.
2. **Dispatch-loop deadlock if `.block_task().await` is called inside `on_receive_request`:** All `on_receive_request` and `on_receive_notification` callbacks run sequentially inside the connection's ordered dispatch loop. Awaiting `.block_task().await` (or waiting for a `CancelNotification`) directly inside a handler deadlocks because the dispatch loop cannot read the peer's reply or cancellation notification until the callback returns. Always move `responder` into `cx.spawn(async move { ... })` when a handler performs multi-step async work or sends reverse RPCs.
3. **Prefer `Builder` static handlers + bounded `async_channel` over `ActiveSession`:** `cx.build_session(...)` / `ActiveSession` allocates an internal `futures::channel::mpsc::unbounded` queue (conflicting with `AGENTS.md` §4.2 bounded-channel rules), and any static `.on_receive_notification::<SessionNotification>` registered on `Builder` runs **before** dynamic handlers and consumes `SessionNotification` (`Handled::Yes`) before `ActiveSession` sees it. Register typed handlers directly on `Client.v1()` forwarding into bounded `async_channel::bounded(cap)` queues and send `NewSessionRequest` / `PromptRequest` via `cx.send_request(...)`.
4. **`NewSessionRequest::new(cwd)` and `McpServerStdio::new(name, command)` require absolute paths:** The ACP v1 protocol mandates absolute paths for both `cwd` and stdio MCP server executables, and the SDK serializes them verbatim without canonicalizing relative paths.
5. **All `v1::schema` structs and enums are `#[non_exhaustive]`:** Never construct schema structs with struct literals or write exhaustive `match` blocks without a trailing `_ => ...` arm on `SessionUpdate`, `ContentBlock`, `McpServer`, `StopReason`, `PermissionOptionKind`, or `RequestPermissionOutcome`.
6. **`SentRequest` auto-cancels on drop unless consumed or detached:** Dropping an unawaited `SentRequest` automatically queues a `$/cancel_request` notification. Always either `.block_task().await`, register `.on_receiving_result(...)`, or call `.detach()`.
7. **Dropping `Responder<T, V1>` without responding sends an internal error:** Ensure every code path in a request handler (including spawned tasks) calls `.respond(...)`, `.respond_with_error(...)`, or `.respond_with_internal_error(...)` exactly once.
8. **macOS Zero-Orphan Process Groups & `ChildStderr` Draining:** `tokio::process::Child::kill_on_drop(true)` only sends `SIGKILL` to the direct child PID, leaving grandchild MCP/tool processes orphaned if the CLI harness crashes or times out. Always combine `cmd.process_group(0)` (`setpgid(0, 0)`) with a `ProcessGroupGuard` calling `libc::killpg(pgid, libc::SIGTERM)` (500ms grace) followed by `libc::killpg(pgid, libc::SIGKILL)`, and spawn an async `ChildStderr` reader task so stderr pipe backpressure never blocks the agent subprocess.
