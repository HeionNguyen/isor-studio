//! Parser, Unix-domain-socket MCP client, and live subprocess E2E tests for `isor-cli`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use clap::Parser;
use isor_cli::{
    Cli, CliError, Commands, EXIT_OK, EXIT_PERMISSION_DENIED, EXIT_RUNTIME_ERROR, EXIT_USAGE_ERROR,
    execute_cli, parse_tool_args_object, run_cli_with_io,
};
use isor_core::TrackId;
use isor_protocol::{
    CoreInstrumentKind, CrewRole, InspectRangeArgs, McpToolId, RackConfigureChainArgs,
    RackInstrumentSpec, ScoreWriteClipArgs, SessionSetGlobalsArgs,
};
use rmcp::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ErrorCode, ErrorData, Implementation,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
    ToolAnnotations,
};
use rmcp::service::{
    QuitReason, RequestContext, RoleServer, RunningServiceCancellationToken, ServiceExt,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::net::{UnixListener, UnixStream};
use tokio::process::Command;
use tokio::sync::{Mutex, watch};
use tokio::task::JoinHandle;

const MAX_UNIX_SOCKET_PATH_BYTES: usize = 80;

static SOCKET_SEQ: AtomicU64 = AtomicU64::new(1);

fn short_test_socket_path(role: CrewRole) -> PathBuf {
    let pid = std::process::id();
    let seq = SOCKET_SEQ.fetch_add(1, Ordering::Relaxed);
    let role_code = match role {
        CrewRole::Producer => "p",
        CrewRole::Composer => "c",
        CrewRole::Sound => "s",
        CrewRole::Mixer => "m",
    };
    let path = PathBuf::from(format!("/tmp/isor-cli-test-{pid}-{seq}-{role_code}.sock"));
    assert!(
        path.as_os_str().len() <= MAX_UNIX_SOCKET_PATH_BYTES,
        "socket path '{}' exceeds {MAX_UNIX_SOCKET_PATH_BYTES} bytes",
        path.display()
    );
    path
}

#[derive(Clone)]
struct RoleScopedTestMcpServer {
    role: CrewRole,
    tool_invocations: Arc<AtomicUsize>,
}

impl RoleScopedTestMcpServer {
    fn new(role: CrewRole, tool_invocations: Arc<AtomicUsize>) -> Self {
        Self {
            role,
            tool_invocations,
        }
    }

    fn build_tools(&self) -> Result<Vec<Tool>, ErrorData> {
        let allowed = McpToolId::tools_for_role(self.role);
        let mut out = Vec::with_capacity(allowed.len());
        for tool_id in allowed {
            let schema = tool_id
                .input_json_schema()
                .map_err(|err| ErrorData::internal_error(err.to_string(), None))?;
            let annotations = ToolAnnotations::new()
                .read_only(tool_id.is_read_only())
                .destructive(false)
                .open_world(false);
            out.push(
                Tool::new(tool_id.as_str(), tool_id.description(), schema)
                    .with_annotations(annotations),
            );
        }
        Ok(out)
    }
}

fn decode_args<T: DeserializeOwned>(request: &CallToolRequestParams) -> Result<T, ErrorData> {
    let map = request.arguments.clone().unwrap_or_default();
    serde_json::from_value(Value::Object(map)).map_err(|err| {
        ErrorData::invalid_params(
            format!("invalid arguments for '{}': {err}", request.name),
            None,
        )
    })
}

impl ServerHandler for RoleScopedTestMcpServer {
    fn get_info(&self) -> ServerConfig {
        let server_name = format!("isor-mcp-{}", self.role.as_str());
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(server_name, env!("CARGO_PKG_VERSION")))
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(self.build_tools()?))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let Some(tool_id) = McpToolId::from_wire_name(request.name.as_ref()) else {
            return Err(ErrorData::invalid_params(
                format!("unknown MCP tool '{}'", request.name),
                Some(json!({ "tool": request.name })),
            ));
        };

        if !tool_id.is_allowed_for(self.role) {
            return Err(ErrorData::new(
                ErrorCode::INVALID_REQUEST,
                format!(
                    "permission denied: role {} is not permitted to invoke '{}'",
                    self.role.mention_tag(),
                    tool_id.as_str()
                ),
                Some(json!({
                    "code": "PERMISSION_DENIED",
                    "role": self.role.as_str(),
                    "tool": tool_id.as_str(),
                })),
            ));
        }

        self.tool_invocations.fetch_add(1, Ordering::SeqCst);

        match tool_id {
            McpToolId::SessionInspectRange => {
                let args: InspectRangeArgs = decode_args(&request)?;
                Ok(CallToolResult::structured(json!({
                    "bar_end": args.bar_end,
                    "bar_start": args.bar_start,
                    "role": self.role.as_str(),
                    "track_count": args.track_ids.as_ref().map_or(0, Vec::len),
                }))
                .into())
            }
            McpToolId::SessionSetGlobals => {
                let args: SessionSetGlobalsArgs = decode_args(&request)?;
                Ok(CallToolResult::structured(json!({
                    "bpm": args.bpm,
                    "has_pending_preview": true,
                    "revision_id": 2,
                    "summary": format!("Updated session BPM to {:?}", args.bpm),
                }))
                .into())
            }
            McpToolId::ScoreWriteClip => {
                let args: ScoreWriteClipArgs = decode_args(&request)?;
                if args.isor_score_dsl.contains("SCALE_VIOLATION") {
                    return Ok(CallToolResult::structured_error(json!({
                        "code": "SCORE_COMPILE_FAILED",
                        "diagnostics": [{
                            "column": 5,
                            "line": 1,
                            "message": "pitch F#4 violates locked F Minor scale",
                            "nearest_valid_pitch": "F4",
                        }],
                        "message": "score compilation failed: pitch F#4 violates locked F Minor scale",
                    }))
                    .into());
                }
                Ok(CallToolResult::structured(json!({
                    "clip_id": args.clip_id.as_str(),
                    "compiled_notes": 4,
                    "has_pending_preview": true,
                    "revision_id": 3,
                    "track_id": args.track_id.as_str(),
                }))
                .into())
            }
            McpToolId::RackConfigureChain => {
                let args: RackConfigureChainArgs = decode_args(&request)?;
                Ok(CallToolResult::structured(json!({
                    "fx_count": args.fx_chain_specs.len(),
                    "has_pending_preview": true,
                    "revision_id": 4,
                    "summary": format!("Configured rack chain on {}", args.track_id.as_str()),
                    "track_id": args.track_id.as_str(),
                }))
                .into())
            }
            other => Ok(CallToolResult::structured(json!({
                "ok": true,
                "role": self.role.as_str(),
                "tool": other.as_str(),
            }))
            .into()),
        }
    }
}

