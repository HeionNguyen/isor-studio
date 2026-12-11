//! Deterministic `mock-acp-agent` (`Agent.v1()` over stdio) connecting to `ISOR_SESSION_SOCKET`
//! via `rmcp` over `UnixStream` to execute real role-scoped Studio Crew MCP tool calls.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{
    CancelNotification, ContentBlock, ContentChunk, Implementation, InitializeRequest,
    InitializeResponse, McpServer, NewSessionRequest, NewSessionResponse, PermissionOption,
    PermissionOptionKind, PromptRequest, PromptResponse, RequestPermissionOutcome,
    RequestPermissionRequest, SessionId, SessionNotification, SessionUpdate, StopReason,
    TextContent, ToolCall, ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields,
};
use agent_client_protocol::{
    Agent, ByteStreams, Client, on_receive_notification, on_receive_request,
};
use isor_core::{ClipId, DeviceId, PitchClass, ScaleMode, SectionId, TrackId};
use isor_protocol::{
    AcousticMetricsReport, AnalysisBounceMetricsArgs, ChordSetProgressionArgs, CoreFxKind,
    CoreInstrumentKind, CrewRole, InspectRangeArgs, InspectRangeResult, ListStarterPresetsArgs,
    MacroBinding, MacroTargetDevice, MacroTargetRef, McpToolId, MixerConfigureRoutingArgs,
    MixerSetStripsArgs, MixerStripPatch, QuickChoiceOption, RackConfigureChainArgs, RackFxKind,
    RackFxSpec, RackInstrumentKind, RackInstrumentSpec, RackParamUpdate,
    RackSetParamsAndMacrosArgs, ReportQuickChoicesArgs, ScoreWriteClipArgs, SectionUpsertMapArgs,
    SectionUpsertSpec, SessionSetGlobalsArgs, SidechainLinkSpec, StarterPresetCategory, TrackKind,
    TrackManageRosterArgs, TrackRosterOp,
};
use rmcp::model::{
    CallToolRequestParams, ClientCapabilities as McpClientCapabilities, ClientConfig,
    Implementation as McpImplementation,
};
use rmcp::service::{RoleClient, RunningService, ServiceExt};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::net::UnixStream;
use tokio::process::{Child, Command};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

use crate::acp_client::SCOPED_MCP_SERVER_NAME;
use crate::error::HarnessError;
use crate::router::TurnCancellationToken;

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

struct MockAgentSharedState {
    role: CrewRole,
    socket_path: PathBuf,
    session_seq: AtomicU64,
    active_cancel: Mutex<Option<Arc<TurnCancellationToken>>>,
    grandchild: AsyncMutex<Option<Child>>,
}

/// Runs the standalone `mock-acp-agent` server over OS `stdin`/`stdout` (`Agent.v1()`).
pub async fn run_mock_acp_agent_stdio() -> Result<(), HarnessError> {
    let raw_role = std::env::var("ISOR_CREW_ROLE").unwrap_or_else(|_| "producer".to_owned());
    let role = CrewRole::parse_role(raw_role.trim())?;

    let raw_socket = std::env::var("ISOR_SESSION_SOCKET").map_err(|_| {
        HarnessError::InvalidSessionConfig(
            "mock-acp-agent requires ISOR_SESSION_SOCKET environment variable".to_owned(),
        )
    })?;
    if raw_socket.trim().is_empty() {
        return Err(HarnessError::InvalidSessionConfig(
            "ISOR_SESSION_SOCKET must not be empty".to_owned(),
        ));
    }
    let socket_path = PathBuf::from(raw_socket.trim());

    let grandchild = maybe_spawn_test_grandchild(role).await;

    let state = Arc::new(MockAgentSharedState {
        role,
        socket_path,
        session_seq: AtomicU64::new(1),
        active_cancel: Mutex::new(None),
        grandchild: AsyncMutex::new(grandchild),
    });

    let state_for_new = Arc::clone(&state);
    let state_for_cancel = Arc::clone(&state);
    let state_for_prompt = Arc::clone(&state);

    let transport = ByteStreams::new(
        tokio::io::stdout().compat_write(),
        tokio::io::stdin().compat(),
    );

    Agent
        .v1()
        .name("mock-acp-agent")
        .on_receive_request(
            async move |req: InitializeRequest, responder, _cx| {
                responder.respond(InitializeResponse::new(req.protocol_version).agent_info(
                    Implementation::new("mock-acp-agent", env!("CARGO_PKG_VERSION")),
                ))
            },
            on_receive_request!(),
        )
        .on_receive_request(
            async move |req: NewSessionRequest, responder, _cx| {
                if !req.cwd.is_absolute() {
                    return responder
                        .respond_with_internal_error("NewSessionRequest.cwd must be absolute");
                }
                if req.mcp_servers.len() != 1 {
                    return responder.respond_with_internal_error(format!(
                        "expected strictly 1 scoped MCP server, got {}",
                        req.mcp_servers.len()
                    ));
                }
                match &req.mcp_servers[0] {
                    McpServer::Stdio(stdio) => {
                        if stdio.name != SCOPED_MCP_SERVER_NAME {
                            return responder.respond_with_internal_error(format!(
                                "expected MCP server '{}', got '{}'",
                                SCOPED_MCP_SERVER_NAME, stdio.name
                            ));
                        }
                        if !stdio.command.is_absolute() {
                            return responder.respond_with_internal_error(
                                "McpServerStdio.command must be an absolute path",
                            );
                        }
                    }
                    _ => {
                        return responder.respond_with_internal_error(
                            "expected McpServer::Stdio for isor-mcp-scoped",
                        );
                    }
                }

                let seq = state_for_new.session_seq.fetch_add(1, Ordering::Relaxed);
                let sess_id = format!("sess_mock_{}_{seq}", state_for_new.role.as_str());
                responder.respond(NewSessionResponse::new(sess_id))
            },
            on_receive_request!(),
        )
        .on_receive_notification(
            async move |_notif: CancelNotification, _cx| {
                let maybe_token = {
                    let guard = lock_unpoisoned(&state_for_cancel.active_cancel);
                    guard.clone()
                };
                if let Some(token) = maybe_token {
                    token.cancel();
                }
                Ok(())
            },
            on_receive_notification!(),
        )
        .on_receive_request(
            async move |req: PromptRequest, responder, cx| {
                let state_turn = Arc::clone(&state_for_prompt);
                let cancel_token = Arc::new(TurnCancellationToken::new());
                {
                    let mut guard = lock_unpoisoned(&state_turn.active_cancel);
                    if let Some(prev) = guard.replace(Arc::clone(&cancel_token)) {
                        prev.cancel();
                    }
                }

                let cx_turn = cx.clone();
                cx.spawn(async move {
                    let stop_reason =
                        handle_mock_prompt(&state_turn, &cx_turn, req, Arc::clone(&cancel_token))
                            .await;
                    {
                        let mut guard = lock_unpoisoned(&state_turn.active_cancel);
                        if guard
                            .as_ref()
                            .is_some_and(|cur| Arc::ptr_eq(cur, &cancel_token))
                        {
                            *guard = None;
                        }
                    }
                    match stop_reason {
                        Ok(reason) => responder.respond(PromptResponse::new(reason)),
                        Err(err_msg) => responder.respond_with_internal_error(err_msg),
                    }
                })
            },
            on_receive_request!(),
        )
        .connect_to(transport)
        .await
        .map_err(|err| HarnessError::AcpProtocol {
            role,
            reason: format!("mock-acp-agent stdio loop error: {err}"),
        })?;

    let mut child_guard = state.grandchild.lock().await;
    if let Some(ref mut child) = *child_guard {
        let _ = child.kill().await;
    }
    Ok(())
}

