//! Embedded role-scoped `rmcp` server ([`RoleScopedMcpServer`]) and 4-role Unix domain socket
//! cluster ([`McpSocketCluster`]) enforcing dual `list_tools` + `call_tool` authorization and
//! disjoint `.isor-cache/preview/` file staging.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use isor_core::{BarBeat, Scale, Tick, TrackId};
use isor_protocol::{
    ActionPillTarget, AnalysisBounceMetricsArgs, CatalogSearchPluginsArgs,
    CatalogSearchSamplesArgs, ChordSetProgressionArgs, CompiledMidiClip, CoreRackSpec, CrewRole,
    CrewTurnEvent, FormatError, ISOR_SCORE_V1_HEADER, InspectRangeArgs, InspectRangeResult,
    ListStarterPresetsArgs, LoopRange, MAX_MIDI_VELOCITY, MIN_MIDI_VELOCITY, MIXER_TOML_FILE,
    MacroTargetDevice, MacroTargetRef, McpToolId, MixerConfigureRoutingArgs, MixerSendSpec,
    MixerSetStripsArgs, MixerWriteAutomationArgs, ProtocolError, RACKS_DIR, RackConfigureChainArgs,
    RackInstrumentKind, RackSetParamsAndMacrosArgs, ReportQuickChoicesArgs,
    ReportQuickChoicesResult, SCORES_DIR, SESSION_TOML_FILE, ScoreClipMode, ScoreClipTransform,
    ScoreCompileFailureDto, ScoreDeleteClipArgs, ScoreDiagnostic, ScoreDiagnosticKind,
    ScoreToolDiagnostic, ScoreTransformClipArgs, ScoreWriteClipArgs, ScoreWriteClipResult,
    SectionUpsertMapArgs, SessionSetGlobalsArgs, TrackKind, TrackManageRosterArgs,
    TrackRangeInspection, TrackRosterOp, TurnId, round_bpm, round_db_f32,
};
use isor_score::{
    AuthoredNoteInput, ScoreCompileContext, compile_score, format_score, humanize_authored_notes,
};
use isor_session::{PreviewMutationPlan, SessionBackend};
use rmcp::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ErrorCode, ErrorData, Implementation,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
    ToolAnnotations,
};
use rmcp::service::{RequestContext, RoleServer, RunningServiceCancellationToken, ServiceExt};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::watch;
use tokio::task::{JoinHandle, JoinSet};

use crate::analysis::compute_acoustic_comparison_for_states;
use crate::catalog::McpCatalogStore;
use crate::error::HarnessError;
use crate::preview_guard::PreviewFileGuard;

/// Hard upper bound (`80` bytes) on `<runtime_dir>/<role>.sock` paths so macOS `SUN_LEN` (`104` bytes)
/// is never exceeded even when `TMPDIR` is deeply nested.
pub const MAX_MCP_SOCKET_PATH_BYTES: usize = 80;

/// Canonical 4-role Studio Crew socket roster.
pub const ALL_CREW_ROLES: [CrewRole; 4] = [
    CrewRole::Producer,
    CrewRole::Composer,
    CrewRole::Sound,
    CrewRole::Mixer,
];

/// Bounded grace window awaited during [`McpSocketCluster::shutdown`] before aborting hung tasks.
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

static CLUSTER_INSTANCE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Generates a unique short runtime directory `/tmp/isor-mcp-<pid>-<seq>` guaranteed to produce
/// `<role>.sock` paths well under [`MAX_MCP_SOCKET_PATH_BYTES`].
#[must_use]
pub fn default_mcp_runtime_dir() -> PathBuf {
    let pid = std::process::id();
    let seq = CLUSTER_INSTANCE_SEQ.fetch_add(1, Ordering::Relaxed);
    PathBuf::from(format!("/tmp/isor-mcp-{pid:x}-{seq:x}"))
}

/// Validates that `sock_path` fits within [`MAX_MCP_SOCKET_PATH_BYTES`].
pub fn validate_socket_path_len(sock_path: &Path) -> Result<(), HarnessError> {
    let byte_len = sock_path.as_os_str().as_encoded_bytes().len();
    if byte_len > MAX_MCP_SOCKET_PATH_BYTES {
        return Err(HarnessError::SocketPathTooLong {
            path: sock_path.to_path_buf(),
            byte_len,
            max_bytes: MAX_MCP_SOCKET_PATH_BYTES,
        });
    }
    Ok(())
}

fn lock_tokens(
    mutex: &Mutex<BTreeMap<u64, RunningServiceCancellationToken>>,
) -> std::sync::MutexGuard<'_, BTreeMap<u64, RunningServiceCancellationToken>> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// RAII guard removing a finished connection's [`RunningServiceCancellationToken`] on task exit.
struct ActiveConnectionGuard {
    conn_id: u64,
    active_tokens: Arc<Mutex<BTreeMap<u64, RunningServiceCancellationToken>>>,
}

impl Drop for ActiveConnectionGuard {
    fn drop(&mut self) {
        let mut guard = lock_tokens(&self.active_tokens);
        let _ = guard.remove(&self.conn_id);
    }
}

/// RAII rollback guard cleaning up partially bound Unix sockets and accept tasks if cluster bind fails.
struct PartialClusterBindGuard {
    armed: bool,
    owns_runtime_dir: bool,
    runtime_dir: PathBuf,
    bound_sockets: Vec<PathBuf>,
    shutdown_tx: watch::Sender<bool>,
    accept_handles: Vec<JoinHandle<()>>,
}

impl PartialClusterBindGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PartialClusterBindGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let _ = self.shutdown_tx.send(true);
        for handle in self.accept_handles.drain(..) {
            handle.abort();
        }
        for sock in &self.bound_sockets {
            let _ = std::fs::remove_file(sock);
        }
        if self.owns_runtime_dir {
            let _ = std::fs::remove_dir_all(&self.runtime_dir);
        }
    }
}

fn decode_tool_args<T: DeserializeOwned>(request: &CallToolRequestParams) -> Result<T, ErrorData> {
    let map: Map<String, Value> = request.arguments.clone().unwrap_or_default();
    serde_json::from_value(Value::Object(map)).map_err(|err| {
        ErrorData::invalid_params(
            format!("invalid arguments for '{}': {err}", request.name),
            Some(json!({ "tool": request.name })),
        )
    })
}

fn encode_structured_ok<T: Serialize>(value: &T) -> Result<CallToolResponse, ErrorData> {
    let json_val = serde_json::to_value(value).map_err(|err| {
        ErrorData::internal_error(format!("failed to serialize tool output: {err}"), None)
    })?;
    Ok(CallToolResult::structured(json_val).into())
}

fn encode_structured_err<T: Serialize>(value: &T) -> Result<CallToolResponse, ErrorData> {
    let json_val = serde_json::to_value(value).map_err(|err| {
        ErrorData::internal_error(
            format!("failed to serialize structured error output: {err}"),
            None,
        )
    })?;
    Ok(CallToolResult::structured_error(json_val).into())
}

fn map_protocol_error(tool: McpToolId, err: ProtocolError) -> Result<CallToolResponse, ErrorData> {
    match err {
        ProtocolError::PermissionDenied {
            role,
            target,
            reason,
        } => Err(ErrorData::new(
            ErrorCode::INVALID_REQUEST,
            format!(
                "permission denied for {} on '{target}': {reason}",
                role.mention_tag()
            ),
            Some(json!({
                "code": "PERMISSION_DENIED",
                "role": role.as_str(),
                "target": target,
                "tool": tool.as_str(),
            })),
        )),
        other => encode_structured_err(&json!({
            "code": "TOOL_EXECUTION_ERROR",
            "tool": tool.as_str(),
            "message": other.to_string(),
        })),
    }
}

fn map_harness_error(tool: McpToolId, err: HarnessError) -> Result<CallToolResponse, ErrorData> {
    match err {
        HarnessError::Protocol(pe) => map_protocol_error(tool, pe),
        HarnessError::Format(fe) => map_protocol_error(tool, ProtocolError::Format(fe)),
        HarnessError::Core(ce) => map_protocol_error(tool, ProtocolError::Core(ce)),
        HarnessError::Session(se) => map_protocol_error(tool, ProtocolError::from(se)),
        HarnessError::Analysis(ae) => {
            map_protocol_error(tool, ProtocolError::from(HarnessError::Analysis(ae)))
        }
        other => Err(ErrorData::internal_error(other.to_string(), None)),
    }
}

/// Normalizes a caller's `isor_score_dsl` payload for `score.write_clip`, returning
/// `(normalized_document, synthesized_prefix_line_count)` so compiler diagnostics preserve
/// 1-indexed line coordinates relative to `raw_dsl`.
fn normalize_write_clip_dsl(args: &ScoreWriteClipArgs) -> (String, u32) {
    let first_code_line = args
        .isor_score_dsl
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#'));

    match first_code_line {
        Some(first) if first.starts_with('@') => (args.isor_score_dsl.clone(), 0),
        Some(first)
            if first.starts_with("[clip")
                || first.starts_with("groove")
                || first.starts_with("humanize") =>
        {
            let has_clip_block = args
                .isor_score_dsl
                .lines()
                .map(str::trim)
                .any(|l| l.starts_with("[clip"));
            if has_clip_block {
                (
                    format!("{ISOR_SCORE_V1_HEADER}\n{}", args.isor_score_dsl),
                    1,
                )
            } else {
                let end_bar = args.bar_start.saturating_add(args.length_bars);
                (
                    format!(
                        "{ISOR_SCORE_V1_HEADER}\n[clip \"{}\" bars={}..{end_bar}]\n{}",
                        args.clip_id, args.bar_start, args.isor_score_dsl
                    ),
                    2,
                )
            }
        }
        _ => {
            let end_bar = args.bar_start.saturating_add(args.length_bars);
            (
                format!(
                    "{ISOR_SCORE_V1_HEADER}\n[clip \"{}\" bars={}..{end_bar}]\n{}",
                    args.clip_id, args.bar_start, args.isor_score_dsl
                ),
                2,
            )
        }
    }
}