struct TestRoleSocketHandle {
    socket_path: PathBuf,
    tool_invocations: Arc<AtomicUsize>,
    clean_disconnects: Arc<AtomicUsize>,
    shutdown_tx: watch::Sender<bool>,
    active_tokens: Arc<Mutex<Vec<RunningServiceCancellationToken>>>,
    connection_tasks: Arc<Mutex<Vec<JoinHandle<()>>>>,
    accept_task: Option<JoinHandle<()>>,
}

impl TestRoleSocketHandle {
    async fn bind(role: CrewRole) -> Self {
        let socket_path = short_test_socket_path(role);
        let _ = std::fs::remove_file(&socket_path);
        let listener = UnixListener::bind(&socket_path).expect("bind short test Unix socket");

        let tool_invocations = Arc::new(AtomicUsize::new(0));
        let clean_disconnects = Arc::new(AtomicUsize::new(0));
        let active_tokens: Arc<Mutex<Vec<RunningServiceCancellationToken>>> =
            Arc::new(Mutex::new(Vec::new()));
        let connection_tasks: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

        let server = RoleScopedTestMcpServer::new(role, Arc::clone(&tool_invocations));
        let tokens_for_loop = Arc::clone(&active_tokens);
        let tasks_for_loop = Arc::clone(&connection_tasks);
        let disconnects_for_loop = Arc::clone(&clean_disconnects);

        let accept_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    accepted = listener.accept() => {
                        let Ok((stream, _addr)) = accepted else {
                            break;
                        };
                        let srv = server.clone();
                        let tokens = Arc::clone(&tokens_for_loop);
                        let disconnects = Arc::clone(&disconnects_for_loop);
                        let conn_handle = tokio::spawn(async move {
                            handle_single_connection(srv, stream, tokens, disconnects).await;
                        });
                        tasks_for_loop.lock().await.push(conn_handle);
                    }
                }
            }
        });

        Self {
            socket_path,
            tool_invocations,
            clean_disconnects,
            shutdown_tx,
            active_tokens,
            connection_tasks,
            accept_task: Some(accept_task),
        }
    }

    fn path(&self) -> &Path {
        &self.socket_path
    }

    fn invocations(&self) -> usize {
        self.tool_invocations.load(Ordering::SeqCst)
    }

    async fn await_disconnect_count(&self, expected: usize) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while self.clean_disconnects.load(Ordering::SeqCst) < expected {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {expected} clean MCP client disconnects (got {})",
                self.clean_disconnects.load(Ordering::SeqCst)
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn shutdown(mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(handle) = self.accept_task.take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
        }
        let tokens: Vec<RunningServiceCancellationToken> = {
            let mut guard = self.active_tokens.lock().await;
            std::mem::take(&mut *guard)
        };
        for token in tokens {
            token.cancel();
        }
        let tasks: Vec<JoinHandle<()>> = {
            let mut guard = self.connection_tasks.lock().await;
            std::mem::take(&mut *guard)
        };
        for task in tasks {
            let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
        }
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

impl Drop for TestRoleSocketHandle {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(ref handle) = self.accept_task {
            handle.abort();
        }
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

async fn handle_single_connection(
    server: RoleScopedTestMcpServer,
    stream: UnixStream,
    tokens: Arc<Mutex<Vec<RunningServiceCancellationToken>>>,
    clean_disconnects: Arc<AtomicUsize>,
) {
    let Ok(running) = server.serve(stream).await else {
        return;
    };
    tokens.lock().await.push(running.cancellation_token());
    if let Ok(QuitReason::Closed | QuitReason::Cancelled) = running.waiting().await {
        clean_disconnects.fetch_add(1, Ordering::SeqCst);
    }
}

#[test]
fn cli_try_parse_from_handles_global_flags_roles_and_args_without_env_mutation() {
    // 1. Global flags before subcommand.
    let parsed = Cli::try_parse_from([
        "isor-cli",
        "--socket",
        "/tmp/isor-test-p.sock",
        "--role",
        "producer",
        "--json",
        "list-tools",
    ])
    .expect("parse global flags before list-tools");
    assert_eq!(parsed.socket, Some(PathBuf::from("/tmp/isor-test-p.sock")));
    assert_eq!(parsed.role, Some(CrewRole::Producer));
    assert!(parsed.json);
    assert_eq!(parsed.command, Commands::ListTools);

    // 2. Global flags after `call` subcommand + `@`-prefixed role tag.
    let parsed_call = Cli::try_parse_from([
        "isor-cli",
        "call",
        "session.inspect_range",
        "--args",
        r#"{"bar_start":1,"bar_end":5}"#,
        "--socket",
        "/tmp/isor-test-c.sock",
        "--role",
        "@composer",
        "--json",
    ])
    .expect("parse global flags after call subcommand");
    assert_eq!(
        parsed_call.socket,
        Some(PathBuf::from("/tmp/isor-test-c.sock"))
    );
    assert_eq!(parsed_call.role, Some(CrewRole::Composer));
    assert!(parsed_call.json);
    match &parsed_call.command {
        Commands::Call(call) => {
            assert_eq!(call.tool_name, "session.inspect_range");
            assert_eq!(call.args.as_deref(), Some(r#"{"bar_start":1,"bar_end":5}"#));
        }
        other => panic!("expected Commands::Call, got {other:?}"),
    }

    // 3. `call` without `--args` defaults to `None` -> empty JSON object `{}`.
    let zero_arg_call = Cli::try_parse_from([
        "isor-cli",
        "--socket",
        "/tmp/isor-test-s.sock",
        "--role",
        "SOUND",
        "call",
        "catalog.list_starter_presets",
    ])
    .expect("parse zero-arg call");
    assert_eq!(zero_arg_call.role, Some(CrewRole::Sound));
    assert!(!zero_arg_call.json);
    assert_eq!(
        parse_tool_args_object("catalog.list_starter_presets", None).expect("default empty args"),
        serde_json::Map::new()
    );

    // 4. Reject unknown role and non-object `--args`.
    assert!(
        Cli::try_parse_from(["isor-cli", "--role", "drummer", "list-tools"]).is_err(),
        "unknown crew role must be rejected by clap value_parser"
    );
    assert!(matches!(
        parse_tool_args_object("session.set_globals", Some("[1, 2, 3]")),
        Err(CliError::InvalidArguments { .. })
    ));
    assert!(matches!(
        parse_tool_args_object("session.set_globals", Some("{unclosed")),
        Err(CliError::InvalidArguments { .. })
    ));

    // 5. Runtime directory socket resolution when `--socket` points to an existing directory.
    let pid = std::process::id();
    let seq = SOCKET_SEQ.fetch_add(1, Ordering::Relaxed);
    let runtime_dir = PathBuf::from(format!("/tmp/isor-cli-dir-{pid}-{seq}"));
    std::fs::create_dir_all(&runtime_dir).expect("create temp runtime dir");

    let dir_with_role = Cli {
        socket: Some(runtime_dir.clone()),
        role: Some(CrewRole::Mixer),
        json: false,
        command: Commands::ListTools,
    };
    assert_eq!(
        dir_with_role
            .resolve_socket_path()
            .expect("resolve <role>.sock in dir"),
        runtime_dir.join("mixer.sock")
    );

    let dir_without_role = Cli {
        socket: Some(runtime_dir.clone()),
        role: None,
        json: false,
        command: Commands::ListTools,
    };
    assert!(matches!(
        dir_without_role.resolve_socket_path(),
        Err(CliError::MissingRoleForSocketDir { .. })
    ));
    let _ = std::fs::remove_dir_all(&runtime_dir);
}

#[tokio::test]
async fn help_and_missing_socket_return_expected_exit_codes() {
    let mut out = Vec::new();
    let mut err = Vec::new();
    let help_code = run_cli_with_io(["isor-cli", "--help"], &mut out, &mut err).await;
    assert_eq!(help_code, EXIT_OK);
    assert!(err.is_empty());
    let help_str = String::from_utf8(out).expect("utf8 help");
    assert!(help_str.contains("list-tools"));
    assert!(help_str.contains("call"));
    assert!(help_str.contains("mcp-stdio"));

    let missing_cli = Cli {
        socket: None,
        role: Some(CrewRole::Producer),
        json: false,
        command: Commands::ListTools,
    };
    let missing_err = execute_cli(&missing_cli)
        .await
        .expect_err("missing socket must fail");
    assert_eq!(missing_err.exit_code(), EXIT_USAGE_ERROR);
}

#[tokio::test]
async fn subprocess_list_tools_enforces_7_6_7_7_role_matrix_in_json_and_text_modes() {
    let bin = env!("CARGO_BIN_EXE_isor-cli");
    let expected_matrix = [
        (CrewRole::Producer, 7_usize),
        (CrewRole::Composer, 6_usize),
        (CrewRole::Sound, 7_usize),
        (CrewRole::Mixer, 7_usize),
    ];

    let mut handles = Vec::with_capacity(4);
    for (role, _) in expected_matrix {
        handles.push((role, TestRoleSocketHandle::bind(role).await));
    }

    for ((role, expected_count), (_, server_handle)) in expected_matrix.iter().zip(&handles) {
        // 1. JSON mode via `ISOR_SESSION_SOCKET` and `ISOR_CREW_ROLE` env vars.
        let json_out = Command::new(bin)
            .env("ISOR_SESSION_SOCKET", server_handle.path())
            .env("ISOR_CREW_ROLE", role.as_str())
            .args(["list-tools", "--json"])
            .output()
            .await
            .expect("spawn isor-cli list-tools --json");

        assert!(
            json_out.status.success(),
            "list-tools --json failed for {role}: stderr={}",
            String::from_utf8_lossy(&json_out.stderr)
        );
        assert!(json_out.stderr.is_empty());

        let tools: Vec<Tool> =
            serde_json::from_slice(&json_out.stdout).expect("deserialize Vec<Tool> JSON");
        assert_eq!(
            tools.len(),
            *expected_count,
            "role {role} expected {expected_count} tools, got {}",
            tools.len()
        );
        for tool in &tools {
            let id = McpToolId::from_wire_name(tool.name.as_ref())
                .expect("every listed tool must map to a known McpToolId");
            assert!(
                id.is_allowed_for(*role),
                "tool '{}' must not be exposed to {role}",
                tool.name
            );
            assert_eq!(
                tool.input_schema.get("type").and_then(Value::as_str),
                Some("object"),
                "tool '{}' must expose root object schema",
                tool.name
            );
        }

        // 2. Human-readable text mode via `ISOR_SESSION_SOCKET` + `ISOR_CREW_ROLE`.
        let text_out = Command::new(bin)
            .env("ISOR_SESSION_SOCKET", server_handle.path())
            .env("ISOR_CREW_ROLE", role.as_str())
            .arg("list-tools")
            .output()
            .await
            .expect("spawn isor-cli list-tools text");

        assert!(text_out.status.success());
        assert!(text_out.stderr.is_empty());
        let text_stdout = String::from_utf8(text_out.stdout).expect("utf8 stdout");
        let lines: Vec<&str> = text_stdout.lines().collect();
        assert_eq!(lines.len(), *expected_count);
        for expected_id in McpToolId::tools_for_role(*role) {
            assert!(
                text_stdout.contains(expected_id.as_str()),
                "text list-tools for {role} missing '{}'",
                expected_id.as_str()
            );
        }

        // Both subprocess invocations must have disconnected cleanly via `client.cancel().await`.
        server_handle.await_disconnect_count(2).await;
    }

    // Verify clean socket teardown leaves zero `.sock` files on disk.
    let sock_paths: Vec<PathBuf> = handles
        .iter()
        .map(|(_, h)| h.path().to_path_buf())
        .collect();
    for (_, handle) in handles {
        handle.shutdown().await;
    }
    for path in &sock_paths {
        assert!(
            !path.exists(),
            "socket file '{}' should be unlinked after shutdown",
            path.display()
        );
    }
}

#[tokio::test]
async fn subprocess_authorized_calls_and_composer_permission_denial_and_tool_errors() {
    let bin = env!("CARGO_BIN_EXE_isor-cli");
    let producer_srv = TestRoleSocketHandle::bind(CrewRole::Producer).await;
    let composer_srv = TestRoleSocketHandle::bind(CrewRole::Composer).await;
    let sound_srv = TestRoleSocketHandle::bind(CrewRole::Sound).await;

    // 1. Authorized `@producer` call in `--json` mode (and verify determinism across 2 runs).
    let globals_args = serde_json::to_string(
        &SessionSetGlobalsArgs::new(Some(94.5), None, None, None, None).expect("valid globals"),
    )
    .expect("serialize SessionSetGlobalsArgs");

    let prod_json_1 = Command::new(bin)
        .env("ISOR_SESSION_SOCKET", producer_srv.path())
        .env("ISOR_CREW_ROLE", "producer")
        .args([
            "--json",
            "call",
            "session.set_globals",
            "--args",
            &globals_args,
        ])
        .output()
        .await
        .expect("producer call --json #1");
    let prod_json_2 = Command::new(bin)
        .env("ISOR_SESSION_SOCKET", producer_srv.path())
        .env("ISOR_CREW_ROLE", "producer")
        .args([
            "call",
            "session.set_globals",
            "--args",
            &globals_args,
            "--json",
        ])
        .output()
        .await
        .expect("producer call --json #2");

    assert!(prod_json_1.status.success());
    assert!(prod_json_2.status.success());
    assert!(prod_json_1.stderr.is_empty());
    assert_eq!(
        prod_json_1.stdout, prod_json_2.stdout,
        "JSON output must be byte-for-byte deterministic"
    );
    let parsed_json: Value = serde_json::from_slice(&prod_json_1.stdout).expect("parse call JSON");
    assert_eq!(parsed_json["bpm"], json!(94.5));
    assert_eq!(parsed_json["has_pending_preview"], json!(true));
    assert_eq!(parsed_json["revision_id"], json!(2));

    // 2. Authorized `@producer` call in human-readable text mode.
    let prod_text = Command::new(bin)
        .env("ISOR_SESSION_SOCKET", producer_srv.path())
        .env("ISOR_CREW_ROLE", "producer")
        .args(["call", "session.set_globals", "--args", &globals_args])
        .output()
        .await
        .expect("producer call text");
    assert!(prod_text.status.success());
    assert!(prod_text.stderr.is_empty());
    let text_body = String::from_utf8(prod_text.stdout).expect("utf8 text output");
    assert!(text_body.contains("tool: session.set_globals"));
    assert!(text_body.contains("bpm: 94.5"));
    assert!(text_body.contains("has_pending_preview: true"));
    producer_srv.await_disconnect_count(3).await;

    // 3. `@composer` permission denial on `@sound` tool (`rack.configure_chain`) via live subprocess!
    let rack_args = serde_json::to_string(
        &RackConfigureChainArgs::new(
            TrackId::new("trk_rhodes").expect("valid TrackId"),
            RackInstrumentSpec::core(CoreInstrumentKind::Poly),
            Vec::new(),
        )
        .expect("valid RackConfigureChainArgs"),
    )
    .expect("serialize RackConfigureChainArgs");

    let denied_text = Command::new(bin)
        .env("ISOR_SESSION_SOCKET", composer_srv.path())
        .env("ISOR_CREW_ROLE", "composer")
        .args(["call", "rack.configure_chain", "--args", &rack_args])
        .output()
        .await
        .expect("composer denied call (text)");

    assert!(
        !denied_text.status.success(),
        "@composer calling rack.configure_chain must exit with non-zero status"
    );
    assert_eq!(
        denied_text.status.code(),
        Some(i32::from(EXIT_PERMISSION_DENIED))
    );
    assert!(denied_text.stdout.is_empty());
    let denied_stderr = String::from_utf8_lossy(&denied_text.stderr);
    assert!(
        denied_stderr.contains("permission denied"),
        "expected 'permission denied' in stderr, got: {denied_stderr}"
    );
    assert!(denied_stderr.contains("rack.configure_chain"));
    assert_eq!(
        composer_srv.invocations(),
        0,
        "denied tool call must never execute handler body"
    );

    // 4. `@composer` permission denial in `--json` mode also returns non-zero exit status + structured JSON error + clean cancel.
    let denied_json = Command::new(bin)
        .env("ISOR_SESSION_SOCKET", composer_srv.path())
        .env("ISOR_CREW_ROLE", "composer")
        .args([
            "--json",
            "call",
            "rack.configure_chain",
            "--args",
            &rack_args,
        ])
        .output()
        .await
        .expect("composer denied call (--json)");
    assert!(!denied_json.status.success());
    assert_eq!(
        denied_json.status.code(),
        Some(i32::from(EXIT_PERMISSION_DENIED))
    );
    let denied_json_val: Value =
        serde_json::from_slice(&denied_json.stdout).expect("parse structured error JSON");
    assert_eq!(
        denied_json_val["error"]["data"]["code"],
        json!("PERMISSION_DENIED")
    );
    assert_eq!(
        denied_json_val["error"]["data"]["tool"],
        json!("rack.configure_chain")
    );

    // 5. Tool execution failure (`is_error == Some(true)`) returns non-zero exit status and cancels cleanly.
    let bad_score_args = json!({
        "bar_start": 1,
        "clip_id": "clip_bad",
        "isor_score_dsl": "SCALE_VIOLATION",
        "length_bars": 4,
        "track_id": "trk_rhodes",
    })
    .to_string();
    let score_fail = Command::new(bin)
        .env("ISOR_SESSION_SOCKET", composer_srv.path())
        .env("ISOR_CREW_ROLE", "composer")
        .args([
            "--json",
            "call",
            "score.write_clip",
            "--args",
            &bad_score_args,
        ])
        .output()
        .await
        .expect("composer score compile error call");
    assert!(!score_fail.status.success());
    assert_eq!(
        score_fail.status.code(),
        Some(i32::from(EXIT_RUNTIME_ERROR))
    );
    let score_fail_payload: Value =
        serde_json::from_slice(&score_fail.stdout).expect("parse structured tool failure payload");
    assert_eq!(score_fail_payload["code"], json!("SCORE_COMPILE_FAILED"));
    composer_srv.await_disconnect_count(3).await;

    // 6. Cross-socket role mismatch (`ISOR_CREW_ROLE=composer` pointed at `@sound` socket) is rejected before execution,
    //    while explicit CLI flags `--socket` + `--role` override env vars and authorize `@sound`.
    let cross_socket_denied = Command::new(bin)
        .env("ISOR_SESSION_SOCKET", sound_srv.path())
        .env("ISOR_CREW_ROLE", "composer")
        .args(["call", "rack.configure_chain", "--args", &rack_args])
        .output()
        .await
        .expect("cross-socket role mismatch");
    assert!(!cross_socket_denied.status.success());
    assert_eq!(
        cross_socket_denied.status.code(),
        Some(i32::from(EXIT_PERMISSION_DENIED))
    );
    assert_eq!(
        sound_srv.invocations(),
        0,
        "role mismatch must block execution before invoking @sound handler"
    );

    let flag_override_ok = Command::new(bin)
        .env("ISOR_SESSION_SOCKET", "/tmp/isor-cli-nonexistent.sock")
        .env("ISOR_CREW_ROLE", "composer")
        .arg("--socket")
        .arg(sound_srv.path())
        .args([
            "--role",
            "sound",
            "--json",
            "call",
            "rack.configure_chain",
            "--args",
            &rack_args,
        ])
        .output()
        .await
        .expect("CLI flags override env vars");
    assert!(flag_override_ok.status.success());
    assert_eq!(sound_srv.invocations(), 1);
    sound_srv.await_disconnect_count(2).await;

    // 7. Clean socket teardown.
    let p_path = producer_srv.path().to_path_buf();
    let c_path = composer_srv.path().to_path_buf();
    let s_path = sound_srv.path().to_path_buf();
    producer_srv.shutdown().await;
    composer_srv.shutdown().await;
    sound_srv.shutdown().await;
    assert!(!p_path.exists());
    assert!(!c_path.exists());
    assert!(!s_path.exists());
}

#[tokio::test]
async fn subprocess_zero_arg_call_and_missing_socket_error_paths() {
    let bin = env!("CARGO_BIN_EXE_isor-cli");
    let sound_srv = TestRoleSocketHandle::bind(CrewRole::Sound).await;

    // 1. Subprocess `call` omitting `--args` defaults to `{}` and succeeds.
    let zero_arg_out = Command::new(bin)
        .env("ISOR_SESSION_SOCKET", sound_srv.path())
        .env("ISOR_CREW_ROLE", "@sound")
        .args(["call", "catalog.list_starter_presets", "--json"])
        .output()
        .await
        .expect("zero-arg call --json");
    assert!(
        zero_arg_out.status.success(),
        "zero-arg call failed: {}",
        String::from_utf8_lossy(&zero_arg_out.stderr)
    );
    let zero_val: Value =
        serde_json::from_slice(&zero_arg_out.stdout).expect("parse zero-arg JSON");
    assert_eq!(zero_val["ok"], json!(true));
    assert_eq!(zero_val["tool"], json!("catalog.list_starter_presets"));
    sound_srv.await_disconnect_count(1).await;

    let s_path = sound_srv.path().to_path_buf();
    sound_srv.shutdown().await;
    assert!(!s_path.exists());

    // 2. Connecting to an unlinked/non-existent socket returns non-zero exit status cleanly.
    let dead_sock_out = Command::new(bin)
        .env("ISOR_SESSION_SOCKET", &s_path)
        .env("ISOR_CREW_ROLE", "sound")
        .args(["--json", "list-tools"])
        .output()
        .await
        .expect("dead socket call");
    assert!(!dead_sock_out.status.success());
    assert_eq!(
        dead_sock_out.status.code(),
        Some(i32::from(EXIT_RUNTIME_ERROR))
    );
    let dead_err_json: Value =
        serde_json::from_slice(&dead_sock_out.stdout).expect("dead socket JSON error");
    assert!(
        dead_err_json["error"]["message"]
            .as_str()
            .is_some_and(|msg| msg.contains("failed to connect"))
    );
}