fn find_cli_flag_value(flag: &str) -> Option<String> {
    let args: Vec<String> = std::env::args().collect();
    for window in args.windows(2) {
        if window[0] == flag && !window[1].trim().is_empty() {
            return Some(window[1].trim().to_owned());
        }
    }
    let prefix = format!("{flag}=");
    for arg in &args {
        if let Some(rest) = arg.strip_prefix(&prefix)
            && !rest.trim().is_empty()
        {
            return Some(rest.trim().to_owned());
        }
    }
    None
}

async fn maybe_spawn_test_grandchild(role: CrewRole) -> Option<Child> {
    let dir_raw = find_cli_flag_value("--grandchild-dir")
        .or_else(|| std::env::var("ISOR_MOCK_GRANDCHILD_DIR").ok())?;
    let dir = PathBuf::from(dir_raw.trim());
    if dir.as_os_str().is_empty() {
        return None;
    }
    let _ = std::fs::create_dir_all(&dir);
    let child = Command::new("/bin/sleep")
        .arg("120")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    if let Some(pid) = child.id() {
        let pid_file = dir.join(format!("{}.grandchild.pid", role.as_str()));
        let _ = std::fs::write(pid_file, format!("{pid}\n"));
    }
    Some(child)
}

fn extract_prompt_text(req: &PromptRequest) -> String {
    let mut last_non_soul = String::new();
    for block in &req.prompt {
        if let ContentBlock::Text(text) = block
            && !text.text.trim_start().starts_with("<!-- isor-role-soul")
        {
            last_non_soul.clone_from(&text.text);
        }
    }
    last_non_soul
}

/// Separates the leading `<!-- isor-musical-sieve v1 -->` block from the user/router instruction.
fn extract_instruction_body(full_prompt: &str) -> &str {
    if let Some((_, after_sieve)) = full_prompt.split_once("\n\n")
        && full_prompt
            .trim_start()
            .starts_with("<!-- isor-musical-sieve")
    {
        return after_sieve.trim();
    }
    full_prompt.trim()
}

fn extract_delay_ms(instruction: &str, role: CrewRole) -> u64 {
    if let Some(start) = instruction.find("[delay_ms=") {
        let rest = &instruction[start + "[delay_ms=".len()..];
        if let Some(end) = rest.find(']')
            && let Ok(ms) = rest[..end].trim().parse::<u64>()
        {
            return ms.min(10_000);
        }
    }
    if role != CrewRole::Producer
        && let Ok(env_ms) = std::env::var("ISOR_MOCK_SPECIALIST_DELAY_MS")
        && let Ok(ms) = env_ms.trim().parse::<u64>()
    {
        return ms.min(10_000);
    }
    if let Ok(all_ms) = std::env::var("ISOR_MOCK_ALL_DELAY_MS")
        && let Ok(ms) = all_ms.trim().parse::<u64>()
    {
        return ms.min(10_000);
    }
    0
}

fn extract_delay_tag(instruction: &str) -> String {
    if let Some(start) = instruction.find("[delay_ms=") {
        let rest = &instruction[start..];
        if let Some(end) = rest.find(']') {
            return format!(" {}", &rest[..=end]);
        }
    }
    String::new()
}