fn adjust_score_diagnostic(diag: &ScoreDiagnostic, prefix_lines: u32) -> ScoreToolDiagnostic {
    ScoreToolDiagnostic {
        line: diag.span.line.saturating_sub(prefix_lines).max(1),
        column: diag.span.column.max(1),
        message: diag.message.to_string(),
        suggested_pitch: diag.suggested_pitch.map(|p| p.to_string()),
    }
}

/// Role-locked embedded MCP server fixing `authoritative_role` at socket bind time.
///
/// Even if a connected subprocess alters `ISOR_CREW_ROLE` or injects extra JSON arguments,
/// `authoritative_role` strictly governs `list_tools`, `call_tool`, and `.isor-cache/preview/` writes.
#[derive(Clone)]
pub struct RoleScopedMcpServer {
    authoritative_role: CrewRole,
    backend: Arc<SessionBackend>,
    catalog: Arc<McpCatalogStore>,
    turn_id: Option<TurnId>,
    shared_turn_id: Option<Arc<AtomicU64>>,
}

impl RoleScopedMcpServer {
    /// Creates a role-scoped MCP server backed by `backend` and the built-in default catalog.
    #[must_use]
    pub fn new(authoritative_role: CrewRole, backend: Arc<SessionBackend>) -> Self {
        Self {
            authoritative_role,
            backend,
            catalog: Arc::new(McpCatalogStore::with_builtin_defaults()),
            turn_id: None,
            shared_turn_id: None,
        }
    }

    /// Creates a role-scoped MCP server with an explicit [`McpCatalogStore`].
    #[must_use]
    pub fn with_catalog(
        authoritative_role: CrewRole,
        backend: Arc<SessionBackend>,
        catalog: Arc<McpCatalogStore>,
    ) -> Self {
        Self {
            authoritative_role,
            backend,
            catalog,
            turn_id: None,
            shared_turn_id: None,
        }
    }

    /// Attaches an optional Studio Crew [`TurnId`] to emitted [`isor_protocol::ActionPill`]s
    /// and [`isor_protocol::QuickChoicePrompt`]s.
    #[must_use]
    pub const fn with_turn_id(mut self, turn_id: Option<TurnId>) -> Self {
        self.turn_id = turn_id;
        self
    }

    #[must_use]
    pub(crate) fn with_shared_turn_id(mut self, shared_turn_id: Arc<AtomicU64>) -> Self {
        self.shared_turn_id = Some(shared_turn_id);
        self
    }

    #[must_use]
    fn effective_turn_id(&self) -> Option<TurnId> {
        if self.turn_id.is_some() {
            return self.turn_id;
        }
        self.shared_turn_id.as_ref().and_then(|cell| {
            let raw = cell.load(Ordering::Acquire);
            (raw != 0).then(|| TurnId::new(raw))
        })
    }

    #[must_use]
    pub const fn authoritative_role(&self) -> CrewRole {
        self.authoritative_role
    }

    #[must_use]
    pub const fn role(&self) -> CrewRole {
        self.authoritative_role
    }

    #[must_use]
    pub const fn backend(&self) -> &Arc<SessionBackend> {
        &self.backend
    }

    #[must_use]
    pub const fn catalog(&self) -> &Arc<McpCatalogStore> {
        &self.catalog
    }

    /// Returns a [`PreviewFileGuard`] scoped to `self.authoritative_role` and `backend.project_path()`.
    #[must_use]
    pub fn preview_file_guard(&self) -> PreviewFileGuard {
        PreviewFileGuard::new(self.authoritative_role, self.backend.project_path())
    }

    /// Returns the deterministic list of [`McpToolId`]s permitted for `self.authoritative_role`
    /// (`7` for `Producer`, `6` for `Composer`, `7` for `Sound`, `7` for `Mixer`).
    #[must_use]
    pub fn allowed_tool_ids(&self) -> Vec<McpToolId> {
        McpToolId::tools_for_role(self.authoritative_role)
    }

    /// Builds the Draft 2020-12 [`rmcp::model::Tool`] descriptors exposed by `tools/list`.
    pub fn build_rmcp_tools(&self) -> Result<Vec<Tool>, FormatError> {
        let allowed = self.allowed_tool_ids();
        let mut tools = Vec::with_capacity(allowed.len());
        for tool_id in allowed {
            let input_schema = tool_id.input_json_schema()?;
            let annotations = ToolAnnotations::new()
                .read_only(tool_id.is_read_only())
                .destructive(false)
                .open_world(false);
            tools.push(
                Tool::new(tool_id.as_str(), tool_id.description(), input_schema)
                    .with_annotations(annotations),
            );
        }
        Ok(tools)
    }

    fn execute_inspect_range(&self, args: InspectRangeArgs) -> Result<CallToolResponse, ErrorData> {
        let (state, revision_id, has_pending_preview) = self.backend.preview_or_base_state();

        if let Some(ref requested_ids) = args.track_ids {
            for tid in requested_ids {
                if state.track(tid).is_none() {
                    return map_protocol_error(
                        McpToolId::SessionInspectRange,
                        ProtocolError::NotFound {
                            kind: "TrackId",
                            id: tid.to_string(),
                        },
                    );
                }
            }
        }

        let r_start = u64::from(args.bar_start);
        let r_end = u64::from(args.bar_end);

        let sections = state
            .sections()
            .iter()
            .filter(|sec| u64::from(sec.bar_start) < r_end && r_start < sec.end_bar_exclusive())
            .cloned()
            .collect();

        let chords = state
            .chords()
            .iter()
            .filter(|ch| ch.position.bar >= args.bar_start && ch.position.bar < args.bar_end)
            .map(isor_protocol::ChordEvent::to_wire_string)
            .collect();

        let start_tick = state
            .tempo_map()
            .bar_beat_to_tick(BarBeat::new(args.bar_start, 1, 0))
            .map(Tick::as_u64)
            .unwrap_or(0);
        let end_tick = state
            .tempo_map()
            .bar_beat_to_tick(BarBeat::new(args.bar_end, 1, 0))
            .map(Tick::as_u64)
            .unwrap_or(u64::MAX);
        let sr = state.tempo_map().sample_rate().max(1);

        let mut tracks = Vec::new();
        for trk in state.tracks().iter() {
            if let Some(ref filter_ids) = args.track_ids
                && !filter_ids.iter().any(|id| *id == trk.id)
            {
                continue;
            }

            let instrument_kind = match trk.kind {
                TrackKind::Midi => Some(trk.resolved_rack().instrument.kind.wire_id().to_owned()),
                TrackKind::Audio | TrackKind::Bus => trk
                    .rack
                    .as_ref()
                    .map(|r| r.instrument.kind.wire_id().to_owned()),
            };
            let fx_kinds: Vec<String> = trk
                .rack
                .as_ref()
                .map(|r| {
                    r.fx_chain
                        .iter()
                        .map(|fx| fx.kind.wire_id().to_owned())
                        .collect()
                })
                .unwrap_or_default();

            let overlapping_midi: Vec<CompiledMidiClip> = trk
                .clips
                .iter()
                .filter(|c| u64::from(c.bar_start) < r_end && r_start < c.end_bar_exclusive())
                .map(|c| (**c).clone())
                .collect();
            let midi_clip_count = u32::try_from(overlapping_midi.len()).unwrap_or(u32::MAX);
            let score_excerpt = if overlapping_midi.is_empty() {
                None
            } else {
                Some(format_score(&overlapping_midi, state.time_signature()))
            };

            let overlapping_audio = trk
                .audio_clips
                .iter()
                .filter(|ac| {
                    let ac_start = ac.start_tick.as_u64();
                    let start_samp = state.tempo_map().tick_to_sample(ac.start_tick).as_u64();
                    let dur_frames = if ac.sample_rate == sr || ac.sample_rate == 0 {
                        ac.duration_frames
                    } else {
                        ((u128::from(ac.duration_frames) * u128::from(sr))
                            / u128::from(ac.sample_rate)) as u64
                    };
                    let end_samp = start_samp.saturating_add(dur_frames.max(1));
                    let ac_end = state
                        .tempo_map()
                        .sample_to_tick(isor_core::SamplePos::new(end_samp))
                        .as_u64();
                    ac_start < end_tick && start_tick < ac_end
                })
                .count();
            let audio_clip_count = u32::try_from(overlapping_audio).unwrap_or(u32::MAX);

            tracks.push(TrackRangeInspection {
                track_id: trk.id.clone(),
                name: trk.name.to_string(),
                kind: trk.kind,
                register_hint: trk.register_hint.as_ref().map(ToString::to_string),
                gain_db: round_db_f32(trk.gain_db),
                pan: round_db_f32(trk.pan),
                mute: trk.mute,
                solo: trk.solo,
                hpf_hz: trk.hpf_hz.map(round_db_f32),
                instrument_kind,
                fx_kinds,
                score_excerpt,
                midi_clip_count,
                audio_clip_count,
            });
        }

        let scale = state.scale();
        let result = InspectRangeResult {
            revision_id,
            has_pending_preview,
            bpm: round_bpm(state.bpm()),
            time_signature: state.time_signature().to_string(),
            key_signature: format!("{} {:?}", scale.root, scale.mode),
            scale_lock: scale.scale_lock,
            sections,
            chords,
            tracks,
        };
        encode_structured_ok(&result)
    }

