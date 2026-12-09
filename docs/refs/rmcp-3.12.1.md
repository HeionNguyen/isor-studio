# Verified Crate Reference: `rmcp` v`3.12.1` (Rust 2024 Edition)

Authoritative, compiler-verified API surface for `rmcp = "3.12.1"` (Rust SDK for the Model Context Protocol), verified on macOS Rust 2024 (`rustc 1.100.1`, `clippy -D warnings`) with `tokio = "1.54.1"`, `serde = "1.0.229"` (`derive`, `rc`), `schemars = "1.2.3"`, and `serde_json = "1.0.154"` with zero duplicate lockfile versions.

---

## 1. Workspace Dependency & Feature Flags

```toml
# Workspace root Cargo.toml
rmcp = { version = "3.12.1", default-features = false, features = ["server", "client", "transport-async-rw", "schemars"] }
```

- **Minimal embedded Unix-socket server + client feature set:**
  - `server` enables `transport-async-rw`, `schemars`, `pastey`, and `uuid`.
  - `client` enables `tokio-stream` and `ClientHandler` / `Peer<RoleClient>` / `RunningService<RoleClient, _>`.
  - `transport-async-rw` enables `tokio/io-util` and `tokio-util/codec` for `AsyncRead + AsyncWrite` line-delimited JSON-RPC framing (including `tokio::net::UnixStream`).
  - `schemars` enables `schemars = "1.0"` (resolves directly to locked `schemars 1.2.3` with zero duplicates).
  - Disabling default features (`default-features = false`) avoids pulling optional `base64`, `chrono`, and `rmcp-macros` when using dynamic `ServerHandler::list_tools` / `call_tool` dispatch.
- **Lockfile compatibility:** `rmcp 3.12.1` aligns with workspace `tokio 1.54.1`, `serde 1.0.229` (`derive`, `rc`), `serde_json 1.0.154`, `schemars 1.2.3`, `sha2 0.11.3`, and `thiserror 2.0.21` without introducing any duplicate major versions.

---

## 2. Core Verified Signatures

### 2.1 Transport (`tokio::net::UnixStream` via `AsyncRead + AsyncWrite`)

```rust
// rmcp::transport::async_rw
impl<Role, S> IntoTransport<Role, std::io::Error, TransportAdapterAsyncCombinedRW> for S
where
    Role: ServiceRole,
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    fn into_transport(self) -> impl Transport<Role, Error = std::io::Error> + 'static;
}

impl<Role, R, W> IntoTransport<Role, std::io::Error, TransportAdapterAsyncRW> for (R, W)
where
    Role: ServiceRole,
    R: AsyncRead + Send + 'static + Unpin,
    W: AsyncWrite + Send + 'static + Unpin,
{
    fn into_transport(self) -> impl Transport<Role, Error = std::io::Error> + 'static;
}

// Default line cap for AsyncRwTransport: 16 MiB
pub const DEFAULT_MAX_LINE_LENGTH: usize = 16 * 1024 * 1024;
```

- `tokio::net::UnixStream` implements `AsyncRead + AsyncWrite + Send + 'static`, so it can be passed **directly** to `handler.serve(stream).await` on both server and client sides (internally splits via `tokio::io::split`).
- To customize the max incoming JSON-RPC line length, construct `AsyncRwTransport::new(reader, writer).with_max_line_length(bytes)` from `(read_half, write_half)`.

### 2.2 `ServerHandler` & Dynamic Tool Dispatch

```rust
use rmcp::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock,
    ErrorCode, ErrorData, Implementation, ListToolsResult, PaginatedRequestParams,
    ServerCapabilities, ServerConfig, Tool, ToolAnnotations,
};
use rmcp::service::{RequestContext, RoleServer};

pub trait ServerHandler: Sized + Send + Sync + 'static {
    fn get_info(&self) -> ServerConfig { ... }

    fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, ErrorData>> + Send + '_ { ... }

    fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<CallToolResponse, ErrorData>> + Send + '_ { ... }
}
```

> **v3 Breaking API Notes (verified in `3.12.1`):**
> - `ServerHandler::get_info` returns `ServerConfig` (`pub type ServerConfig = InitializeResult`). The older `ServerInfo` / `ClientInfo` aliases are `#[deprecated]`.
> - `ServerHandler::call_tool` returns `Result<CallToolResponse, ErrorData>`, **not** `Result<CallToolResult, ErrorData>`. Convert `CallToolResult` with `.into()` (uses `impl From<CallToolResult> for CallToolResponse` -> `CallToolResponse::Complete(result)`).
> - `CallToolResult`, `CallToolRequestParams`, `Tool`, and `ServerCapabilities` are `#[non_exhaustive]` — always construct via constructors/builders rather than struct literals.
> - `CallToolResult::success` / `CallToolResult::error` take `Vec<ContentBlock>` (e.g., `ContentBlock::text(...)`).

### 2.3 Structured Results vs Protocol Errors (`CallToolResult` vs `ErrorData`)