fn parse_bpm_from_text(instruction: &str) -> Option<f64> {
    let lower = instruction.to_ascii_lowercase();
    let tokens: Vec<&str> = lower
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '.')
        .filter(|s| !s.is_empty())
        .collect();
    for window in tokens.windows(2) {
        if window[1] == "bpm"
            && let Ok(val) = window[0].parse::<f64>()
            && (20.0..=300.0).contains(&val)
        {
            return Some(val);
        }
        if window[0] == "bpm"
            && let Ok(val) = window[1].parse::<f64>()
            && (20.0..=300.0).contains(&val)
        {
            return Some(val);
        }
    }
    None
}

async fn connect_mcp_socket(
    socket_path: &Path,
) -> Result<RunningService<RoleClient, ClientConfig>, String> {
    let stream = UnixStream::connect(socket_path).await.map_err(|err| {
        format!(
            "failed to connect to MCP socket '{}': {err}",
            socket_path.display()
        )
    })?;
    let cfg = ClientConfig::new(
        McpClientCapabilities::default(),
        McpImplementation::new("mock-acp-agent", env!("CARGO_PKG_VERSION")),
    );
    cfg.serve(stream)
        .await
        .map_err(|err| format!("MCP client handshake failed: {err}"))
}

async fn invoke_mcp_tool<A, R>(
    mcp: &RunningService<RoleClient, ClientConfig>,
    cx: &ConnectionTo<Client>,
    session_id: &SessionId,
    call_seq: u64,
    tool: McpToolId,
    args: &A,
) -> Result<R, String>
where
    A: Serialize,
    R: DeserializeOwned,
{
    let call_id = format!("tc_{}_{call_seq}", tool.as_str().replace('.', "_"));
    let _ = cx.send_notification(SessionNotification::new(
        session_id.clone(),
        SessionUpdate::ToolCall(
            ToolCall::new(call_id.clone(), format!("Calling {}", tool.as_str()))
                .name(tool.as_str().to_owned())
                .status(ToolCallStatus::InProgress),
        ),
    ));

    let val = serde_json::to_value(args).map_err(|e| format!("encode args failed: {e}"))?;
    let map = match val {
        Value::Object(m) => m,
        _ => serde_json::Map::new(),
    };
    let params = CallToolRequestParams::new(tool.as_str().to_owned()).with_arguments(map);
    let res = mcp
        .call_tool(params)
        .await
        .map_err(|err| format!("MCP call '{}' failed: {err}", tool.as_str()))?;

    let final_status = if res.is_error == Some(true) {
        ToolCallStatus::Failed
    } else {
        ToolCallStatus::Completed
    };
    let _ = cx.send_notification(SessionNotification::new(
        session_id.clone(),
        SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
            call_id,
            ToolCallUpdateFields::new()
                .name(tool.as_str().to_owned())
                .status(final_status),
        )),
    ));

    if res.is_error == Some(true) {
        return Err(format!(
            "MCP tool '{}' returned error: {:?}",
            tool.as_str(),
            res.structured_content
        ));
    }

    let payload = res
        .structured_content
        .ok_or_else(|| format!("MCP tool '{}' missing structured_content", tool.as_str()))?;
    serde_json::from_value(payload)
        .map_err(|err| format!("failed to decode '{}' output: {err}", tool.as_str()))
}

fn send_thought_chunk(cx: &ConnectionTo<Client>, session_id: &SessionId, text: &str) {
    let _ = cx.send_notification(SessionNotification::new(
        session_id.clone(),
        SessionUpdate::AgentThoughtChunk(ContentChunk::new(ContentBlock::Text(TextContent::new(
            text,
        )))),
    ));
}

fn send_text_chunk(cx: &ConnectionTo<Client>, session_id: &SessionId, text: &str) {
    let _ = cx.send_notification(SessionNotification::new(
        session_id.clone(),
        SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(TextContent::new(
            text,
        )))),
    ));
}

async fn handle_mock_prompt(
    state: &MockAgentSharedState,
    cx: &ConnectionTo<Client>,
    req: PromptRequest,
    cancel_token: Arc<TurnCancellationToken>,
) -> Result<StopReason, String> {
    let session_id = req.session_id.clone();
    let full_prompt = extract_prompt_text(&req);
    let instruction = extract_instruction_body(&full_prompt);

    if cancel_token.is_cancelled() {
        return Ok(StopReason::Cancelled);
    }

    let delay_ms = extract_delay_ms(instruction, state.role);
    if delay_ms > 0 {
        tokio::select! {
            () = tokio::time::sleep(Duration::from_millis(delay_ms)) => {}
            () = cancel_token.cancelled() => {
                return Ok(StopReason::Cancelled);
            }
        }
    }

    let mcp = connect_mcp_socket(&state.socket_path).await?;
    let role_result = match state.role {
        CrewRole::Producer => {
            run_producer_turn(&mcp, cx, &session_id, instruction, &cancel_token).await
        }
        CrewRole::Composer => {
            run_composer_turn(&mcp, cx, &session_id, instruction, &cancel_token).await
        }
        CrewRole::Sound => run_sound_turn(&mcp, cx, &session_id, instruction, &cancel_token).await,
        CrewRole::Mixer => {
            run_mixer_turn(
                &mcp,
                cx,
                &session_id,
                &full_prompt,
                instruction,
                &cancel_token,
            )
            .await
        }
    };
    let _ = mcp.cancel().await;
    role_result
}