    fn execute_list_starter_presets(
        &self,
        args: ListStarterPresetsArgs,
    ) -> Result<CallToolResponse, ErrorData> {
        match self.catalog.list_starter_presets(&args) {
            Ok(res) => encode_structured_ok(&res),
            Err(err) => map_protocol_error(
                McpToolId::CatalogListStarterPresets,
                ProtocolError::Format(err),
            ),
        }
    }

    fn execute_report_quick_choices(
        &self,
        args: ReportQuickChoicesArgs,
    ) -> Result<CallToolResponse, ErrorData> {
        let prompt = match args.into_prompt(self.effective_turn_id(), self.authoritative_role) {
            Ok(p) => p,
            Err(err) => {
                return map_protocol_error(
                    McpToolId::SessionReportQuickChoices,
                    ProtocolError::Format(err),
                );
            }
        };
        self.backend.emit_quick_choices(prompt.clone());
        self.backend
            .emit_crew_turn_event(CrewTurnEvent::QuickChoiceRequested(prompt.clone()));
        let res = ReportQuickChoicesResult {
            delivered: true,
            prompt,
        };
        encode_structured_ok(&res)
    }

    fn execute_session_set_globals(
        &self,
        args: SessionSetGlobalsArgs,
    ) -> Result<CallToolResponse, ErrorData> {
        if let Err(err) = self
            .preview_file_guard()
            .validate_write_path(SESSION_TOML_FILE)
        {
            return map_protocol_error(McpToolId::SessionSetGlobals, err);
        }

        let res = self.backend.apply_preview_mutation(
            self.authoritative_role,
            McpToolId::SessionSetGlobals,
            self.effective_turn_id(),
            |state| {
                let mut next = state.clone();
                let mut changes = Vec::new();
                if let Some(bpm) = args.bpm {
                    next = next.with_bpm(bpm)?;
                    changes.push(format!("bpm={:.1}", next.bpm()));
                }
                if let Some(ts) = args.parsed_time_signature()? {
                    next = next.with_time_signature(ts)?;
                    changes.push(format!("sig={ts}"));
                }
                if args.key_root.is_some() || args.scale_mode.is_some() || args.scale_lock.is_some()
                {
                    let cur = next.scale();
                    let root = args.parsed_key_root()?.unwrap_or(cur.root);
                    let mode = args.scale_mode.unwrap_or(cur.mode);
                    let lock = args.scale_lock.unwrap_or(cur.scale_lock);
                    next = next.with_scale(Scale::new(root, mode, lock));
                    changes.push(format!("key={} {:?} (lock={lock})", root, mode));
                }
                let summary = format!("Updated session globals ({})", changes.join(", "));
                let target = ActionPillTarget::new(None, None, None)?;
                Ok(PreviewMutationPlan {
                    next_state: next,
                    summary,
                    target,
                    staged_rel_path: Some(SESSION_TOML_FILE.to_owned()),
                    output: (),
                })
            },
        );

        match res {
            Ok((mutation, ())) => encode_structured_ok(&mutation),
            Err(err) => map_protocol_error(McpToolId::SessionSetGlobals, err),
        }
    }

    fn execute_section_upsert_map(
        &self,
        args: SectionUpsertMapArgs,
    ) -> Result<CallToolResponse, ErrorData> {
        if let Err(err) = self
            .preview_file_guard()
            .validate_write_path(SESSION_TOML_FILE)
        {
            return map_protocol_error(McpToolId::SectionUpsertMap, err);
        }

        let res = self.backend.apply_preview_mutation(
            self.authoritative_role,
            McpToolId::SectionUpsertMap,
            self.effective_turn_id(),
            |state| {
                let next = state.with_upserted_section_map(&args.sections)?;
                let min_bar = args.sections.iter().map(|s| s.bar_start).min().unwrap_or(1);
                let max_end_u64 = args
                    .sections
                    .iter()
                    .map(isor_protocol::SectionUpsertSpec::end_bar_exclusive)
                    .max()
                    .unwrap_or(u64::from(min_bar).saturating_add(1));
                let max_end = u32::try_from(max_end_u64).unwrap_or(u32::MAX);
                let range = LoopRange::new(min_bar, max_end, false)?;
                let target = ActionPillTarget::new(Some(range), None, None)?;
                let summary = format!(
                    "Upserted {} section(s) across bars {}..{}",
                    args.sections.len(),
                    min_bar,
                    max_end
                );
                Ok(PreviewMutationPlan {
                    next_state: next,
                    summary,
                    target,
                    staged_rel_path: Some(SESSION_TOML_FILE.to_owned()),
                    output: (),
                })
            },
        );

        match res {
            Ok((mutation, ())) => encode_structured_ok(&mutation),
            Err(err) => map_protocol_error(McpToolId::SectionUpsertMap, err),
        }
    }

    fn execute_chord_set_progression(
        &self,
        args: ChordSetProgressionArgs,
    ) -> Result<CallToolResponse, ErrorData> {
        if let Err(err) = self
            .preview_file_guard()
            .validate_write_path(SESSION_TOML_FILE)
        {
            return map_protocol_error(McpToolId::ChordSetProgression, err);
        }

        let res = self.backend.apply_preview_mutation(
            self.authoritative_role,
            McpToolId::ChordSetProgression,
            self.effective_turn_id(),
            |state| {
                let beats_per_bar = state.time_signature().numerator();
                let (end_bar_excl, events) = args.parse_events(beats_per_bar)?;
                let chord_count = events.len();
                let next =
                    state.with_chord_progression_range(args.bar_start, end_bar_excl, events)?;
                let range = LoopRange::new(args.bar_start, end_bar_excl, false)?;
                let target = ActionPillTarget::new(Some(range), None, None)?;
                let summary = format!(
                    "Set {chord_count} chord(s) across bars {}..{end_bar_excl}",
                    args.bar_start
                );
                Ok(PreviewMutationPlan {
                    next_state: next,
                    summary,
                    target,
                    staged_rel_path: Some(SESSION_TOML_FILE.to_owned()),
                    output: (),
                })
            },
        );

        match res {
            Ok((mutation, ())) => encode_structured_ok(&mutation),
            Err(err) => map_protocol_error(McpToolId::ChordSetProgression, err),
        }
    }

    fn execute_track_manage_roster(
        &self,
        args: TrackManageRosterArgs,
    ) -> Result<CallToolResponse, ErrorData> {
        if let Err(err) = self
            .preview_file_guard()
            .validate_write_path(SESSION_TOML_FILE)
        {
            return map_protocol_error(McpToolId::TrackManageRoster, err);
        }

        let res = self.backend.apply_preview_mutation(
            self.authoritative_role,
            McpToolId::TrackManageRoster,
            self.effective_turn_id(),
            |state| {
                let mut next = state.clone();
                let mut focus_track: Option<TrackId> = None;
                for op in &args.ops {
                    match op {
                        TrackRosterOp::CreateTrack {
                            track_id,
                            name,
                            kind,
                            register_hint,
                        } => {
                            next = next.with_added_track(
                                track_id.clone(),
                                name,
                                *kind,
                                register_hint.as_deref(),
                            )?;
                            focus_track = Some(track_id.clone());
                        }
                        TrackRosterOp::RenameTrack { track_id, name } => {
                            next = next.with_renamed_track(track_id, name)?;
                            focus_track = Some(track_id.clone());
                        }
                        TrackRosterOp::ReorderTrack {
                            track_id,
                            target_index,
                        } => {
                            next = next.with_reordered_track(track_id, *target_index)?;
                            focus_track = Some(track_id.clone());
                        }
                        TrackRosterOp::DeleteTrack { track_id } => {
                            next = next.with_removed_track(track_id)?;
                            if focus_track.as_ref() == Some(track_id) {
                                focus_track = None;
                            }
                        }
                        TrackRosterOp::SetRegisterHint {
                            track_id,
                            register_hint,
                        } => {
                            next =
                                next.with_track_register_hint(track_id, register_hint.as_deref())?;
                            focus_track = Some(track_id.clone());
                        }
                    }
                }
                let target = ActionPillTarget::new(None, focus_track, None)?;
                let summary = format!("Applied {} track roster operation(s)", args.ops.len());
                Ok(PreviewMutationPlan {
                    next_state: next,
                    summary,
                    target,
                    staged_rel_path: Some(SESSION_TOML_FILE.to_owned()),
                    output: (),
                })
            },
        );

        match res {
            Ok((mutation, ())) => encode_structured_ok(&mutation),
            Err(err) => map_protocol_error(McpToolId::TrackManageRoster, err),
        }
    }