```rust
// Successful unstructured or structured tool results:
CallToolResult::success(vec![ContentBlock::text("ok")])
CallToolResult::structured(serde_json::json!({ "events": 2 }))

// Caller-visible tool execution failure (is_error = Some(true)):
CallToolResult::error(vec![ContentBlock::text("invalid window")])
CallToolResult::structured_error(serde_json::json!({
    "code": "INVALID_WINDOW",
    "message": "end_beat must be greater than start_beat",
}))

// JSON-RPC protocol errors (returned as Err(ErrorData), received by client as ServiceError::McpError(ErrorData)):
ErrorData::new(ErrorCode::INVALID_REQUEST, "role does not permit tool", Some(json!({ ... })))
ErrorData::invalid_params("invalid arguments", Some(json!({ ... })))
ErrorData::internal_error("backend unavailable", None)
ErrorData::resource_not_found("missing resource", None)
```

- Use `Ok(CallToolResult::structured_error(...).into())` when the request routed to a permitted tool but domain validation or execution failed and the caller/model must see the structured error payload.
- Use `Err(ErrorData::...)` for protocol-level rejections (unknown tool, malformed arguments, role/permission denial).

### 2.4 Client Handshake, Tool Calls & Clean Shutdown

```rust
use rmcp::model::{CallToolRequestParams, ClientCapabilities, ClientConfig, Implementation};
use rmcp::service::ServiceExt;

// ClientConfig = InitializeRequestParams; construct with ::new(capabilities, implementation)
let client_cfg = ClientConfig::new(
    ClientCapabilities::default(),
    Implementation::new("isor-cli", "0.1.0"),
);
let client = client_cfg.serve(unix_stream).await?;

// List all tools (handles pagination up to DEFAULT_LIST_ALL_MAX_PAGES = 64)
let tools: Vec<Tool> = client.peer().list_all_tools().await?;

// Invoke a tool (returns Result<CallToolResult, ServiceError>)
let params = CallToolRequestParams::new("sieve_query").with_arguments(args_map);
let result: CallToolResult = client.call_tool(params).await?;

// Clean consuming shutdown (disarms DropGuard, closes transport, awaits loop exit)
let quit_reason = client.cancel().await?;
```

- `impl ClientHandler for () {}` and `impl ClientHandler for ClientConfig` are both built in — no custom client handler struct is required for standard tool clients.
- On the server side, each accepted `UnixStream` spawns `handler.serve(stream).await`:
  - Save `running.cancellation_token()` (`RunningServiceCancellationToken`) to cancel active sessions on server shutdown.
  - Await `running.waiting().await` in a spawned task per connection; when the client cancels or closes the socket, `waiting()` resolves cleanly with `Ok(QuitReason::Closed)` or `Ok(QuitReason::Cancelled)`.
  - Remove the Unix socket file on graceful server exit (and remove any stale socket before `UnixListener::bind`).

---

## 3. Role-Scoped Embedded Server & Unix Socket Pattern

```rust
use rmcp::handler::server::common::{schema_for_empty_input, schema_for_input};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ErrorCode, ErrorData,
    Implementation, ListToolsResult, PaginatedRequestParams, ServerCapabilities,
    ServerConfig, Tool, ToolAnnotations,
};
use rmcp::service::{RequestContext, RoleServer, ServiceExt};
use rmcp::ServerHandler;
use serde_json::{Value, json};
use tokio::net::UnixListener;
use tokio::sync::watch;

impl ServerHandler for RoleScopedMcpServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("isor-studio", "0.1.0"))
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let query_schema = schema_for_input::<SieveQueryArgs>()
            .map_err(|e| ErrorData::internal_error(e, None))?;
        let mut tools = vec![
            Tool::new("sieve_query", "Query musical events in a beat window", query_schema)
                .with_annotations(ToolAnnotations::new().read_only(true).open_world(false)),
        ];
        if self.role.can_mutate_score() {
            tools.push(
                Tool::new("add_note", "Insert a MIDI note", schema_for_empty_input())
                    .with_input_schema::<AddNoteArgs>(),
            );
        }
        Ok(ListToolsResult::with_all_items(tools))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        // Enforce the same role gate in call_tool as in list_tools
        match request.name.as_ref() {
            "sieve_query" => {
                let args: SieveQueryArgs = serde_json::from_value(Value::Object(
                    request.arguments.unwrap_or_default(),
                ))
                .map_err(|e| ErrorData::invalid_params(e.to_string(), None))?;
                Ok(CallToolResult::structured(json!({ "start": args.start_beat })).into())
            }
            "add_note" if !self.role.can_mutate_score() => Err(ErrorData::new(
                ErrorCode::INVALID_REQUEST,
                "role does not permit add_note",
                Some(json!({ "tool": "add_note" })),
            )),
            other => Err(ErrorData::invalid_params(format!("unknown tool: {other}"), None)),
        }
    }
}
```

---

## 4. Pitfalls & Gotchas

1. **No `ClientConfig::default().with_client_info(...)`:** `InitializeRequestParams` (`ClientConfig`) has `ClientConfig::new(capabilities, Implementation::new(name, version))` — there is no `.with_client_info()` builder method.
2. **Always enforce role checks in `call_tool` as well as `list_tools`:** Hiding a tool from `list_tools` does not prevent a client from sending a direct `tools/call` for that tool name.
3. **`Tool::with_input_schema::<T>()` panics on non-object root schemas:** Prefer `schema_for_input::<T>() -> Result<Arc<JsonObject>, String>` when building schemas dynamically if error handling is desired; both validate `type == "object"` and strip top-level `title`/`description`.
4. **DropGuard cancellation:** Dropping a `RunningService` cancels the background task asynchronously without awaiting cleanup. Always call `running.cancel().await` on client exit so the socket flushes and closes deterministically.