async fn run_producer_turn(
    mcp: &RunningService<RoleClient, ClientConfig>,
    cx: &ConnectionTo<Client>,
    session_id: &SessionId,
    instruction: &str,
    cancel_token: &TurnCancellationToken,
) -> Result<StopReason, String> {
    let lower = instruction.to_ascii_lowercase();
    send_thought_chunk(
        cx,
        session_id,
        "Inspecting musical sieve and locking session contract.",
    );

    // 1. Non-blocking ACP `RequestPermissionRequest` flow.
    if lower.contains("request_permission")
        || lower.contains("ask_permission")
        || lower.contains("permission_prompt")
    {
        let perm_req = RequestPermissionRequest::new(
            session_id.clone(),
            ToolCallUpdate::new(
                "perm_tempo_choice",
                ToolCallUpdateFields::new()
                    .name("session.set_globals".to_owned())
                    .title("Choose arrangement tempo preset".to_owned()),
            ),
            vec![
                PermissionOption::new(
                    "opt_synth_108",
                    "80s Synthwave (108 BPM)",
                    PermissionOptionKind::AllowOnce,
                ),
                PermissionOption::new(
                    "opt_lofi_86",
                    "Midnight Lo-Fi (86 BPM)",
                    PermissionOptionKind::AllowOnce,
                ),
                PermissionOption::new(
                    "opt_decline",
                    "Decline change",
                    PermissionOptionKind::RejectOnce,
                ),
            ],
        );

        let perm_fut = cx.send_request(perm_req).block_task();
        tokio::pin!(perm_fut);
        let perm_resp = tokio::select! {
            res = &mut perm_fut => res.map_err(|e| format!("permission request failed: {e}"))?,
            () = cancel_token.cancelled() => {
                return Ok(StopReason::Cancelled);
            }
        };

        let chosen_bpm = match perm_resp.outcome {
            RequestPermissionOutcome::Selected(sel) => match sel.option_id.0.as_ref() {
                "opt_lofi_86" => 86.0,
                "opt_decline" => return Ok(StopReason::Cancelled),
                _ => 108.0,
            },
            _ => return Ok(StopReason::Cancelled),
        };

        let globals = SessionSetGlobalsArgs::new(Some(chosen_bpm), None, None, None, None)
            .map_err(|e| e.to_string())?;
        let _: Value = invoke_mcp_tool(
            mcp,
            cx,
            session_id,
            1,
            McpToolId::SessionSetGlobals,
            &globals,
        )
        .await?;
        send_text_chunk(
            cx,
            session_id,
            &format!("Applied user Quick-Choice selection at {chosen_bpm:.1} BPM."),
        );
        return Ok(StopReason::EndTurn);
    }

    // 2. Non-blocking MCP `session.report_quick_choices` flow.
    if lower.contains("quick_choices")
        || lower.contains("ambiguous")
        || lower.contains("vibe_choices")
    {
        let opt_a = QuickChoiceOption::new(
            "choice_synthwave",
            "80s Synthwave",
            Some(Arc::from("108 BPM driving analog arps")),
        )
        .map_err(|e| e.to_string())?;
        let opt_b = QuickChoiceOption::new(
            "choice_neosoul",
            "Neo-Soul Pocket",
            Some(Arc::from("88 BPM warm Rhodes")),
        )
        .map_err(|e| e.to_string())?;
        let qc_args = ReportQuickChoicesArgs::new(
            "Which production direction should we lock?",
            vec![opt_a, opt_b],
        )
        .map_err(|e| e.to_string())?;
        let _: Value = invoke_mcp_tool(
            mcp,
            cx,
            session_id,
            1,
            McpToolId::SessionReportQuickChoices,
            &qc_args,
        )
        .await?;
        send_text_chunk(
            cx,
            session_id,
            "Posted Quick-Choice options so you can pick the vibe without blocking the studio.",
        );
        return Ok(StopReason::EndTurn);
    }

    // 3. Hop-cap stress test mode (`[hop_loop]`).
    if instruction.contains("[hop_loop]") {
        let inspected: InspectRangeResult = invoke_mcp_tool(
            mcp,
            cx,
            session_id,
            1,
            McpToolId::SessionInspectRange,
            &InspectRangeArgs::new(1, 5, None).map_err(|e| e.to_string())?,
        )
        .await?;
        let trk_lead = TrackId::new("trk_lead").map_err(|e| e.to_string())?;
        if !inspected.tracks.iter().any(|t| t.track_id == trk_lead) {
            let roster = TrackManageRosterArgs::new(vec![TrackRosterOp::CreateTrack {
                track_id: trk_lead,
                name: "Synth Lead".to_owned(),
                kind: TrackKind::Midi,
                register_hint: Some("C4..C6".to_owned()),
            }])
            .map_err(|e| e.to_string())?;
            let _: Value = invoke_mcp_tool(
                mcp,
                cx,
                session_id,
                2,
                McpToolId::TrackManageRoster,
                &roster,
            )
            .await?;
        }
        send_text_chunk(
            cx,
            session_id,
            "Initiating bounded hop-cap check with `@composer`.\n\n@composer [hop_loop] Verify router hop bound",
        );
        return Ok(StopReason::EndTurn);
    }

    // 4. Mode 2 — Full Parallel Crew Orchestration.
    let is_full_crew = lower.contains("full crew")
        || lower.contains("synthwave")
        || lower.contains("verse")
        || lower.contains("chorus")
        || lower.contains("parallel")
        || lower.contains("arrangement")
        || lower.contains("full track");

    if is_full_crew {
        let target_bpm = parse_bpm_from_text(instruction).unwrap_or(108.0);
        let inspected: InspectRangeResult = invoke_mcp_tool(
            mcp,
            cx,
            session_id,
            1,
            McpToolId::SessionInspectRange,
            &InspectRangeArgs::new(1, 5, None).map_err(|e| e.to_string())?,
        )
        .await?;

        let globals = SessionSetGlobalsArgs::new(
            Some(target_bpm),
            Some("4/4".to_owned()),
            Some("A".to_owned()),
            Some(ScaleMode::Aeolian),
            Some(true),
        )
        .map_err(|e| e.to_string())?;
        let _: Value = invoke_mcp_tool(
            mcp,
            cx,
            session_id,
            2,
            McpToolId::SessionSetGlobals,
            &globals,
        )
        .await?;

        let sec_id = SectionId::new("sec_verse").map_err(|e| e.to_string())?;
        let sections = SectionUpsertMapArgs::new(vec![
            SectionUpsertSpec::new(
                sec_id,
                "Verse 1",
                1,
                4,
                Some("driving-80s".to_owned()),
                Some("#4EA8DE".to_owned()),
            )
            .map_err(|e| e.to_string())?,
        ])
        .map_err(|e| e.to_string())?;
        let _: Value = invoke_mcp_tool(
            mcp,
            cx,
            session_id,
            3,
            McpToolId::SectionUpsertMap,
            &sections,
        )
        .await?;

        let chords = ChordSetProgressionArgs::new(1, "Am7:1 | Fmaj7:1 | Cmaj7:1 | G:1")
            .map_err(|e| e.to_string())?;
        let _: Value = invoke_mcp_tool(
            mcp,
            cx,
            session_id,
            4,
            McpToolId::ChordSetProgression,
            &chords,
        )
        .await?;

        let trk_lead = TrackId::new("trk_lead").map_err(|e| e.to_string())?;
        let trk_bass = TrackId::new("trk_bass").map_err(|e| e.to_string())?;
        let mut ops = Vec::with_capacity(2);
        if inspected.tracks.iter().any(|t| t.track_id == trk_lead) {
            ops.push(TrackRosterOp::SetRegisterHint {
                track_id: trk_lead,
                register_hint: Some("C4..C6".to_owned()),
            });
        } else {
            ops.push(TrackRosterOp::CreateTrack {
                track_id: trk_lead,
                name: "Synth Lead".to_owned(),
                kind: TrackKind::Midi,
                register_hint: Some("C4..C6".to_owned()),
            });
        }
        if inspected.tracks.iter().any(|t| t.track_id == trk_bass) {
            ops.push(TrackRosterOp::SetRegisterHint {
                track_id: trk_bass,
                register_hint: Some("C1..C2".to_owned()),
            });
        } else {
            ops.push(TrackRosterOp::CreateTrack {
                track_id: trk_bass,
                name: "Sub Bass".to_owned(),
                kind: TrackKind::Midi,
                register_hint: Some("C1..C2".to_owned()),
            });
        }
        let roster = TrackManageRosterArgs::new(ops).map_err(|e| e.to_string())?;
        let _: Value = invoke_mcp_tool(
            mcp,
            cx,
            session_id,
            5,
            McpToolId::TrackManageRoster,
            &roster,
        )
        .await?;

        if cancel_token.is_cancelled() {
            return Ok(StopReason::Cancelled);
        }

        let delay_suffix = extract_delay_tag(instruction);
        send_text_chunk(
            cx,
            session_id,
            &format!(
                "Locked {target_bpm:.1} BPM in A minor with 4-bar chord map and 2 MIDI tracks. "
            ),
        );
        send_text_chunk(
            cx,
            session_id,
            "Coordinating `@composer` and `@sound` in parallel while `@mixer` stands by.\n\n",
        );
        send_text_chunk(
            cx,
            session_id,
            &format!(
                "@composer Write 4-bar A-minor lead and sub-bass clips on trk_lead and trk_bass{delay_suffix}\n\
                 @sound Configure retro poly lead and sub-bass Core Rack chains with Smart Macros{delay_suffix}\n"
            ),
        );
        return Ok(StopReason::EndTurn);
    }

    // 5. Mode 1 — Fast-Path (`@producer` mutates globals and finishes with zero handoffs).
    let target_bpm = parse_bpm_from_text(instruction).unwrap_or(96.0);
    let (key_root, scale_mode) = if lower.contains("c minor") {
        (Some("C".to_owned()), Some(ScaleMode::Aeolian))
    } else if lower.contains("f minor") {
        (Some("F".to_owned()), Some(ScaleMode::Aeolian))
    } else if lower.contains("d dorian") {
        (Some("D".to_owned()), Some(ScaleMode::Dorian))
    } else {
        (None, None)
    };

    let globals = SessionSetGlobalsArgs::new(Some(target_bpm), None, key_root, scale_mode, None)
        .map_err(|e| e.to_string())?;
    let _: Value = invoke_mcp_tool(
        mcp,
        cx,
        session_id,
        1,
        McpToolId::SessionSetGlobals,
        &globals,
    )
    .await?;

    send_text_chunk(
        cx,
        session_id,
        &format!(
            "Updated session globals to {target_bpm:.1} BPM on the fast path (no `@composer` or `@sound` handoff needed)."
        ),
    );
    Ok(StopReason::EndTurn)
}