    fn execute_score_write_clip(
        &self,
        args: ScoreWriteClipArgs,
    ) -> Result<CallToolResponse, ErrorData> {
        let default_rel_path = format!("{SCORES_DIR}/{}.score", args.track_id);
        if let Err(err) = self
            .preview_file_guard()
            .validate_write_path(&default_rel_path)
        {
            return map_protocol_error(McpToolId::ScoreWriteClip, err);
        }

        // Pre-validate & compile outside mutation commit so compile/Scale-Lock failures never mutate state or disk.
        let (snapshot_state, _, _) = self.backend.preview_or_base_state();
        let Some(pre_trk) = snapshot_state.track(&args.track_id) else {
            return map_protocol_error(
                McpToolId::ScoreWriteClip,
                ProtocolError::NotFound {
                    kind: "TrackId",
                    id: args.track_id.to_string(),
                },
            );
        };
        if pre_trk.kind != TrackKind::Midi {
            return map_protocol_error(
                McpToolId::ScoreWriteClip,
                ProtocolError::Format(FormatError::NonMidiTrackClips {
                    track_id: args.track_id.to_string(),
                    kind: pre_trk.kind,
                }),
            );
        }

        let staged_rel = pre_trk
            .score_file
            .as_deref()
            .map(str::to_owned)
            .unwrap_or(default_rel_path);
        if let Err(err) = self.preview_file_guard().validate_write_path(&staged_rel) {
            return map_protocol_error(McpToolId::ScoreWriteClip, err);
        }

        let (normalized_dsl, prefix_lines) = normalize_write_clip_dsl(&args);
        let compile_ctx = ScoreCompileContext {
            bpm: snapshot_state.bpm(),
            time_signature: snapshot_state.time_signature(),
            ppq: snapshot_state.ppq(),
            scale: snapshot_state.scale(),
            chords: snapshot_state.chords(),
            is_percussion: pre_trk.is_percussion(),
        };
        let compile_out = compile_score(&normalized_dsl, &compile_ctx);

        let has_scale_lock_violation = snapshot_state.scale().scale_lock
            && compile_out
                .diagnostics
                .iter()
                .any(|d| d.kind == ScoreDiagnosticKind::ScaleLockOutOfKey);

        if compile_out.has_errors() || has_scale_lock_violation {
            let mapped_diags: Vec<ScoreToolDiagnostic> = compile_out
                .diagnostics
                .iter()
                .map(|d| adjust_score_diagnostic(d, prefix_lines))
                .collect();
            let failure = ScoreCompileFailureDto::new(args.track_id, args.clip_id, mapped_diags)
                .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
            return encode_structured_err(&failure);
        }

        let selected_clip_opt = compile_out
            .clips
            .iter()
            .find(|c| c.id == args.clip_id)
            .cloned()
            .or_else(|| {
                (compile_out.clips.len() == 1)
                    .then(|| compile_out.clips.first().cloned())
                    .flatten()
            });

        let Some(mut compiled_clip) = selected_clip_opt else {
            let diag = ScoreToolDiagnostic::new(
                1,
                1,
                format!(
                    "score document did not produce clip '{}' (produced {} clips)",
                    args.clip_id,
                    compile_out.clips.len()
                ),
                None,
            )
            .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
            let failure = ScoreCompileFailureDto::new(args.track_id, args.clip_id, vec![diag])
                .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
            return encode_structured_err(&failure);
        };

        if compiled_clip.bar_start != args.bar_start
            || compiled_clip.length_bars != args.length_bars
        {
            let diag = ScoreToolDiagnostic::new(
                1,
                1,
                format!(
                    "compiled clip span bars={}..{} does not match requested bar_start={}, length_bars={}",
                    compiled_clip.bar_start,
                    compiled_clip.bar_start.saturating_add(compiled_clip.length_bars),
                    args.bar_start,
                    args.length_bars
                ),
                None,
            )
            .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
            let failure = ScoreCompileFailureDto::new(args.track_id, args.clip_id, vec![diag])
                .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
            return encode_structured_err(&failure);
        }

        if compiled_clip.id != args.clip_id {
            compiled_clip = CompiledMidiClip::new(
                args.clip_id.clone(),
                Arc::from(args.clip_id.as_str()),
                compiled_clip.bar_start,
                compiled_clip.length_bars,
                compiled_clip.loop_bars,
                compiled_clip.mode,
                compiled_clip.grid_resolution,
                compiled_clip.groove,
                compiled_clip.ppq,
                compiled_clip.humanize,
                compiled_clip.notes.to_vec(),
            )
            .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
        }

        let warnings: Vec<ScoreToolDiagnostic> = compile_out
            .diagnostics
            .iter()
            .map(|d| adjust_score_diagnostic(d, prefix_lines))
            .collect();

        let track_id = args.track_id.clone();
        let clip_id = args.clip_id.clone();
        let bar_start = args.bar_start;
        let length_bars = args.length_bars;

        let res = self.backend.apply_preview_mutation(
            self.authoritative_role,
            McpToolId::ScoreWriteClip,
            self.effective_turn_id(),
            |state| {
                let note_count = u32::try_from(compiled_clip.notes.len()).unwrap_or(u32::MAX);
                let next = state.with_upserted_midi_clip(&track_id, compiled_clip)?;
                let end_bar = bar_start.saturating_add(length_bars);
                let range = LoopRange::new(bar_start, end_bar, false)?;
                let target = ActionPillTarget::new(
                    Some(range),
                    Some(track_id.clone()),
                    Some(clip_id.clone()),
                )?;
                let summary = format!(
                    "Wrote clip '{}' on {} (bars {}..{end_bar}, {note_count} notes)",
                    clip_id, track_id, bar_start
                );
                Ok(PreviewMutationPlan {
                    next_state: next,
                    summary,
                    target,
                    staged_rel_path: Some(staged_rel),
                    output: note_count,
                })
            },
        );

        match res {
            Ok((mutation, compiled_note_count)) => {
                let out = ScoreWriteClipResult {
                    mutation,
                    track_id,
                    clip_id,
                    bar_start,
                    length_bars,
                    compiled_note_count,
                    warnings,
                };
                encode_structured_ok(&out)
            }
            Err(err) => map_protocol_error(McpToolId::ScoreWriteClip, err),
        }
    }

