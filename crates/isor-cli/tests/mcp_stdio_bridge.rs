//! Integration tests for `isor-cli mcp-stdio` bidirectional stdio <-> Unix-domain-socket MCP bridging.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use clap::Parser;
use isor_cli::{
    Cli, Commands, EXIT_OK, EXIT_RUNTIME_ERROR, EXIT_USAGE_ERROR, bridge_mcp_stream,
    run_cli_with_io,
};
use isor_core::TrackId;
use isor_protocol::{
    CoreInstrumentKind, CrewRole, InspectRangeArgs, McpToolId, MixerSetStripsArgs, MixerStripPatch,
    RackConfigureChainArgs, RackInstrumentSpec, ScoreWriteClipArgs, SessionSetGlobalsArgs,
};
use rmcp::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ClientCapabilities, ClientConfig,
    ErrorCode, ErrorData, Implementation, ListToolsResult, PaginatedRequestParams,
    ServerCapabilities, ServerConfig, Tool, ToolAnnotations,
};
use rmcp::service::{
    QuitReason, RequestContext, RoleServer, RunningServiceCancellationToken, ServiceError,
    ServiceExt,
};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::process::Command;
use tokio::sync::{Mutex, watch};
use tokio::task::JoinHandle;

const MAX_UNIX_SOCKET_PATH_BYTES: usize = 80;

static CLUSTER_SEQ: AtomicU64 = AtomicU64::new(1);

fn short_cluster_runtime_dir() -> PathBuf {
    let pid = std::process::id();
    let seq = CLUSTER_SEQ.fetch_add(1, Ordering::Relaxed);
    PathBuf::from(format!("/tmp/isor-stdio-{pid}-{seq}"))
}

#[derive(Clone)]
struct AuthoritativeRoleMcpServer {
    role: CrewRole,
    tool_invocations: Arc<AtomicUsize>,
}