async fn run_composer_turn(
    mcp: &RunningService<RoleClient, ClientConfig>,
    cx: &ConnectionTo<Client>,
    session_id: &SessionId,
    instruction: &str,
    cancel_token: &TurnCancellationToken,
) -> Result<StopReason, String> {
    send_thought_chunk(
        cx,
        session_id,
        "Inspecting active harmonic range and register hints for IsorScore authoring.",
    );

    let inspected: InspectRangeResult = invoke_mcp_tool(
        mcp,
        cx,
        session_id,
        1,
        McpToolId::SessionInspectRange,
        &InspectRangeArgs::new(1, 5, None).map_err(|e| e.to_string())?,
    )
    .await?;

    let root_token = inspected
        .key_signature
        .split_whitespace()
        .next()
        .and_then(|tok| PitchClass::parse(tok).ok())
        .map_or("A", PitchClass::sharp_name);

    let midi_tracks: Vec<_> = inspected
        .tracks
        .iter()
        .filter(|t| t.kind == TrackKind::Midi)
        .collect();

    let mut written_tracks = Vec::new();
    for (seq, trk) in (2u64..).zip(midi_tracks) {
        if cancel_token.is_cancelled() {
            return Ok(StopReason::Cancelled);
        }
        let is_bass = trk.track_id.as_str().contains("bass")
            || trk
                .register_hint
                .as_deref()
                .is_some_and(|h| h.contains("C1") || h.contains("C2"));

        let dsl = if is_bass {
            format!(
                "1.1 : [{root_token}2] * 4.0 @112\n\
                 2.1 : [{root_token}2] * 4.0 @108\n\
                 3.1 : [{root_token}2] * 4.0 @112\n\
                 4.1 : [{root_token}2] * 4.0 @106"
            )
        } else {
            format!(
                "1.1 : [{root_token}4] * 2.0 @100\n\
                 1.3 : [{root_token}4] * 2.0 @94\n\
                 2.1 : [{root_token}4] * 4.0 @98\n\
                 3.1 : [{root_token}4] * 2.0 @102\n\
                 3.3 : [{root_token}4] * 2.0 @92\n\
                 4.1 : [{root_token}4] * 4.0 @96"
            )
        };

        let clip_id =
            ClipId::new(format!("clip_{}_v1", trk.track_id.as_str())).map_err(|e| e.to_string())?;
        let args = ScoreWriteClipArgs::new(trk.track_id.clone(), clip_id, 1, 4, dsl)
            .map_err(|e| e.to_string())?;
        let _: Value =
            invoke_mcp_tool(mcp, cx, session_id, seq, McpToolId::ScoreWriteClip, &args).await?;
        written_tracks.push(trk.track_id.as_str().to_owned());
    }

    if instruction.contains("[hop_loop]") {
        send_text_chunk(
            cx,
            session_id,
            "Authored loop test clip and handing back to `@sound`.\n\n@sound [hop_loop] Continue hop cap verification",
        );
        return Ok(StopReason::EndTurn);
    }

    let summary = if written_tracks.is_empty() {
        "Inspected score range (no MIDI tracks present yet).".to_owned()
    } else {
        format!(
            "Authored 4-bar IsorScore clips in {root_token} on {}.",
            written_tracks.join(", ")
        )
    };

    if instruction.contains("[HANDOFF") {
        send_text_chunk(
            cx,
            session_id,
            &format!(
                "{summary} Handing off to `@mixer` for acoustic verification.\n\n\
                 @mixer Run analysis.bounce_metrics on bars 1..5 and balance mixer strips\n"
            ),
        );
    } else {
        send_text_chunk(cx, session_id, &summary);
    }
    Ok(StopReason::EndTurn)
}