    fn execute_score_transform_clip(
        &self,
        args: ScoreTransformClipArgs,
    ) -> Result<CallToolResponse, ErrorData> {
        let default_rel_path = format!("{SCORES_DIR}/{}.score", args.track_id);
        if let Err(err) = self
            .preview_file_guard()
            .validate_write_path(&default_rel_path)
        {
            return map_protocol_error(McpToolId::ScoreTransformClip, err);
        }

        let guard = self.preview_file_guard();
        let res = self.backend.apply_preview_mutation(
            self.authoritative_role,
            McpToolId::ScoreTransformClip,
            self.effective_turn_id(),
            |state| {
                let trk = state
                    .track(&args.track_id)
                    .ok_or_else(|| ProtocolError::NotFound {
                        kind: "TrackId",
                        id: args.track_id.to_string(),
                    })?;
                if trk.kind != TrackKind::Midi {
                    return Err(ProtocolError::Format(FormatError::NonMidiTrackClips {
                        track_id: args.track_id.to_string(),
                        kind: trk.kind,
                    }));
                }
                let staged_rel = trk
                    .score_file
                    .as_deref()
                    .map(str::to_owned)
                    .unwrap_or(default_rel_path);
                guard.validate_write_path(&staged_rel)?;

                let clip = trk
                    .clips
                    .iter()
                    .find(|c| c.id == args.clip_id)
                    .ok_or_else(|| ProtocolError::NotFound {
                        kind: "ClipId",
                        id: args.clip_id.to_string(),
                    })?;

                let bpm = state.bpm();
                let ts = state.time_signature();
                let scale = state.scale();

                let (next_state, summary, target_clip_id, target_bar_start, target_len) =
                    match &args.transform {
                        ScoreClipTransform::Transpose { semitones } => {
                            let mut inputs = Vec::with_capacity(clip.notes.len());
                            for n in clip.notes.iter() {
                                let shifted = n.pitch.transpose(*semitones)?;
                                let resolved = if scale.scale_lock
                                    && !trk.is_percussion()
                                    && clip.mode != ScoreClipMode::Grid
                                {
                                    scale.snap_nearest(shifted)
                                } else {
                                    shifted
                                };
                                inputs.push(AuthoredNoteInput {
                                    id: n.id,
                                    pitch: resolved,
                                    authored_start_tick: n.authored_start_tick,
                                    duration_ticks: n.duration_ticks,
                                    authored_velocity: n.authored_velocity,
                                });
                            }
                            let notes = humanize_authored_notes(
                                inputs,
                                clip.bar_start,
                                clip.length_bars,
                                clip.mode,
                                clip.groove.as_deref(),
                                clip.ppq,
                                clip.humanize,
                                bpm,
                                ts,
                            )?;
                            let updated = CompiledMidiClip::new(
                                clip.id.clone(),
                                Arc::clone(&clip.name),
                                clip.bar_start,
                                clip.length_bars,
                                clip.loop_bars,
                                clip.mode,
                                clip.grid_resolution,
                                clip.groove.clone(),
                                clip.ppq,
                                clip.humanize,
                                notes,
                            )?;
                            let next = state.with_upserted_midi_clip(&args.track_id, updated)?;
                            (
                                next,
                                format!(
                                    "Transposed clip '{}' on {} by {:+} semitones",
                                    args.clip_id, args.track_id, semitones
                                ),
                                clip.id.clone(),
                                clip.bar_start,
                                clip.length_bars,
                            )
                        }
                        ScoreClipTransform::Quantize {
                            resolution,
                            strength,
                        } => {
                            let step = resolution.step_ticks(clip.ppq).max(1);
                            let clip_ticks = clip.clip_duration_ticks(ts).max(1);
                            let mut inputs = Vec::with_capacity(clip.notes.len());
                            for n in clip.notes.iter() {
                                let orig = n.authored_start_tick.as_u64();
                                let mut grid_tick = ((orig.saturating_add(step / 2)) / step) * step;
                                if grid_tick >= clip_ticks {
                                    grid_tick = grid_tick.saturating_sub(step);
                                }
                                let blended = (orig as f64
                                    + (grid_tick as f64 - orig as f64) * f64::from(*strength))
                                .round()
                                .clamp(0.0, (clip_ticks - 1) as f64)
                                    as u64;
                                inputs.push(AuthoredNoteInput {
                                    id: n.id,
                                    pitch: n.pitch,
                                    authored_start_tick: Tick::new(blended),
                                    duration_ticks: n.duration_ticks,
                                    authored_velocity: n.authored_velocity,
                                });
                            }
                            let notes = humanize_authored_notes(
                                inputs,
                                clip.bar_start,
                                clip.length_bars,
                                clip.mode,
                                clip.groove.as_deref(),
                                clip.ppq,
                                clip.humanize,
                                bpm,
                                ts,
                            )?;
                            let updated = CompiledMidiClip::new(
                                clip.id.clone(),
                                Arc::clone(&clip.name),
                                clip.bar_start,
                                clip.length_bars,
                                clip.loop_bars,
                                clip.mode,
                                *resolution,
                                clip.groove.clone(),
                                clip.ppq,
                                clip.humanize,
                                notes,
                            )?;
                            let next = state.with_upserted_midi_clip(&args.track_id, updated)?;
                            (
                                next,
                                format!(
                                    "Quantized clip '{}' on {} to {} ({:.0}%)",
                                    args.clip_id,
                                    args.track_id,
                                    resolution.as_ratio_str(),
                                    strength * 100.0
                                ),
                                clip.id.clone(),
                                clip.bar_start,
                                clip.length_bars,
                            )
                        }
                        ScoreClipTransform::SetGroove { groove, humanize } => {
                            let next = state.with_clip_groove_humanize(
                                &args.track_id,
                                &args.clip_id,
                                groove.as_deref(),
                                *humanize,
                            )?;
                            (
                                next,
                                format!(
                                    "Updated groove/humanize on clip '{}' ({})",
                                    args.clip_id, args.track_id
                                ),
                                clip.id.clone(),
                                clip.bar_start,
                                clip.length_bars,
                            )
                        }
                        ScoreClipTransform::VelocityScale {
                            factor,
                            min_velocity,
                            max_velocity,
                        } => {
                            let lo = i32::from(min_velocity.unwrap_or(MIN_MIDI_VELOCITY));
                            let hi = i32::from(max_velocity.unwrap_or(MAX_MIDI_VELOCITY));
                            let inputs: Vec<AuthoredNoteInput> = clip
                                .notes
                                .iter()
                                .map(|n| {
                                    let scaled = ((f32::from(n.authored_velocity) * *factor).round()
                                        as i32)
                                        .clamp(lo, hi)
                                        as u8;
                                    AuthoredNoteInput {
                                        id: n.id,
                                        pitch: n.pitch,
                                        authored_start_tick: n.authored_start_tick,
                                        duration_ticks: n.duration_ticks,
                                        authored_velocity: scaled,
                                    }
                                })
                                .collect();
                            let notes = humanize_authored_notes(
                                inputs,
                                clip.bar_start,
                                clip.length_bars,
                                clip.mode,
                                clip.groove.as_deref(),
                                clip.ppq,
                                clip.humanize,
                                bpm,
                                ts,
                            )?;
                            let updated = CompiledMidiClip::new(
                                clip.id.clone(),
                                Arc::clone(&clip.name),
                                clip.bar_start,
                                clip.length_bars,
                                clip.loop_bars,
                                clip.mode,
                                clip.grid_resolution,
                                clip.groove.clone(),
                                clip.ppq,
                                clip.humanize,
                                notes,
                            )?;
                            let next = state.with_upserted_midi_clip(&args.track_id, updated)?;
                            (
                                next,
                                format!(
                                    "Scaled velocities on clip '{}' ({}) by {:.2}x",
                                    args.clip_id, args.track_id, factor
                                ),
                                clip.id.clone(),
                                clip.bar_start,
                                clip.length_bars,
                            )
                        }
                        ScoreClipTransform::DuplicateBars {
                            target_bar_start,
                            new_clip_id,
                        } => {
                            let dup_id = match new_clip_id {
                                Some(explicit_id) => {
                                    if trk.clips.iter().any(|c| c.id == *explicit_id) {
                                        return Err(ProtocolError::Format(
                                            FormatError::DuplicateId {
                                                kind: "ClipId",
                                                id: explicit_id.to_string(),
                                            },
                                        ));
                                    }
                                    explicit_id.clone()
                                }
                                None => state.next_unique_clip_id(
                                    Some(&args.track_id),
                                    args.clip_id.as_str(),
                                ),
                            };
                            let inputs: Vec<AuthoredNoteInput> = clip
                                .notes
                                .iter()
                                .map(|n| AuthoredNoteInput {
                                    id: n.id,
                                    pitch: n.pitch,
                                    authored_start_tick: n.authored_start_tick,
                                    duration_ticks: n.duration_ticks,
                                    authored_velocity: n.authored_velocity,
                                })
                                .collect();
                            let notes = humanize_authored_notes(
                                inputs,
                                *target_bar_start,
                                clip.length_bars,
                                clip.mode,
                                clip.groove.as_deref(),
                                clip.ppq,
                                clip.humanize,
                                bpm,
                                ts,
                            )?;
                            let duplicated = CompiledMidiClip::new(
                                dup_id.clone(),
                                Arc::from(dup_id.as_str()),
                                *target_bar_start,
                                clip.length_bars,
                                clip.loop_bars,
                                clip.mode,
                                clip.grid_resolution,
                                clip.groove.clone(),
                                clip.ppq,
                                clip.humanize,
                                notes,
                            )?;
                            let next = state.with_upserted_midi_clip(&args.track_id, duplicated)?;
                            (
                                next,
                                format!(
                                    "Duplicated clip '{}' to '{}' at bar {} on {}",
                                    args.clip_id, dup_id, target_bar_start, args.track_id
                                ),
                                dup_id,
                                *target_bar_start,
                                clip.length_bars,
                            )
                        }
                    };

                let range = LoopRange::new(
                    target_bar_start,
                    target_bar_start.saturating_add(target_len),
                    false,
                )?;
                let target = ActionPillTarget::new(
                    Some(range),
                    Some(args.track_id.clone()),
                    Some(target_clip_id),
                )?;
                Ok(PreviewMutationPlan {
                    next_state,
                    summary,
                    target,
                    staged_rel_path: Some(staged_rel),
                    output: (),
                })
            },
        );

        match res {
            Ok((mutation, ())) => encode_structured_ok(&mutation),
            Err(err) => map_protocol_error(McpToolId::ScoreTransformClip, err),
        }
    }

    fn execute_score_delete_clip(
        &self,
        args: ScoreDeleteClipArgs,
    ) -> Result<CallToolResponse, ErrorData> {
        let default_rel_path = format!("{SCORES_DIR}/{}.score", args.track_id);
        if let Err(err) = self
            .preview_file_guard()
            .validate_write_path(&default_rel_path)
        {
            return map_protocol_error(McpToolId::ScoreDeleteClip, err);
        }

        let guard = self.preview_file_guard();
        let res = self.backend.apply_preview_mutation(
            self.authoritative_role,
            McpToolId::ScoreDeleteClip,
            self.effective_turn_id(),
            |state| {
                let trk = state
                    .track(&args.track_id)
                    .ok_or_else(|| ProtocolError::NotFound {
                        kind: "TrackId",
                        id: args.track_id.to_string(),
                    })?;
                let staged_rel = trk
                    .score_file
                    .as_deref()
                    .map(str::to_owned)
                    .unwrap_or(default_rel_path);
                guard.validate_write_path(&staged_rel)?;

                let deleted_range = trk
                    .clips
                    .iter()
                    .find(|c| c.id == args.clip_id)
                    .and_then(|c| {
                        LoopRange::new(
                            c.bar_start,
                            c.bar_start.saturating_add(c.length_bars),
                            false,
                        )
                        .ok()
                    });

                let next = state.with_removed_midi_clip(&args.track_id, &args.clip_id)?;
                let target =
                    ActionPillTarget::new(deleted_range, Some(args.track_id.clone()), None)?;
                let summary = format!("Deleted clip '{}' from {}", args.clip_id, args.track_id);
                Ok(PreviewMutationPlan {
                    next_state: next,
                    summary,
                    target,
                    staged_rel_path: Some(staged_rel),
                    output: (),
                })
            },
        );

        match res {
            Ok((mutation, ())) => encode_structured_ok(&mutation),
            Err(err) => map_protocol_error(McpToolId::ScoreDeleteClip, err),
        }
    }

    async fn execute_catalog_search_samples(
        &self,
        args: CatalogSearchSamplesArgs,
    ) -> Result<CallToolResponse, ErrorData> {
        let catalog = Arc::clone(&self.catalog);
        let search_res = tokio::task::spawn_blocking(move || catalog.search_samples(&args))
            .await
            .map_err(|join_err| {
                ErrorData::internal_error(
                    format!("catalog search worker task failed: {join_err}"),
                    None,
                )
            })?;
        match search_res {
            Ok(res) => encode_structured_ok(&res),
            Err(err) => {
                map_protocol_error(McpToolId::CatalogSearchSamples, ProtocolError::Format(err))
            }
        }
    }

    fn execute_catalog_search_plugins(
        &self,
        args: CatalogSearchPluginsArgs,
    ) -> Result<CallToolResponse, ErrorData> {
        match self.catalog.search_plugins(&args) {
            Ok(res) => encode_structured_ok(&res),
            Err(err) => {
                map_protocol_error(McpToolId::CatalogSearchPlugins, ProtocolError::Format(err))
            }
        }
    }