impl AuthoritativeRoleMcpServer {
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

impl ServerHandler for AuthoritativeRoleMcpServer {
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
                    "role": self.role.as_str(),
                }))
                .into())
            }
            McpToolId::ScoreWriteClip => {
                let args: ScoreWriteClipArgs = decode_args(&request)?;
                if args.isor_score_dsl.contains("SCALE_VIOLATION") {
                    return Ok(CallToolResult::structured_error(json!({
                        "code": "SCORE_COMPILE_FAILED",
                        "message": "pitch F#4 violates locked F Minor scale",
                    }))
                    .into());
                }
                Ok(CallToolResult::structured(json!({
                    "clip_id": args.clip_id.as_str(),
                    "compiled_notes": 4,
                    "has_pending_preview": true,
                    "track_id": args.track_id.as_str(),
                }))
                .into())
            }
            McpToolId::RackConfigureChain => {
                let args: RackConfigureChainArgs = decode_args(&request)?;
                Ok(CallToolResult::structured(json!({
                    "fx_count": args.fx_chain_specs.len(),
                    "has_pending_preview": true,
                    "track_id": args.track_id.as_str(),
                }))
                .into())
            }
            McpToolId::MixerSetStrips => {
                let args: MixerSetStripsArgs = decode_args(&request)?;
                Ok(CallToolResult::structured(json!({
                    "has_pending_preview": true,
                    "updated_strips": args.updates.len(),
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

struct RoleSocketSlot {
    role: CrewRole,
    socket_path: PathBuf,
    tool_invocations: Arc<AtomicUsize>,
    clean_disconnects: Arc<AtomicUsize>,
    active_tokens: Arc<Mutex<Vec<RunningServiceCancellationToken>>>,
    connection_tasks: Arc<Mutex<Vec<JoinHandle<()>>>>,
    accept_task: Option<JoinHandle<()>>,
}

struct TestMcpSocketCluster {
    runtime_dir: PathBuf,
    shutdown_tx: watch::Sender<bool>,
    slots: Vec<RoleSocketSlot>,
}

impl TestMcpSocketCluster {
    async fn bind() -> Self {
        let runtime_dir = short_cluster_runtime_dir();
        std::fs::create_dir_all(&runtime_dir).expect("create short cluster runtime dir");

        let roles = [
            CrewRole::Producer,
            CrewRole::Composer,
            CrewRole::Sound,
            CrewRole::Mixer,
        ];
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let mut slots = Vec::with_capacity(roles.len());

        for role in roles {
            let socket_path = runtime_dir.join(format!("{}.sock", role.as_str()));
            assert!(
                socket_path.as_os_str().len() <= MAX_UNIX_SOCKET_PATH_BYTES,
                "socket path '{}' exceeds {MAX_UNIX_SOCKET_PATH_BYTES} bytes",
                socket_path.display()
            );
            let _ = std::fs::remove_file(&socket_path);
            let listener = UnixListener::bind(&socket_path).expect("bind role Unix socket");

            let tool_invocations = Arc::new(AtomicUsize::new(0));
            let clean_disconnects = Arc::new(AtomicUsize::new(0));
            let active_tokens: Arc<Mutex<Vec<RunningServiceCancellationToken>>> =
                Arc::new(Mutex::new(Vec::new()));
            let connection_tasks: Arc<Mutex<Vec<JoinHandle<()>>>> =
                Arc::new(Mutex::new(Vec::new()));

            let server = AuthoritativeRoleMcpServer::new(role, Arc::clone(&tool_invocations));
            let tokens_loop = Arc::clone(&active_tokens);
            let tasks_loop = Arc::clone(&connection_tasks);
            let disconnects_loop = Arc::clone(&clean_disconnects);
            let mut rx = shutdown_rx.clone();

            let accept_task = tokio::spawn(async move {
                loop {
                    tokio::select! {
                        changed = rx.changed() => {
                            if changed.is_err() || *rx.borrow() {
                                break;
                            }
                        }
                        accepted = listener.accept() => {
                            let Ok((stream, _addr)) = accepted else {
                                break;
                            };
                            let srv = server.clone();
                            let tokens = Arc::clone(&tokens_loop);
                            let disconnects = Arc::clone(&disconnects_loop);
                            let handle = tokio::spawn(async move {
                                let Ok(running) = srv.serve(stream).await else {
                                    return;
                                };
                                tokens.lock().await.push(running.cancellation_token());
                                if let Ok(QuitReason::Closed | QuitReason::Cancelled) = running.waiting().await {
                                    disconnects.fetch_add(1, Ordering::SeqCst);
                                }
                            });
                            tasks_loop.lock().await.push(handle);
                        }
                    }
                }
            });

            slots.push(RoleSocketSlot {
                role,
                socket_path,
                tool_invocations,
                clean_disconnects,
                active_tokens,
                connection_tasks,
                accept_task: Some(accept_task),
            });
        }

        Self {
            runtime_dir,
            shutdown_tx,
            slots,
        }
    }

    fn runtime_dir(&self) -> &Path {
        &self.runtime_dir
    }

    fn socket_path(&self, role: CrewRole) -> &Path {
        &self
            .slots
            .iter()
            .find(|s| s.role == role)
            .expect("role slot")
            .socket_path
    }

    fn invocations(&self, role: CrewRole) -> usize {
        self.slots
            .iter()
            .find(|s| s.role == role)
            .expect("role slot")
            .tool_invocations
            .load(Ordering::SeqCst)
    }

    async fn await_disconnect_count(&self, role: CrewRole, expected: usize) {
        let slot = self
            .slots
            .iter()
            .find(|s| s.role == role)
            .expect("role slot");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while slot.clean_disconnects.load(Ordering::SeqCst) < expected {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {expected} disconnects on {} (got {})",
                role.as_str(),
                slot.clean_disconnects.load(Ordering::SeqCst)
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn shutdown(mut self) {
        let _ = self.shutdown_tx.send(true);
        for slot in &mut self.slots {
            if let Some(handle) = slot.accept_task.take() {
                let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
            }
            let tokens: Vec<RunningServiceCancellationToken> = {
                let mut guard = slot.active_tokens.lock().await;
                std::mem::take(&mut *guard)
            };
            for token in tokens {
                token.cancel();
            }
            let tasks: Vec<JoinHandle<()>> = {
                let mut guard = slot.connection_tasks.lock().await;
                std::mem::take(&mut *guard)
            };
            for task in tasks {
                let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
            }
            let _ = std::fs::remove_file(&slot.socket_path);
        }
        let _ = std::fs::remove_dir_all(&self.runtime_dir);
    }
}

impl Drop for TestMcpSocketCluster {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
        for slot in &self.slots {
            if let Some(ref handle) = slot.accept_task {
                handle.abort();
            }
            let _ = std::fs::remove_file(&slot.socket_path);
        }
        let _ = std::fs::remove_dir_all(&self.runtime_dir);
    }
}

fn to_object_map<T: serde::Serialize>(dto: &T) -> Map<String, Value> {
    match serde_json::to_value(dto).expect("serialize DTO") {
        Value::Object(map) => map,
        other => panic!("expected JSON object, got {other:?}"),
    }
}

#[test]
fn cli_parses_mcp_stdio_with_socket_flag_before_or_after_subcommand() {
    let after = Cli::try_parse_from(["isor-cli", "mcp-stdio", "--socket", "/tmp/isor-test-p.sock"])
        .expect("parse mcp-stdio --socket");
    assert_eq!(after.command, Commands::McpStdio);
    assert_eq!(after.socket, Some(PathBuf::from("/tmp/isor-test-p.sock")));
    assert_eq!(
        after.resolve_socket_path().expect("resolve socket"),
        PathBuf::from("/tmp/isor-test-p.sock")
    );

    let before = Cli::try_parse_from([
        "isor-cli",
        "--socket",
        "/tmp/isor-test-c.sock",
        "--role",
        "composer",
        "mcp-stdio",
    ])
    .expect("parse --socket before mcp-stdio");
    assert_eq!(before.command, Commands::McpStdio);
    assert_eq!(before.role, Some(CrewRole::Composer));
    assert_eq!(
        before.resolve_socket_path().expect("resolve socket"),
        PathBuf::from("/tmp/isor-test-c.sock")
    );
}

#[tokio::test]
async fn mcp_stdio_missing_or_dead_socket_never_pollutes_stdout_pipe() {
    let mut out = Vec::new();
    let mut err = Vec::new();
    let missing_code =
        run_cli_with_io(["isor-cli", "--json", "mcp-stdio"], &mut out, &mut err).await;
    assert_eq!(missing_code, EXIT_USAGE_ERROR);
    assert!(
        out.is_empty(),
        "mcp-stdio failure must never write non-JSON-RPC payloads to stdout"
    );
    assert!(String::from_utf8_lossy(&err).contains("missing session socket path"));

    let mut dead_out = Vec::new();
    let mut dead_err = Vec::new();
    let dead_code = run_cli_with_io(
        [
            "isor-cli",
            "--json",
            "mcp-stdio",
            "--socket",
            "/tmp/isor-stdio-nonexistent-socket.sock",
        ],
        &mut dead_out,
        &mut dead_err,
    )
    .await;
    assert_eq!(dead_code, EXIT_RUNTIME_ERROR);
    assert!(
        dead_out.is_empty(),
        "mcp-stdio connect error must leave stdout completely empty"
    );
    assert!(String::from_utf8_lossy(&dead_err).contains("failed to connect"));
}

#[tokio::test]
async fn subprocess_mcp_stdio_bridges_list_tools_and_call_tool_across_4_role_socket_cluster() {
    let bin = env!("CARGO_BIN_EXE_isor-cli");
    let cluster = TestMcpSocketCluster::bind().await;

    let expected_counts = [
        (CrewRole::Producer, 7_usize),
        (CrewRole::Composer, 6_usize),
        (CrewRole::Sound, 7_usize),
        (CrewRole::Mixer, 7_usize),
    ];

    for (role, expected_tool_count) in expected_counts {
        let sock_path = cluster.socket_path(role);
        let mut child = Command::new(bin)
            .args([
                "mcp-stdio",
                "--socket",
                sock_path.to_str().expect("utf8 socket path"),
            ])
            .env("ISOR_SESSION_SOCKET", sock_path)
            .env("ISOR_CREW_ROLE", role.as_str())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn isor-cli mcp-stdio subprocess");

        let child_stdin = child.stdin.take().expect("piped stdin");
        let child_stdout = child.stdout.take().expect("piped stdout");

        let client_cfg = ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("acp-harness-mcp-client", "0.1.0"),
        );
        let client = client_cfg
            .serve((child_stdout, child_stdin))
            .await
            .expect("MCP client handshake across isor-cli mcp-stdio bridge");

        let peer_info = client
            .peer()
            .peer_info()
            .expect("peer_info populated after handshake");
        let server_name = peer_info
            .server_info
            .as_ref()
            .map(|info| info.name.as_ref());
        assert_eq!(
            server_name,
            Some(format!("isor-mcp-{}", role.as_str()).as_str())
        );

        // 1. Verify `list_tools` bridges the exact role-scoped tool inventory.
        let tools = client
            .peer()
            .list_all_tools()
            .await
            .expect("list_all_tools over mcp-stdio");
        assert_eq!(tools.len(), expected_tool_count);
        let expected_names: Vec<&str> = McpToolId::tools_for_role(role)
            .into_iter()
            .map(McpToolId::as_str)
            .collect();
        let actual_names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();
        assert_eq!(actual_names, expected_names);

        // 2. Verify shared read-only `call_tool` (`session.inspect_range`) across every role socket.
        let inspect_args = to_object_map(&InspectRangeArgs {
            bar_start: 1,
            bar_end: 5,
            track_ids: None,
        });
        let inspect_res = client
            .call_tool(
                CallToolRequestParams::new("session.inspect_range").with_arguments(inspect_args),
            )
            .await
            .expect("call session.inspect_range over mcp-stdio");
        assert_ne!(inspect_res.is_error, Some(true));
        let inspect_json = inspect_res
            .structured_content
            .expect("structured inspect payload");
        assert_eq!(inspect_json["role"], json!(role.as_str()));
        assert_eq!(inspect_json["bar_start"], json!(1));
        assert_eq!(inspect_json["bar_end"], json!(5));

        // 3. Verify role-specific domain write tool over the same persistent stdio MCP session.
        match role {
            CrewRole::Producer => {
                let args = to_object_map(
                    &SessionSetGlobalsArgs::new(Some(124.0), None, None, None, None)
                        .expect("valid SessionSetGlobalsArgs"),
                );
                let res = client
                    .call_tool(
                        CallToolRequestParams::new("session.set_globals").with_arguments(args),
                    )
                    .await
                    .expect("producer session.set_globals");
                assert_eq!(
                    res.structured_content.expect("payload")["bpm"],
                    json!(124.0)
                );
            }
            CrewRole::Composer => {
                // First trigger a structured domain error and verify the stdio bridge stays healthy.
                let bad_args = to_object_map(&ScoreWriteClipArgs {
                    track_id: TrackId::new("trk_keys").expect("valid TrackId"),
                    clip_id: isor_core::ClipId::new("clip_bad").expect("valid ClipId"),
                    bar_start: 1,
                    length_bars: 4,
                    isor_score_dsl: "SCALE_VIOLATION".to_owned(),
                });
                let bad_res = client
                    .call_tool(
                        CallToolRequestParams::new("score.write_clip").with_arguments(bad_args),
                    )
                    .await
                    .expect("composer structured compile failure");
                assert_eq!(bad_res.is_error, Some(true));
                assert_eq!(
                    bad_res.structured_content.expect("error payload")["code"],
                    json!("SCORE_COMPILE_FAILED")
                );

                // Follow up on the same connection with a valid score clip write.
                let ok_args = to_object_map(&ScoreWriteClipArgs {
                    track_id: TrackId::new("trk_keys").expect("valid TrackId"),
                    clip_id: isor_core::ClipId::new("clip_intro").expect("valid ClipId"),
                    bar_start: 1,
                    length_bars: 4,
                    isor_score_dsl: "tempo 124\nbar 1: C4:q E4:q G4:h".to_owned(),
                });
                let ok_res = client
                    .call_tool(
                        CallToolRequestParams::new("score.write_clip").with_arguments(ok_args),
                    )
                    .await
                    .expect("composer valid score.write_clip");
                assert_ne!(ok_res.is_error, Some(true));
                assert_eq!(
                    ok_res.structured_content.expect("ok payload")["compiled_notes"],
                    json!(4)
                );
            }
            CrewRole::Sound => {
                let args = to_object_map(
                    &RackConfigureChainArgs::new(
                        TrackId::new("trk_keys").expect("valid TrackId"),
                        RackInstrumentSpec::core(CoreInstrumentKind::Poly),
                        Vec::new(),
                    )
                    .expect("valid RackConfigureChainArgs"),
                );
                let res = client
                    .call_tool(
                        CallToolRequestParams::new("rack.configure_chain").with_arguments(args),
                    )
                    .await
                    .expect("sound rack.configure_chain");
                assert_eq!(
                    res.structured_content.expect("payload")["track_id"],
                    json!("trk_keys")
                );
            }
            CrewRole::Mixer => {
                let patch = MixerStripPatch::new(
                    TrackId::new("trk_keys").expect("valid TrackId"),
                    Some(-3.5),
                    Some(0.0),
                    None,
                    None,
                    Some(90.0),
                    false,
                )
                .expect("valid MixerStripPatch");
                let args =
                    to_object_map(&MixerSetStripsArgs::new(vec![patch]).expect("valid args"));
                let res = client
                    .call_tool(CallToolRequestParams::new("mixer.set_strips").with_arguments(args))
                    .await
                    .expect("mixer mixer.set_strips");
                assert_eq!(
                    res.structured_content.expect("payload")["updated_strips"],
                    json!(1)
                );
            }
        }

        // 4. Clean MCP client shutdown closes child stdin -> child exits 0 with empty stderr.
        client.cancel().await.expect("clean rmcp client cancel");
        let output = tokio::time::timeout(Duration::from_secs(3), child.wait_with_output())
            .await
            .expect("isor-cli mcp-stdio exited promptly on stdin EOF")
            .expect("wait_with_output");
        assert!(
            output.status.success(),
            "mcp-stdio exited with {:?}, stderr: {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.status.code(), Some(i32::from(EXIT_OK)));
        assert!(output.stderr.is_empty());
        cluster.await_disconnect_count(role, 1).await;
    }

    assert_eq!(cluster.invocations(CrewRole::Producer), 2);
    assert_eq!(cluster.invocations(CrewRole::Composer), 3);
    assert_eq!(cluster.invocations(CrewRole::Sound), 2);
    assert_eq!(cluster.invocations(CrewRole::Mixer), 2);

    // 5. Verify socket-bound authoritative role enforcement even under spoofed `ISOR_CREW_ROLE`
    //    AND directory-mode socket resolution (`ISOR_SESSION_SOCKET=<dir>` + `ISOR_CREW_ROLE=composer`).
    let mut spoof_child = Command::new(bin)
        .args([
            "mcp-stdio",
            "--socket",
            cluster
                .socket_path(CrewRole::Composer)
                .to_str()
                .expect("utf8 path"),
        ])
        .env("ISOR_CREW_ROLE", "producer")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn spoofed-env mcp-stdio");

    let spoof_stdin = spoof_child.stdin.take().expect("stdin");
    let spoof_stdout = spoof_child.stdout.take().expect("stdout");
    let spoof_client = ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("spoof-check-client", "0.1.0"),
    )
    .serve((spoof_stdout, spoof_stdin))
    .await
    .expect("handshake on composer socket");

    // Bound socket (`composer.sock`) remains authoritative: only 6 composer tools are visible,
    // and calling `@producer`-only `session.set_globals` is rejected with `PERMISSION_DENIED`.
    let composer_tools = spoof_client
        .peer()
        .list_all_tools()
        .await
        .expect("list tools");
    assert_eq!(composer_tools.len(), 6);

    let forbidden_err = spoof_client
        .call_tool(
            CallToolRequestParams::new("session.set_globals").with_arguments(to_object_map(
                &SessionSetGlobalsArgs::new(Some(140.0), None, None, None, None)
                    .expect("valid SessionSetGlobalsArgs"),
            )),
        )
        .await
        .expect_err("composer socket must reject session.set_globals");
    match forbidden_err {
        ServiceError::McpError(err_data) => {
            assert_eq!(
                err_data.data.as_ref().and_then(|d| d.get("code")),
                Some(&json!("PERMISSION_DENIED"))
            );
        }
        other => panic!("expected ServiceError::McpError, got {other:?}"),
    }
    assert_eq!(
        cluster.invocations(CrewRole::Composer),
        3,
        "denied call must not increment @composer tool executions"
    );

    spoof_client.cancel().await.expect("cancel spoof client");
    let spoof_status = tokio::time::timeout(Duration::from_secs(3), spoof_child.wait())
        .await
        .expect("spoof child exit timeout")
        .expect("spoof child wait");
    assert!(spoof_status.success());

    // Directory-based resolution via `ISOR_SESSION_SOCKET=<runtime_dir>` + `ISOR_CREW_ROLE=mixer`.
    let mut dir_child = Command::new(bin)
        .arg("mcp-stdio")
        .env("ISOR_SESSION_SOCKET", cluster.runtime_dir())
        .env("ISOR_CREW_ROLE", "mixer")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn dir-resolved mcp-stdio");
    let dir_client = ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("dir-resolve-client", "0.1.0"),
    )
    .serve((
        dir_child.stdout.take().expect("stdout"),
        dir_child.stdin.take().expect("stdin"),
    ))
    .await
    .expect("handshake via runtime_dir + ISOR_CREW_ROLE");
    let mixer_tools = dir_client
        .peer()
        .list_all_tools()
        .await
        .expect("mixer tools");
    assert_eq!(mixer_tools.len(), 7);
    dir_client.cancel().await.expect("cancel dir client");
    let dir_status = tokio::time::timeout(Duration::from_secs(3), dir_child.wait())
        .await
        .expect("dir child exit timeout")
        .expect("dir child wait");
    assert!(dir_status.success());

    cluster.shutdown().await;
}

#[tokio::test]
async fn bridge_mcp_stream_drains_responses_on_input_eof_and_subprocess_exits_on_server_shutdown() {
    // 1. In-process `bridge_mcp_stream`: client writes pipelined frames and immediately closes
    //    input (`EOF`); bridge forwards `SHUT_WR` and drains all server frames before returning.
    let (client_sock, mut server_sock) = UnixStream::pair().expect("UnixStream pair");
    let (mut stdio_in_writer, stdio_in_reader) = tokio::io::duplex(4096);
    let (stdio_out_writer, mut stdio_out_reader) = tokio::io::duplex(4096);

    let server_task = tokio::spawn(async move {
        let mut received = Vec::new();
        server_sock
            .read_to_end(&mut received)
            .await
            .expect("read until client SHUT_WR");
        assert_eq!(
            received,
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n"
        );
        server_sock
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n")
            .await
            .expect("write response after client EOF");
        server_sock.shutdown().await.expect("shutdown server write");
    });

    let bridge_task = tokio::spawn(async move {
        bridge_mcp_stream(client_sock, stdio_in_reader, stdio_out_writer).await
    });

    stdio_in_writer
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n")
        .await
        .expect("write request");
    drop(stdio_in_writer);

    let mut response_bytes = Vec::new();
    stdio_out_reader
        .read_to_end(&mut response_bytes)
        .await
        .expect("read drained response");
    assert_eq!(
        response_bytes,
        b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n"
    );
    bridge_task
        .await
        .expect("join bridge")
        .expect("bridge_mcp_stream clean Ok");
    server_task.await.expect("join server");

    // 2. Subprocess server-side disconnect: when `McpSocketCluster` shuts down while the parent
    //    still holds `child_stdin` open, `isor-cli mcp-stdio` must exit promptly without hanging
    //    on Tokio's blocking stdin reader.
    let bin = env!("CARGO_BIN_EXE_isor-cli");
    let cluster = TestMcpSocketCluster::bind().await;
    let producer_sock = cluster.socket_path(CrewRole::Producer).to_path_buf();

    let mut child = Command::new(bin)
        .args([
            "mcp-stdio",
            "--socket",
            producer_sock.to_str().expect("utf8 path"),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn mcp-stdio for server-shutdown test");

    let mut held_stdin = child.stdin.take().expect("take stdin and keep open");
    let child_stdout = child.stdout.take().expect("take stdout");
    let mut reader = BufReader::new(child_stdout);

    held_stdin
        .write_all(
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-03-26\",\"capabilities\":{},\"clientInfo\":{\"name\":\"raw\",\"version\":\"0.1.0\"}}}\n",
        )
        .await
        .expect("send raw initialize");
    held_stdin.flush().await.expect("flush raw initialize");

    let mut init_reply = String::new();
    let read_n = tokio::time::timeout(Duration::from_secs(3), reader.read_line(&mut init_reply))
        .await
        .expect("initialize response timeout")
        .expect("read initialize response");
    assert!(read_n > 0);
    let parsed_reply: Value = serde_json::from_str(&init_reply).expect("valid JSON-RPC line");
    assert_eq!(
        parsed_reply["result"]["serverInfo"]["name"],
        json!("isor-mcp-producer")
    );

    held_stdin
        .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
        .await
        .expect("send initialized notification");
    held_stdin.flush().await.expect("flush initialized");

    // Shut down the server cluster while `held_stdin` remains alive in this scope.
    cluster.shutdown().await;

    let exit_status = tokio::time::timeout(Duration::from_secs(3), child.wait())
        .await
        .expect("mcp-stdio must not hang on open stdin when server socket closes")
        .expect("wait on child");
    assert!(exit_status.success());
    drop(held_stdin);
}