async fn run_sound_turn(
    mcp: &RunningService<RoleClient, ClientConfig>,
    cx: &ConnectionTo<Client>,
    session_id: &SessionId,
    instruction: &str,
    cancel_token: &TurnCancellationToken,
) -> Result<StopReason, String> {
    send_thought_chunk(
        cx,
        session_id,
        "Auditing starter presets and configuring Core Rack chains with Smart Macros.",
    );

    let _: Value = invoke_mcp_tool(
        mcp,
        cx,
        session_id,
        1,
        McpToolId::CatalogListStarterPresets,
        &ListStarterPresetsArgs {
            category: Some(StarterPresetCategory::Instrument),
        },
    )
    .await?;

    let inspected: InspectRangeResult = invoke_mcp_tool(
        mcp,
        cx,
        session_id,
        2,
        McpToolId::SessionInspectRange,
        &InspectRangeArgs::new(1, 5, None).map_err(|e| e.to_string())?,
    )
    .await?;

    let mut seq = 3u64;
    let mut configured = Vec::new();
    for trk in inspected
        .tracks
        .iter()
        .filter(|t| t.kind == TrackKind::Midi)
    {
        if cancel_token.is_cancelled() {
            return Ok(StopReason::Cancelled);
        }
        let is_bass = trk.track_id.as_str().contains("bass");
        let fx_sat_id = DeviceId::new("fx_sat").map_err(|e| e.to_string())?;
        let mut fx_chain = vec![
            RackFxSpec::new(
                fx_sat_id.clone(),
                RackFxKind::Core(CoreFxKind::TapeSaturator),
                true,
                BTreeMap::new(),
            )
            .map_err(|e| e.to_string())?,
        ];
        if !is_bass {
            let fx_rev_id = DeviceId::new("fx_rev").map_err(|e| e.to_string())?;
            fx_chain.push(
                RackFxSpec::new(
                    fx_rev_id,
                    RackFxKind::Core(CoreFxKind::LushReverb),
                    true,
                    BTreeMap::new(),
                )
                .map_err(|e| e.to_string())?,
            );
        }

        let inst_spec = RackInstrumentSpec::new(
            RackInstrumentKind::Core(CoreInstrumentKind::Poly),
            Some(Arc::from(if is_bass {
                "sub-808-punch"
            } else {
                "retro-juno-lead"
            })),
            None,
            BTreeMap::new(),
        )
        .map_err(|e| e.to_string())?;

        let cfg_args = RackConfigureChainArgs::new(trk.track_id.clone(), inst_spec, fx_chain)
            .map_err(|e| e.to_string())?;
        let _: Value = invoke_mcp_tool(
            mcp,
            cx,
            session_id,
            seq,
            McpToolId::RackConfigureChain,
            &cfg_args,
        )
        .await?;
        seq += 1;

        let macro_args = RackSetParamsAndMacrosArgs::new(
            trk.track_id.clone(),
            vec![
                RackParamUpdate::new(MacroTargetDevice::Fx(fx_sat_id.clone()), "drive", 0.35)
                    .map_err(|e| e.to_string())?,
            ],
            vec![
                MacroBinding::new(
                    1,
                    "Warmth",
                    0.5,
                    vec![
                        MacroTargetRef::new(MacroTargetDevice::Fx(fx_sat_id), "drive", 0.1, 0.75)
                            .map_err(|e| e.to_string())?,
                    ],
                )
                .map_err(|e| e.to_string())?,
            ],
        )
        .map_err(|e| e.to_string())?;
        let _: Value = invoke_mcp_tool(
            mcp,
            cx,
            session_id,
            seq,
            McpToolId::RackSetParamsAndMacros,
            &macro_args,
        )
        .await?;
        seq += 1;

        configured.push(trk.track_id.as_str().to_owned());
    }

    if instruction.contains("[hop_loop]") {
        send_text_chunk(
            cx,
            session_id,
            "Configured rack in loop test and handing back to `@composer`.\n\n@composer [hop_loop] Continue hop cap verification",
        );
        return Ok(StopReason::EndTurn);
    }

    let msg = if configured.is_empty() {
        "Audited preset catalog (no MIDI tracks present to patch).".to_owned()
    } else {
        format!(
            "Configured Core Rack chains and Smart Macros on {}.",
            configured.join(", ")
        )
    };
    send_text_chunk(cx, session_id, &msg);
    Ok(StopReason::EndTurn)
}