    fn execute_rack_configure_chain(
        &self,
        args: RackConfigureChainArgs,
    ) -> Result<CallToolResponse, ErrorData> {
        let default_rel_path = format!("{RACKS_DIR}/{}.rack.toml", args.track_id);
        if let Err(err) = self
            .preview_file_guard()
            .validate_write_path(&default_rel_path)
        {
            return map_protocol_error(McpToolId::RackConfigureChain, err);
        }

        let guard = self.preview_file_guard();
        let res = self.backend.apply_preview_mutation(
            self.authoritative_role,
            McpToolId::RackConfigureChain,
            self.effective_turn_id(),
            |state| {
                let trk = state
                    .track(&args.track_id)
                    .ok_or_else(|| ProtocolError::NotFound {
                        kind: "TrackId",
                        id: args.track_id.to_string(),
                    })?;
                let staged_rel = trk
                    .rack_file
                    .as_deref()
                    .map(str::to_owned)
                    .unwrap_or(default_rel_path);
                guard.validate_write_path(&staged_rel)?;

                let prev_rack = trk.resolved_rack();
                let mut preserved_macros = prev_rack.macros.to_vec();
                for binding in &mut preserved_macros {
                    let kept: Vec<MacroTargetRef> = binding
                        .targets
                        .iter()
                        .filter(|t| match &t.device {
                            MacroTargetDevice::Instrument => match args.instrument_spec.kind {
                                RackInstrumentKind::Core(core_kind) => {
                                    core_kind.param_descriptor(&t.param).is_some()
                                        || args
                                            .instrument_spec
                                            .params
                                            .contains_key(t.param.as_ref())
                                }
                                RackInstrumentKind::ExternalPlugin(_) => !t.param.trim().is_empty(),
                            },
                            MacroTargetDevice::Fx(fx_id) => {
                                args.fx_chain_specs.iter().any(|fx| fx.id == *fx_id)
                            }
                        })
                        .cloned()
                        .collect();
                    binding.targets = Arc::from(kept);
                }

                let inst_wire = args.instrument_spec.kind.wire_id().to_owned();
                let fx_count = args.fx_chain_specs.len();
                let next_rack =
                    CoreRackSpec::new(args.instrument_spec, args.fx_chain_specs, preserved_macros)?;
                let next = state.with_track_rack(&args.track_id, Some(next_rack))?;
                let target = ActionPillTarget::new(None, Some(args.track_id.clone()), None)?;
                let summary = format!(
                    "Configured rack on {} (inst={inst_wire}, {fx_count} FX)",
                    args.track_id
                );
                Ok(PreviewMutationPlan {
                    next_state: next,
                    summary,
                    target,
                    staged_rel_path: Some(staged_rel),
                    output: (),
                })
            },
        );

        match res {
            Ok((mutation, ())) => encode_structured_ok(&mutation),
            Err(err) => map_protocol_error(McpToolId::RackConfigureChain, err),
        }
    }

    fn execute_rack_set_params_and_macros(
        &self,
        args: RackSetParamsAndMacrosArgs,
    ) -> Result<CallToolResponse, ErrorData> {
        let default_rel_path = format!("{RACKS_DIR}/{}.rack.toml", args.track_id);
        if let Err(err) = self
            .preview_file_guard()
            .validate_write_path(&default_rel_path)
        {
            return map_protocol_error(McpToolId::RackSetParamsAndMacros, err);
        }

        let guard = self.preview_file_guard();
        let res = self.backend.apply_preview_mutation(
            self.authoritative_role,
            McpToolId::RackSetParamsAndMacros,
            self.effective_turn_id(),
            |state| {
                let trk = state
                    .track(&args.track_id)
                    .ok_or_else(|| ProtocolError::NotFound {
                        kind: "TrackId",
                        id: args.track_id.to_string(),
                    })?;
                let staged_rel = trk
                    .rack_file
                    .as_deref()
                    .map(str::to_owned)
                    .unwrap_or(default_rel_path);
                guard.validate_write_path(&staged_rel)?;

                let mut next = state.clone();
                for upd in &args.param_updates {
                    match &upd.device {
                        MacroTargetDevice::Instrument => {
                            next = next.with_rack_instrument_param(
                                &args.track_id,
                                &upd.param,
                                upd.value,
                            )?;
                        }
                        MacroTargetDevice::Fx(device_id) => {
                            next = next.with_rack_fx_param(
                                &args.track_id,
                                device_id,
                                &upd.param,
                                upd.value,
                            )?;
                        }
                    }
                }
                for binding in &args.macro_bindings {
                    next = next.with_macro_binding(&args.track_id, binding.clone())?;
                }

                let target = ActionPillTarget::new(None, Some(args.track_id.clone()), None)?;
                let summary = format!(
                    "Updated {} rack param(s) and {} macro(s) on {}",
                    args.param_updates.len(),
                    args.macro_bindings.len(),
                    args.track_id
                );
                Ok(PreviewMutationPlan {
                    next_state: next,
                    summary,
                    target,
                    staged_rel_path: Some(staged_rel),
                    output: (),
                })
            },
        );

        match res {
            Ok((mutation, ())) => encode_structured_ok(&mutation),
            Err(err) => map_protocol_error(McpToolId::RackSetParamsAndMacros, err),
        }
    }

    async fn execute_analysis_bounce_metrics(
        &self,
        args: AnalysisBounceMetricsArgs,
    ) -> Result<CallToolResponse, ErrorData> {
        // Snapshot immutable `SessionState`s synchronously under a single short lock and drop
        // `SessionBackend`'s mutex BEFORE running offline DSP bounce + `isor-analysis` evaluation.
        let (active_state, base_state, revision_id, has_pending_preview) =
            self.backend.preview_and_base_states();
        let args_for_worker = args.clone();

        let bounce_res = tokio::task::spawn_blocking(move || {
            compute_acoustic_comparison_for_states(
                &active_state,
                base_state.as_ref(),
                revision_id,
                has_pending_preview,
                &args_for_worker,
            )
        })
        .await
        .map_err(|join_err| {
            ErrorData::internal_error(
                format!("offline bounce worker task failed: {join_err}"),
                None,
            )
        })?;

        let outcome = match bounce_res {
            Ok(outcome) => outcome,
            Err(err) => return map_harness_error(McpToolId::AnalysisBounceMetrics, err),
        };

        if let Err(err) = self.backend.record_acoustic_analysis_result(
            revision_id,
            has_pending_preview.then_some(outcome.preview_update),
            outcome.sieve_alerts,
        ) {
            return map_protocol_error(McpToolId::AnalysisBounceMetrics, err);
        }

        encode_structured_ok(&outcome.report)
    }

    fn execute_mixer_set_strips(
        &self,
        args: MixerSetStripsArgs,
    ) -> Result<CallToolResponse, ErrorData> {
        if let Err(err) = self
            .preview_file_guard()
            .validate_write_path(MIXER_TOML_FILE)
        {
            return map_protocol_error(McpToolId::MixerSetStrips, err);
        }

        let res = self.backend.apply_preview_mutation(
            self.authoritative_role,
            McpToolId::MixerSetStrips,
            self.effective_turn_id(),
            |state| {
                let mut next = state.clone();
                let mut first_track: Option<TrackId> = None;
                for patch in &args.updates {
                    if first_track.is_none() {
                        first_track = Some(patch.track_id.clone());
                    }
                    if next.track(&patch.track_id).is_none() {
                        return Err(ProtocolError::NotFound {
                            kind: "TrackId",
                            id: patch.track_id.to_string(),
                        });
                    }
                    if let Some(gain) = patch.gain_db {
                        next = next.with_track_gain_db(&patch.track_id, gain)?;
                    }
                    if let Some(pan) = patch.pan {
                        next = next.with_track_pan(&patch.track_id, pan)?;
                    }
                    if let Some(mute) = patch.mute {
                        next = next.with_track_mute(&patch.track_id, mute)?;
                    }
                    if let Some(solo) = patch.solo {
                        next = next.with_track_solo(&patch.track_id, solo)?;
                    }
                    if patch.clear_hpf {
                        next = next.with_track_hpf_hz(&patch.track_id, None)?;
                    } else if let Some(hz) = patch.hpf_hz {
                        next = next.with_track_hpf_hz(&patch.track_id, Some(hz))?;
                    }
                }
                let target = ActionPillTarget::new(None, first_track, None)?;
                let summary = format!("Updated {} mixer strip(s)", args.updates.len());
                Ok(PreviewMutationPlan {
                    next_state: next,
                    summary,
                    target,
                    staged_rel_path: Some(MIXER_TOML_FILE.to_owned()),
                    output: (),
                })
            },
        );

        match res {
            Ok((mutation, ())) => encode_structured_ok(&mutation),
            Err(err) => map_protocol_error(McpToolId::MixerSetStrips, err),
        }
    }

    fn execute_mixer_configure_routing(
        &self,
        args: MixerConfigureRoutingArgs,
    ) -> Result<CallToolResponse, ErrorData> {
        if let Err(err) = self
            .preview_file_guard()
            .validate_write_path(MIXER_TOML_FILE)
        {
            return map_protocol_error(McpToolId::MixerConfigureRouting, err);
        }

        let res = self.backend.apply_preview_mutation(
            self.authoritative_role,
            McpToolId::MixerConfigureRouting,
            self.effective_turn_id(),
            |state| {
                let mut next = state.clone();
                let mut focus_track: Option<TrackId> = None;

                if !args.sends.is_empty() {
                    let mut grouped: BTreeMap<TrackId, Vec<&MixerSendSpec>> = BTreeMap::new();
                    for spec in &args.sends {
                        grouped
                            .entry(spec.source_track.clone())
                            .or_default()
                            .push(spec);
                    }

                    for (source_track, specs) in grouped {
                        let trk =
                            next.track(&source_track)
                                .ok_or_else(|| ProtocolError::NotFound {
                                    kind: "TrackId",
                                    id: source_track.to_string(),
                                })?;
                        let mut merged = trk.sends.to_vec();
                        for spec in specs {
                            let route = spec.to_send_route()?;
                            if let Some(existing) = merged
                                .iter_mut()
                                .find(|s| s.bus_track_id == route.bus_track_id)
                            {
                                *existing = route;
                            } else {
                                merged.push(route);
                            }
                        }
                        next = next.with_track_sends(&source_track, merged)?;
                        if focus_track.is_none() {
                            focus_track = Some(source_track);
                        }
                    }
                }

                for sc in &args.sidechain_links {
                    let route = sc.to_sidechain_route()?;
                    next = next.with_track_sidechain(&sc.target_track, Some(route))?;
                    if focus_track.is_none() {
                        focus_track = Some(sc.target_track.clone());
                    }
                }

                let target = ActionPillTarget::new(None, focus_track, None)?;
                let summary = format!(
                    "Configured {} send(s) and {} sidechain link(s)",
                    args.sends.len(),
                    args.sidechain_links.len()
                );
                Ok(PreviewMutationPlan {
                    next_state: next,
                    summary,
                    target,
                    staged_rel_path: Some(MIXER_TOML_FILE.to_owned()),
                    output: (),
                })
            },
        );

        match res {
            Ok((mutation, ())) => encode_structured_ok(&mutation),
            Err(err) => map_protocol_error(McpToolId::MixerConfigureRouting, err),
        }
    }

    fn execute_mixer_write_automation(
        &self,
        args: MixerWriteAutomationArgs,
    ) -> Result<CallToolResponse, ErrorData> {
        if let Err(err) = self
            .preview_file_guard()
            .validate_write_path(MIXER_TOML_FILE)
        {
            return map_protocol_error(McpToolId::MixerWriteAutomation, err);
        }

        let res = self.backend.apply_preview_mutation(
            self.authoritative_role,
            McpToolId::MixerWriteAutomation,
            self.effective_turn_id(),
            |state| {
                let lane = args.to_lane_snapshot()?;
                let point_count = lane.points.len();
                let min_bar = lane.points.iter().map(|p| p.bar).min().unwrap_or(1);
                let max_bar = lane
                    .points
                    .iter()
                    .map(|p| p.bar)
                    .max()
                    .unwrap_or(min_bar)
                    .saturating_add(1);
                let next = state.with_upserted_track_automation(&args.track_id, lane)?;
                let range = LoopRange::new(min_bar, max_bar, false)?;
                let target = ActionPillTarget::new(Some(range), Some(args.track_id.clone()), None)?;
                let summary = format!(
                    "Wrote {point_count} automation point(s) for '{}' on {}",
                    args.target_param, args.track_id
                );
                Ok(PreviewMutationPlan {
                    next_state: next,
                    summary,
                    target,
                    staged_rel_path: Some(MIXER_TOML_FILE.to_owned()),
                    output: (),
                })
            },
        );

        match res {
            Ok((mutation, ())) => encode_structured_ok(&mutation),
            Err(err) => map_protocol_error(McpToolId::MixerWriteAutomation, err),
        }
    }
}

impl ServerHandler for RoleScopedMcpServer {
    fn get_info(&self) -> ServerConfig {
        let server_name = format!("isor-mcp-{}", self.authoritative_role.as_str());
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(server_name, env!("CARGO_PKG_VERSION")))
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let tools = self
            .build_rmcp_tools()
            .map_err(|err| ErrorData::internal_error(err.to_string(), None))?;
        Ok(ListToolsResult::with_all_items(tools))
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

        // Dual role gate: reject cross-role tool invocations immediately before argument parsing or state access.
        if !tool_id.is_allowed_for(self.authoritative_role) {
            return Err(ErrorData::new(
                ErrorCode::INVALID_REQUEST,
                format!(
                    "permission denied: role {} is not permitted to invoke '{}'",
                    self.authoritative_role.mention_tag(),
                    tool_id.as_str()
                ),
                Some(json!({
                    "code": "PERMISSION_DENIED",
                    "role": self.authoritative_role.as_str(),
                    "tool": tool_id.as_str(),
                })),
            ));
        }

        match tool_id {
            McpToolId::SessionInspectRange => {
                let args: InspectRangeArgs = decode_tool_args(&request)?;
                self.execute_inspect_range(args)
            }
            McpToolId::CatalogListStarterPresets => {
                let args: ListStarterPresetsArgs = decode_tool_args(&request)?;
                self.execute_list_starter_presets(args)
            }
            McpToolId::SessionReportQuickChoices => {
                let args: ReportQuickChoicesArgs = decode_tool_args(&request)?;
                self.execute_report_quick_choices(args)
            }
            McpToolId::SessionSetGlobals => {
                let args: SessionSetGlobalsArgs = decode_tool_args(&request)?;
                self.execute_session_set_globals(args)
            }
            McpToolId::SectionUpsertMap => {
                let args: SectionUpsertMapArgs = decode_tool_args(&request)?;
                self.execute_section_upsert_map(args)
            }
            McpToolId::ChordSetProgression => {
                let args: ChordSetProgressionArgs = decode_tool_args(&request)?;
                self.execute_chord_set_progression(args)
            }
            McpToolId::TrackManageRoster => {
                let args: TrackManageRosterArgs = decode_tool_args(&request)?;
                self.execute_track_manage_roster(args)
            }
            McpToolId::ScoreWriteClip => {
                let args: ScoreWriteClipArgs = decode_tool_args(&request)?;
                self.execute_score_write_clip(args)
            }
            McpToolId::ScoreTransformClip => {
                let args: ScoreTransformClipArgs = decode_tool_args(&request)?;
                self.execute_score_transform_clip(args)
            }
            McpToolId::ScoreDeleteClip => {
                let args: ScoreDeleteClipArgs = decode_tool_args(&request)?;
                self.execute_score_delete_clip(args)
            }
            McpToolId::CatalogSearchSamples => {
                let args: CatalogSearchSamplesArgs = decode_tool_args(&request)?;
                self.execute_catalog_search_samples(args).await
            }
            McpToolId::CatalogSearchPlugins => {
                let args: CatalogSearchPluginsArgs = decode_tool_args(&request)?;
                self.execute_catalog_search_plugins(args)
            }
            McpToolId::RackConfigureChain => {
                let args: RackConfigureChainArgs = decode_tool_args(&request)?;
                self.execute_rack_configure_chain(args)
            }
            McpToolId::RackSetParamsAndMacros => {
                let args: RackSetParamsAndMacrosArgs = decode_tool_args(&request)?;
                self.execute_rack_set_params_and_macros(args)
            }
            McpToolId::AnalysisBounceMetrics => {
                let args: AnalysisBounceMetricsArgs = decode_tool_args(&request)?;
                self.execute_analysis_bounce_metrics(args).await
            }
            McpToolId::MixerSetStrips => {
                let args: MixerSetStripsArgs = decode_tool_args(&request)?;
                self.execute_mixer_set_strips(args)
            }
            McpToolId::MixerConfigureRouting => {
                let args: MixerConfigureRoutingArgs = decode_tool_args(&request)?;
                self.execute_mixer_configure_routing(args)
            }
            McpToolId::MixerWriteAutomation => {
                let args: MixerWriteAutomationArgs = decode_tool_args(&request)?;
                self.execute_mixer_write_automation(args)
            }
        }
    }
}

async fn run_role_connection(
    server: RoleScopedMcpServer,
    stream: UnixStream,
    conn_id: u64,
    active_tokens: Arc<Mutex<BTreeMap<u64, RunningServiceCancellationToken>>>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    if *shutdown_rx.borrow() {
        return;
    }

    let serve_res = tokio::select! {
        res = server.serve(stream) => Some(res),
        changed = shutdown_rx.changed() => {
            let _ = changed;
            None
        }
    };

    let Some(Ok(running)) = serve_res else {
        return;
    };

    let token = running.cancellation_token();
    if *shutdown_rx.borrow() {
        token.cancel();
        let _ = running.waiting().await;
        return;
    }
    {
        let mut guard = lock_tokens(&active_tokens);
        guard.insert(conn_id, token);
    }
    let _guard = ActiveConnectionGuard {
        conn_id,
        active_tokens: Arc::clone(&active_tokens),
    };

    if *shutdown_rx.borrow() {
        let maybe_tok = {
            let mut guard = lock_tokens(&active_tokens);
            guard.remove(&conn_id)
        };
        if let Some(tok) = maybe_tok {
            tok.cancel();
        }
    }

    let _ = running.waiting().await;
}

async fn run_role_accept_loop(
    listener: UnixListener,
    server: RoleScopedMcpServer,
    active_tokens: Arc<Mutex<BTreeMap<u64, RunningServiceCancellationToken>>>,
    next_conn_id: Arc<AtomicU64>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut connections: JoinSet<()> = JoinSet::new();

    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        tokio::select! {
            accept_res = listener.accept() => {
                match accept_res {
                    Ok((stream, _addr)) => {
                        let conn_id = next_conn_id.fetch_add(1, Ordering::Relaxed);
                        let srv = server.clone();
                        let tokens = Arc::clone(&active_tokens);
                        let rx = shutdown_rx.clone();
                        connections.spawn(async move {
                            run_role_connection(srv, stream, conn_id, tokens, rx).await;
                        });
                    }
                    Err(_) => break,
                }
            }
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }

    // Drain active connection tasks spawned under this listener.
    let drain = async { while connections.join_next().await.is_some() {} };
    if tokio::time::timeout(SHUTDOWN_DRAIN_TIMEOUT, drain)
        .await
        .is_err()
    {
        connections.abort_all();
    }
}

/// Multi-socket MCP server cluster binding 4 distinct role-locked Unix domain sockets
/// (`producer.sock`, `composer.sock`, `sound.sock`, `mixer.sock`) under `<runtime_dir>`.
pub struct McpSocketCluster {
    runtime_dir: PathBuf,
    owns_runtime_dir: bool,
    backend: Arc<SessionBackend>,
    catalog: Arc<McpCatalogStore>,
    sockets: [(CrewRole, PathBuf); 4],
    active_turn_id: Arc<AtomicU64>,
    shutdown_tx: watch::Sender<bool>,
    active_tokens: Arc<Mutex<BTreeMap<u64, RunningServiceCancellationToken>>>,
    accept_handles: Vec<JoinHandle<()>>,
    is_shut_down: bool,
}