fn parse_bar_range_after_prefix(text: &str, prefix: &str) -> Option<(u32, u32)> {
    let mut search = text;
    while let Some(idx) = search.find(prefix) {
        let rest = &search[idx + prefix.len()..];
        let token = rest
            .split(|c: char| c.is_ascii_whitespace() || matches!(c, ',' | ';' | ')' | ']'))
            .next()
            .unwrap_or("");
        if let Some((a_str, b_str)) = token.split_once("..")
            && let (Ok(start), Ok(end)) = (a_str.parse::<u32>(), b_str.parse::<u32>())
            && start >= 1
            && end > start
        {
            return Some((start, end.min(start.saturating_add(4))));
        }
        search = rest;
    }
    None
}

fn parse_mixer_bounce_range(full_prompt: &str, instruction: &str) -> (u32, u32) {
    if let Some(range) = parse_bar_range_after_prefix(instruction, "bars ") {
        return range;
    }
    if let Some((_, alerts_section)) = full_prompt.split_once("[ACOUSTIC_ALERTS]")
        && let Some(range) = parse_bar_range_after_prefix(alerts_section, "@ ")
    {
        return range;
    }
    (1, 2)
}

async fn run_mixer_turn(
    mcp: &RunningService<RoleClient, ClientConfig>,
    cx: &ConnectionTo<Client>,
    session_id: &SessionId,
    full_prompt: &str,
    instruction: &str,
    cancel_token: &TurnCancellationToken,
) -> Result<StopReason, String> {
    let sieve_has_alerts = full_prompt.contains("[ACOUSTIC_ALERTS]");
    let thought = if sieve_has_alerts {
        "Received [ACOUSTIC_ALERTS] in sieve; running offline EBU R128 bounce analysis and remediating headroom/masking."
    } else {
        "Running offline EBU R128 bounce analysis and balancing strip headroom."
    };
    send_thought_chunk(cx, session_id, thought);

    let (bar_start, bar_end) = parse_mixer_bounce_range(full_prompt, instruction);
    let mut call_seq: u64 = 1;

    let inspected: InspectRangeResult = invoke_mcp_tool(
        mcp,
        cx,
        session_id,
        call_seq,
        McpToolId::SessionInspectRange,
        &InspectRangeArgs::new(bar_start, bar_end.max(5), None).map_err(|e| e.to_string())?,
    )
    .await?;
    call_seq = call_seq.saturating_add(1);

    let bounce_args =
        AnalysisBounceMetricsArgs::new(bar_start, bar_end, true).map_err(|e| e.to_string())?;
    let mut metrics: AcousticMetricsReport = invoke_mcp_tool(
        mcp,
        cx,
        session_id,
        call_seq,
        McpToolId::AnalysisBounceMetrics,
        &bounce_args,
    )
    .await?;
    call_seq = call_seq.saturating_add(1);

    if cancel_token.is_cancelled() {
        return Ok(StopReason::Cancelled);
    }

    let mut current_gains: BTreeMap<TrackId, f32> = inspected
        .tracks
        .iter()
        .map(|t| (t.track_id.clone(), t.gain_db))
        .collect();
    let lower_instr = instruction.to_ascii_lowercase();
    let prefer_sidechain = lower_instr.contains("sidechain") || lower_instr.contains("duck");

    for pass in 0..2_u8 {
        let master_hot = metrics.has_peak_warning();
        let master_overshoot = (metrics.true_peak_dbtp - (-2.0)).max(0.0);
        let has_hot_track = metrics
            .track_peaks_db
            .iter()
            .any(|m| m.is_clipping() || m.true_peak_dbtp.unwrap_or(m.peak_dbfs) > -1.5);
        let has_masking = !metrics.low_end_masking_pairs.is_empty();

        if pass > 0 && !master_hot && !has_hot_track && !has_masking {
            break;
        }

        let mut sidechain_links: Vec<SidechainLinkSpec> = Vec::new();
        let mut sidechain_targets: BTreeSet<TrackId> = BTreeSet::new();
        let mut hpf_targets: BTreeMap<TrackId, f32> = BTreeMap::new();

        for alert in &metrics.low_end_masking_pairs {
            let source_lower = alert.track_a.as_str().to_ascii_lowercase();
            let target_lower = alert.track_b.as_str().to_ascii_lowercase();
            let kick_to_bass = (source_lower.contains("kick") || source_lower.contains("drum"))
                && (target_lower.contains("bass") || target_lower.contains("sub"));

            if (prefer_sidechain || kick_to_bass) && sidechain_targets.insert(alert.track_b.clone())
            {
                sidechain_links.push(
                    SidechainLinkSpec::new(
                        alert.track_a.clone(),
                        alert.track_b.clone(),
                        -6.0,
                        Some(120.0),
                    )
                    .map_err(|e| e.to_string())?,
                );
            } else {
                let cutoff_hz = if alert.peak_clash_hz.is_some_and(|hz| hz >= 115.0) {
                    130.0
                } else {
                    125.0
                };
                hpf_targets
                    .entry(alert.track_b.clone())
                    .and_modify(|existing| *existing = existing.max(cutoff_hz))
                    .or_insert(cutoff_hz);
            }
        }

        let mut updates: Vec<MixerStripPatch> = Vec::new();
        for trk in &inspected.tracks {
            if trk.kind == TrackKind::Bus {
                continue;
            }
            let tid_lower = trk.track_id.as_str().to_ascii_lowercase();
            let is_bass = tid_lower.contains("bass") || tid_lower.contains("sub");
            let track_metric = metrics
                .track_peaks_db
                .iter()
                .find(|m| m.track_id == trk.track_id);
            let effective_peak = track_metric.map(|m| m.true_peak_dbtp.unwrap_or(m.peak_dbfs));
            let track_hot = track_metric
                .is_some_and(|m| m.is_clipping() || m.true_peak_dbtp.unwrap_or(m.peak_dbfs) > -1.5);

            let new_gain = if track_hot || (master_hot && effective_peak.is_none_or(|p| p > -60.0))
            {
                let cur_gain = current_gains
                    .get(&trk.track_id)
                    .copied()
                    .unwrap_or(trk.gain_db);
                let track_over = effective_peak.map_or(0.0, |tp| (tp - (-3.5)).max(0.0));
                let trim = track_over.max(master_overshoot).max(3.0);
                let raw_target = (cur_gain - trim).min(-4.5).clamp(-24.0, 0.0);
                let rounded = (raw_target * 10.0).round() / 10.0;
                current_gains.insert(trk.track_id.clone(), rounded);
                Some(rounded)
            } else if pass == 0 {
                current_gains.insert(trk.track_id.clone(), -4.5);
                Some(-4.5)
            } else {
                None
            };

            let new_hpf = if let Some(&cutoff) = hpf_targets.get(&trk.track_id) {
                Some(cutoff)
            } else if pass == 0 && !is_bass {
                Some(125.0)
            } else {
                None
            };

            let new_pan = if pass == 0 {
                Some(if is_bass { 0.0 } else { -0.1 })
            } else {
                None
            };

            if new_gain.is_some() || new_hpf.is_some() || new_pan.is_some() {
                let patch = MixerStripPatch::new(
                    trk.track_id.clone(),
                    new_gain,
                    new_pan,
                    None,
                    None,
                    new_hpf,
                    false,
                )
                .map_err(|e| e.to_string())?;
                updates.push(patch);
            }
        }

        let mut mutated = false;
        if !updates.is_empty() {
            let strips_args = MixerSetStripsArgs::new(updates).map_err(|e| e.to_string())?;
            let _: Value = invoke_mcp_tool(
                mcp,
                cx,
                session_id,
                call_seq,
                McpToolId::MixerSetStrips,
                &strips_args,
            )
            .await?;
            call_seq = call_seq.saturating_add(1);
            mutated = true;
        }

        if !sidechain_links.is_empty() {
            let routing_args = MixerConfigureRoutingArgs::new(Vec::new(), sidechain_links)
                .map_err(|e| e.to_string())?;
            let _: Value = invoke_mcp_tool(
                mcp,
                cx,
                session_id,
                call_seq,
                McpToolId::MixerConfigureRouting,
                &routing_args,
            )
            .await?;
            call_seq = call_seq.saturating_add(1);
            mutated = true;
        }

        if !mutated {
            break;
        }
        if cancel_token.is_cancelled() {
            return Ok(StopReason::Cancelled);
        }

        metrics = invoke_mcp_tool(
            mcp,
            cx,
            session_id,
            call_seq,
            McpToolId::AnalysisBounceMetrics,
            &bounce_args,
        )
        .await?;
        call_seq = call_seq.saturating_add(1);
    }

    send_text_chunk(
        cx,
        session_id,
        &format!(
            "Balanced mix headroom (LUFS={:.1}, True-Peak={:.2} dBTP, clipped_samples={}, masking_pairs={}).",
            metrics.integrated_lufs,
            metrics.true_peak_dbtp,
            metrics.clipped_samples,
            metrics.low_end_masking_pairs.len(),
        ),
    );
    Ok(StopReason::EndTurn)
}