impl McpSocketCluster {
    /// Binds all 4 role-locked sockets inside a fresh short `/tmp/isor-mcp-<pid>-<seq>/` runtime directory.
    pub async fn bind_temp(backend: Arc<SessionBackend>) -> Result<Self, HarnessError> {
        let catalog = Arc::new(McpCatalogStore::with_builtin_defaults());
        Self::bind_temp_with_catalog(backend, catalog).await
    }

    /// Binds all 4 role-locked sockets inside a fresh short `/tmp/isor-mcp-<pid>-<seq>/` runtime
    /// directory with an explicit shared [`McpCatalogStore`].
    pub async fn bind_temp_with_catalog(
        backend: Arc<SessionBackend>,
        catalog: Arc<McpCatalogStore>,
    ) -> Result<Self, HarnessError> {
        let dir = default_mcp_runtime_dir();
        Self::bind_internal(dir, true, backend, catalog).await
    }

    /// Binds all 4 role-locked sockets inside `runtime_dir` (enforcing `<= 80`-byte socket paths).
    pub async fn bind_in_dir(
        runtime_dir: impl Into<PathBuf>,
        backend: Arc<SessionBackend>,
    ) -> Result<Self, HarnessError> {
        let catalog = Arc::new(McpCatalogStore::with_builtin_defaults());
        Self::bind_with_catalog(runtime_dir, backend, catalog).await
    }

    /// Binds all 4 role-locked sockets inside `runtime_dir` with an explicit [`McpCatalogStore`].
    pub async fn bind_with_catalog(
        runtime_dir: impl Into<PathBuf>,
        backend: Arc<SessionBackend>,
        catalog: Arc<McpCatalogStore>,
    ) -> Result<Self, HarnessError> {
        let dir = runtime_dir.into();
        let created_dir = !dir.exists();
        Self::bind_internal(dir, created_dir, backend, catalog).await
    }

    async fn bind_internal(
        runtime_dir: PathBuf,
        owns_runtime_dir: bool,
        backend: Arc<SessionBackend>,
        catalog: Arc<McpCatalogStore>,
    ) -> Result<Self, HarnessError> {
        let sockets = ALL_CREW_ROLES.map(|role| {
            let sock_path = runtime_dir.join(format!("{}.sock", role.as_str()));
            (role, sock_path)
        });
        for (_, sock_path) in &sockets {
            validate_socket_path_len(sock_path)?;
        }

        std::fs::create_dir_all(&runtime_dir).map_err(|source| HarnessError::Io {
            path: runtime_dir.clone(),
            source,
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&runtime_dir, std::fs::Permissions::from_mode(0o700));
        }

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let active_tokens: Arc<Mutex<BTreeMap<u64, RunningServiceCancellationToken>>> =
            Arc::new(Mutex::new(BTreeMap::new()));
        let next_conn_id = Arc::new(AtomicU64::new(1));
        let active_turn_id = Arc::new(AtomicU64::new(0));

        let mut rollback = PartialClusterBindGuard {
            armed: true,
            owns_runtime_dir,
            runtime_dir: runtime_dir.clone(),
            bound_sockets: Vec::with_capacity(4),
            shutdown_tx: shutdown_tx.clone(),
            accept_handles: Vec::with_capacity(4),
        };

        for (role, sock_path) in &sockets {
            if sock_path.exists() {
                std::fs::remove_file(sock_path).map_err(|source| HarnessError::Io {
                    path: sock_path.clone(),
                    source,
                })?;
            }
            let listener = UnixListener::bind(sock_path).map_err(|source| HarnessError::Io {
                path: sock_path.clone(),
                source,
            })?;
            rollback.bound_sockets.push(sock_path.clone());

            let server = RoleScopedMcpServer::with_catalog(
                *role,
                Arc::clone(&backend),
                Arc::clone(&catalog),
            )
            .with_shared_turn_id(Arc::clone(&active_turn_id));
            let tokens = Arc::clone(&active_tokens);
            let conn_seq = Arc::clone(&next_conn_id);
            let rx = shutdown_rx.clone();
            let handle = tokio::spawn(async move {
                run_role_accept_loop(listener, server, tokens, conn_seq, rx).await;
            });
            rollback.accept_handles.push(handle);
        }

        let accept_handles = std::mem::take(&mut rollback.accept_handles);
        rollback.disarm();

        Ok(Self {
            runtime_dir,
            owns_runtime_dir,
            backend,
            catalog,
            sockets,
            active_turn_id,
            shutdown_tx,
            active_tokens,
            accept_handles,
            is_shut_down: false,
        })
    }

    #[must_use]
    pub fn runtime_dir(&self) -> &Path {
        &self.runtime_dir
    }

    /// Returns the shared [`McpCatalogStore`] bound to all 4 role sockets in this cluster.
    #[must_use]
    pub const fn catalog(&self) -> &Arc<McpCatalogStore> {
        &self.catalog
    }

    /// Returns the Unix domain socket path bound exclusively to `role`.
    #[must_use]
    pub fn socket_path(&self, role: CrewRole) -> &Path {
        for (r, p) in &self.sockets {
            if *r == role {
                return p.as_path();
            }
        }
        self.sockets[0].1.as_path()
    }

    /// Returns all 4 `(CrewRole, PathBuf)` socket bindings in canonical role order.
    #[must_use]
    pub fn socket_paths(&self) -> &[(CrewRole, PathBuf); 4] {
        &self.sockets
    }

    /// Builds `ISOR_SESSION_SOCKET` and `ISOR_CREW_ROLE` environment pairs for an ACP/CLI child process.
    #[must_use]
    pub fn env_pairs_for_role(&self, role: CrewRole) -> [(String, String); 2] {
        [
            (
                "ISOR_SESSION_SOCKET".to_owned(),
                self.socket_path(role).to_string_lossy().into_owned(),
            ),
            ("ISOR_CREW_ROLE".to_owned(), role.as_str().to_owned()),
        ]
    }

    /// Constructs a [`RoleScopedMcpServer`] handle sharing this cluster's backend and catalog.
    #[must_use]
    pub fn server_for_role(&self, role: CrewRole) -> RoleScopedMcpServer {
        RoleScopedMcpServer::with_catalog(
            role,
            Arc::clone(&self.backend),
            Arc::clone(&self.catalog),
        )
        .with_shared_turn_id(Arc::clone(&self.active_turn_id))
    }

    /// Sets or clears the active Studio Crew [`TurnId`] stamped onto emitted [`isor_protocol::ActionPill`]s
    /// and [`isor_protocol::QuickChoicePrompt`]s across all 4 role sockets.
    pub fn set_active_turn_id(&self, turn_id: Option<TurnId>) {
        let raw = turn_id.map_or(0, TurnId::as_u64);
        self.active_turn_id.store(raw, Ordering::Release);
    }

    /// Reads the currently active Studio Crew [`TurnId`] attached to this cluster.
    #[must_use]
    pub fn active_turn_id(&self) -> Option<TurnId> {
        let raw = self.active_turn_id.load(Ordering::Acquire);
        (raw != 0).then(|| TurnId::new(raw))
    }

    /// Returns a shared atomic handle to this cluster's active [`TurnId`] cell (`0` when idle)
    /// so [`crate::CrewOrchestrator`] RAII turn guards can update and clear it lock-free.
    #[must_use]
    pub fn active_turn_id_handle(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.active_turn_id)
    }

    /// Signals shutdown, cancels all live `rmcp` sessions, awaits task exit within a bounded
    /// timeout, and unlinks all 4 `.sock` files.
    pub async fn shutdown_in_place(&mut self) -> Result<(), HarnessError> {
        if self.is_shut_down {
            return Ok(());
        }
        self.is_shut_down = true;
        let _ = self.shutdown_tx.send(true);

        let live_tokens: Vec<RunningServiceCancellationToken> = {
            let mut guard = lock_tokens(&self.active_tokens);
            std::mem::take(&mut *guard).into_values().collect()
        };
        for token in live_tokens {
            token.cancel();
        }

        let mut handles = std::mem::take(&mut self.accept_handles);
        let join_all = async {
            for handle in &mut handles {
                let _ = handle.await;
            }
        };
        if tokio::time::timeout(SHUTDOWN_DRAIN_TIMEOUT, join_all)
            .await
            .is_err()
        {
            for handle in handles {
                handle.abort();
            }
        }

        for (_, sock_path) in &self.sockets {
            match tokio::fs::remove_file(sock_path).await {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(source) => {
                    return Err(HarnessError::Io {
                        path: sock_path.clone(),
                        source,
                    });
                }
            }
        }

        if self.owns_runtime_dir {
            let _ = tokio::fs::remove_dir(&self.runtime_dir).await;
        }
        Ok(())
    }

    /// Consuming graceful teardown cancelling all connection tasks and unlinking `.sock` files.
    pub async fn shutdown(mut self) -> Result<(), HarnessError> {
        self.shutdown_in_place().await
    }
}

impl Drop for McpSocketCluster {
    fn drop(&mut self) {
        if self.is_shut_down {
            return;
        }
        let _ = self.shutdown_tx.send(true);
        let live_tokens: Vec<RunningServiceCancellationToken> = {
            let mut guard = lock_tokens(&self.active_tokens);
            std::mem::take(&mut *guard).into_values().collect()
        };
        for token in live_tokens {
            token.cancel();
        }
        for handle in self.accept_handles.drain(..) {
            handle.abort();
        }
        for (_, sock_path) in &self.sockets {
            let _ = std::fs::remove_file(sock_path);
        }
        if self.owns_runtime_dir {
            let _ = std::fs::remove_dir(&self.runtime_dir);
        }
    }
}
