//! Integration, security, and performance tests for `isor-harness`:
//! - `MusicalContextSieve` (`< 5ms` on 32 tracks, `<= 400` tokens, `SIEVE_HEADER_V1`)
//! - Role-scoped security enforcement (`@composer` denied on `@sound` tools & `mixer.toml` writes)
//! - Full 18-tool Unix domain socket round-trips via `rmcp` client
//! - `score.write_clip` syntax + Scale-Lock `ScoreCompileFailureDto` with zero state/disk mutation
//! - `analysis.bounce_metrics` offline bounce & preview acoustic metrics update
//! - Clean `McpSocketCluster::shutdown().await` unlinking all `.sock` files

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use isor_catalog::{SampleCatalogDb, SampleIndexer};
use isor_core::{
    BarBeat, ClipId, DEFAULT_PPQ, DEFAULT_SAMPLE_RATE, DeviceId, PitchClass, Scale, ScaleMode,
    SectionId, TimeSignature, TrackId,
};
use isor_harness::{
    ALL_CREW_ROLES, MAX_MCP_SOCKET_PATH_BYTES, McpCatalogStore, McpSocketCluster, PreviewFileGuard,
    build_musical_context_sieve, build_musical_context_sieve_from_backend,
};
use isor_protocol::{
    AbSlot, AcousticMetricsReport, AnalysisBounceMetricsArgs, AutomationCurveShape,
    AutomationPointSpec, BackendEvent, CatalogSearchPluginsArgs, CatalogSearchPluginsResult,
    CatalogSearchSamplesArgs, CatalogSearchSamplesResult, ChordEvent, ChordSetProgressionArgs,
    CoreFxKind, CoreInstrumentKind, CrewRole, GridResolution, HumanizeSpec, InspectRangeArgs,
    InspectRangeResult, ListStarterPresetsArgs, ListStarterPresetsResult, LoopRange, MacroBinding,
    MacroTargetDevice, MacroTargetRef, MasterBusSnapshot, McpMutationResult, McpToolId,
    MixerConfigureRoutingArgs, MixerSendSpec, MixerSetStripsArgs, MixerStripPatch,
    MixerWriteAutomationArgs, MusicalSieveQuery, PluginFormatFilter, PluginSearchKind,
    ProjectCommand, ProtocolError, QuickChoiceOption, RackConfigureChainArgs, RackFxKind,
    RackFxSpec, RackInstrumentKind, RackInstrumentSpec, RackParamUpdate,
    RackSetParamsAndMacrosArgs, ReportQuickChoicesArgs, ReportQuickChoicesResult, SIEVE_HEADER_V1,
    SIEVE_MAX_TOKENS_CAP, ScoreClipTransform, ScoreCompileFailureDto, ScoreDeleteClipArgs,
    ScoreTransformClipArgs, ScoreWriteClipArgs, ScoreWriteClipResult, SectionUpsertMapArgs,
    SectionUpsertSpec, SessionSetGlobalsArgs, SidechainLinkSpec, SieveAcousticAlert, SongSection,
    StarterPresetCategory, StudioBackendHandle, TrackKind, TrackManageRosterArgs, TrackRosterOp,
    TrackSnapshot, estimate_sieve_tokens,
};
use isor_session::{SessionBackend, SessionState, SessionStore, save_isor_folder};
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ClientCapabilities, ClientConfig, ErrorCode,
    Implementation,
};
use rmcp::service::{RoleClient, RunningService, ServiceError, ServiceExt};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use tokio::net::UnixStream;

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_project_dir(tag: &str) -> PathBuf {
    let pid = std::process::id();
    let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("isor-harness-{tag}-{pid}-{seq}.isor"));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

async fn connect_role_client(
    cluster: &McpSocketCluster,
    role: CrewRole,
) -> RunningService<RoleClient, ClientConfig> {
    let sock = cluster.socket_path(role);
    let stream = UnixStream::connect(sock)
        .await
        .expect("connect to role unix socket");
    let cfg = ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new(format!("test-client-{}", role.as_str()), "0.1.0"),
    );
    cfg.serve(stream)
        .await
        .expect("MCP client handshake over UnixStream")
}

fn to_args_map<T: Serialize>(args: &T) -> Map<String, Value> {
    match serde_json::to_value(args).expect("serialize tool args") {
        Value::Object(map) => map,
        other => panic!("expected JSON object args, got {other:?}"),
    }
}

async fn call_tool_raw<T: Serialize>(
    client: &RunningService<RoleClient, ClientConfig>,
    tool: McpToolId,
    args: &T,
) -> Result<CallToolResult, ServiceError> {
    let params = CallToolRequestParams::new(tool.as_str()).with_arguments(to_args_map(args));
    client.call_tool(params).await
}

fn parse_structured_ok<R: DeserializeOwned>(res: &CallToolResult) -> R {
    assert_ne!(
        res.is_error,
        Some(true),
        "expected tool success, got error result: {res:?}"
    );
    let val = res
        .structured_content
        .clone()
        .expect("structured_content present on tool result");
    serde_json::from_value(val).expect("deserialize structured tool result")
}

fn parse_structured_err<R: DeserializeOwned>(res: &CallToolResult) -> R {
    assert_eq!(
        res.is_error,
        Some(true),
        "expected structured tool error (is_error=true), got: {res:?}"
    );
    let val = res
        .structured_content
        .clone()
        .expect("structured_content present on structured error");
    serde_json::from_value(val).expect("deserialize structured error payload")
}

fn build_populated_32_track_state() -> SessionState {
    let sections = vec![
        SongSection::new(
            SectionId::new("sec_intro").unwrap(),
            "Intro",
            1,
            4,
            "#4F6D7A",
        )
        .unwrap(),
        SongSection::new(
            SectionId::new("sec_verse").unwrap(),
            "Verse 1",
            5,
            8,
            "#56A3A6",
        )
        .unwrap(),
        SongSection::new(
            SectionId::new("sec_chorus").unwrap(),
            "Chorus 1",
            13,
            8,
            "#DB504A",
        )
        .unwrap(),
        SongSection::new(
            SectionId::new("sec_outro").unwrap(),
            "Outro",
            21,
            4,
            "#E3B505",
        )
        .unwrap(),
    ];

    let chords = vec![
        ChordEvent::new(BarBeat::new(1, 1, 0), "Fm9").unwrap(),
        ChordEvent::new(BarBeat::new(5, 1, 0), "Fm9").unwrap(),
        ChordEvent::new(BarBeat::new(7, 1, 0), "Cm7").unwrap(),
        ChordEvent::new(BarBeat::new(9, 1, 0), "DbMaj7").unwrap(),
        ChordEvent::new(BarBeat::new(11, 1, 0), "C7alt").unwrap(),
        ChordEvent::new(BarBeat::new(13, 1, 0), "Fm9").unwrap(),
        ChordEvent::new(BarBeat::new(15, 1, 0), "DbMaj7").unwrap(),
    ];

    let mut tracks = Vec::with_capacity(32);
    for idx in 1..=32_u32 {
        let tid = TrackId::new(format!("trk_{idx:02}")).unwrap();
        let kind = if idx == 32 {
            TrackKind::Bus
        } else if idx % 5 == 0 {
            TrackKind::Audio
        } else {
            TrackKind::Midi
        };
        let mut trk = TrackSnapshot::new(tid, format!("Studio Track {idx:02}"), kind).unwrap();
        trk.gain_db = -3.0;
        trk.pan = if idx % 2 == 0 { 0.15 } else { -0.15 };
        tracks.push(Arc::new(trk));
    }

    SessionState::build_validated(
        "Midnight 32-Track Stress",
        88.0,
        TimeSignature::default(),
        DEFAULT_PPQ,
        DEFAULT_SAMPLE_RATE,
        Scale::new(PitchClass::F, ScaleMode::Aeolian, true),
        MasterBusSnapshot::default(),
        sections,
        chords,
        tracks,
    )
    .expect("build 32-track session")
}

#[test]
fn musical_sieve_32_tracks_under_5ms_and_400_tokens() {
    let state = build_populated_32_track_state();
    let backend = SessionBackend::from_store(SessionStore::new(state));
    let snapshot = backend.snapshot();

    let focus = LoopRange::new(5, 13, true).unwrap();
    let alert = SieveAcousticAlert::new(
        "low_end_masking",
        Some((45, 140)),
        vec![
            TrackId::new("trk_01").unwrap(),
            TrackId::new("trk_02").unwrap(),
        ],
        Some((5, 9)),
        "suggest HPF @ 130Hz on trk_02",
    )
    .unwrap();
    let query = MusicalSieveQuery::new(
        Some(focus),
        vec![TrackId::new("trk_03").unwrap()],
        vec![alert],
        SIEVE_MAX_TOKENS_CAP,
    )
    .unwrap();

    // Warm-up run + deterministic correctness checks.
    let sieve = build_musical_context_sieve(&snapshot, &query).expect("build sieve");
    assert!(sieve.markdown.starts_with(SIEVE_HEADER_V1));
    assert!(
        sieve.estimated_tokens <= SIEVE_MAX_TOKENS_CAP,
        "estimated_tokens={} exceeded cap {}",
        sieve.estimated_tokens,
        SIEVE_MAX_TOKENS_CAP
    );
    assert_eq!(
        sieve.estimated_tokens,
        estimate_sieve_tokens(&sieve.markdown)
    );
    assert_eq!(sieve.included_track_count + sieve.truncated_track_count, 32);
    assert!(sieve.truncated_track_count > 0);
    assert!(sieve.markdown.contains("trk_03"));
    assert!(sieve.markdown.contains("[ACOUSTIC_ALERTS]"));

    // Determinism & backend helper parity.
    let sieve_from_backend =
        build_musical_context_sieve_from_backend(&backend, &query).expect("backend sieve");
    assert_eq!(sieve, sieve_from_backend);

    // Performance gate: median across 25 warm iterations MUST be strictly `< 5ms`.
    let mut durations_us = Vec::with_capacity(25);
    for _ in 0..25 {
        let t0 = Instant::now();
        let out = build_musical_context_sieve(&snapshot, &query).expect("sieve iter");
        let elapsed_us = t0.elapsed().as_micros();
        assert!(out.estimated_tokens <= SIEVE_MAX_TOKENS_CAP);
        durations_us.push(elapsed_us);
    }
    durations_us.sort_unstable();
    let median_us = durations_us[durations_us.len() / 2];
    assert!(
        median_us < 5_000,
        "32-track MusicalContextSieve median latency {median_us}us exceeded 5000us budget"
    );
}

#[tokio::test]
async fn composer_is_rejected_on_sound_tools_and_mixer_toml_with_zero_mutation() {
    let proj_dir = temp_project_dir("security");
    let mut init_state = SessionState::default();
    init_state = init_state
        .with_added_track(
            TrackId::new("trk_rhodes").unwrap(),
            "Warm Rhodes",
            TrackKind::Midi,
            Some("C3..C5"),
        )
        .unwrap();
    save_isor_folder(&proj_dir, &init_state).expect("save initial .isor project");
    let mixer_toml_before = std::fs::read(proj_dir.join("mixer.toml")).expect("read mixer.toml");
    let session_toml_before =
        std::fs::read(proj_dir.join("session.toml")).expect("read session.toml");

    let mut store = SessionStore::new(init_state);
    let _ = store.mark_project_saved(proj_dir.clone());
    let backend = Arc::new(SessionBackend::from_store(store));
    let rev_before = backend.snapshot().revision_id;

    let cluster = McpSocketCluster::bind_temp(Arc::clone(&backend))
        .await
        .expect("bind MCP socket cluster");

    // Verify all 4 socket paths fit within 80-byte macOS SUN_LEN headroom.
    for role in ALL_CREW_ROLES {
        let p = cluster.socket_path(role);
        assert!(
            p.as_os_str().as_encoded_bytes().len() <= MAX_MCP_SOCKET_PATH_BYTES,
            "socket path '{}' exceeded {} bytes",
            p.display(),
            MAX_MCP_SOCKET_PATH_BYTES
        );
    }

    // 1. Verify tools/list counts match exact 7 / 6 / 7 / 7 role matrix.
    let expected_counts = [
        (CrewRole::Producer, 7_usize),
        (CrewRole::Composer, 6_usize),
        (CrewRole::Sound, 7_usize),
        (CrewRole::Mixer, 7_usize),
    ];
    for (role, expected_len) in expected_counts {
        let client = connect_role_client(&cluster, role).await;
        let tools = client
            .peer()
            .list_all_tools()
            .await
            .expect("list_all_tools");
        assert_eq!(
            tools.len(),
            expected_len,
            "role {role} expected {expected_len} tools, got {}",
            tools.len()
        );
        for tool in &tools {
            let id = McpToolId::from_wire_name(tool.name.as_ref()).expect("known tool wire name");
            assert!(
                id.is_allowed_for(role),
                "tool '{}' should not be listed for {role}",
                tool.name
            );
        }
        let _ = client.cancel().await;
    }

    // 2. Connect on @composer socket and attempt to call @sound's `rack.configure_chain` AND @mixer's `mixer.set_strips`.
    let composer = connect_role_client(&cluster, CrewRole::Composer).await;

    let rack_args = RackConfigureChainArgs::new(
        TrackId::new("trk_rhodes").unwrap(),
        RackInstrumentSpec::core(CoreInstrumentKind::Poly),
        Vec::new(),
    )
    .unwrap();
    let rack_err = call_tool_raw(&composer, McpToolId::RackConfigureChain, &rack_args)
        .await
        .expect_err("@composer must be rejected on rack.configure_chain");
    match rack_err {
        ServiceError::McpError(err_data) => {
            assert_eq!(err_data.code, ErrorCode::INVALID_REQUEST);
            assert!(err_data.message.contains("permission denied"));
        }
        other => panic!("expected McpError(INVALID_REQUEST), got {other:?}"),
    }

    let mixer_args = MixerSetStripsArgs::new(vec![
        MixerStripPatch::new(
            TrackId::new("trk_rhodes").unwrap(),
            Some(-6.0),
            None,
            None,
            None,
            None,
            false,
        )
        .unwrap(),
    ])
    .unwrap();
    let mixer_err = call_tool_raw(&composer, McpToolId::MixerSetStrips, &mixer_args)
        .await
        .expect_err("@composer must be rejected on mixer.set_strips");
    assert!(matches!(
        mixer_err,
        ServiceError::McpError(ref e) if e.code == ErrorCode::INVALID_REQUEST
    ));

    // 3. Verify PreviewFileGuard rejects @composer staging `mixer.toml` or `session.toml` or traversal paths.
    let guard = PreviewFileGuard::for_project(CrewRole::Composer, &proj_dir);
    assert!(matches!(
        guard.stage_bytes("mixer.toml", b"rogue"),
        Err(isor_harness::HarnessError::Protocol(
            ProtocolError::PermissionDenied {
                role: CrewRole::Composer,
                ..
            }
        ))
    ));
    assert!(matches!(
        guard.stage_bytes("../mixer.toml", b"rogue"),
        Err(isor_harness::HarnessError::Protocol(ProtocolError::Format(
            _
        )))
    ));

    // 4. Confirm zero state mutation, zero preview branch, zero action pills, and zero disk mutation.
    let snap_after = backend.snapshot();
    assert_eq!(snap_after.revision_id, rev_before);
    assert!(!snap_after.has_pending_preview);
    assert!(backend.recorded_action_pills().is_empty());
    assert_eq!(
        std::fs::read(proj_dir.join("mixer.toml")).expect("read mixer.toml after"),
        mixer_toml_before
    );
    assert_eq!(
        std::fs::read(proj_dir.join("session.toml")).expect("read session.toml after"),
        session_toml_before
    );
    assert!(!proj_dir.join(".isor-cache/preview/mixer.toml").exists());

    let _ = composer.cancel().await;
    let sock_paths: Vec<PathBuf> = cluster
        .socket_paths()
        .iter()
        .map(|(_, p)| p.clone())
        .collect();
    cluster.shutdown().await.expect("clean shutdown");
    for p in &sock_paths {
        assert!(
            !p.exists(),
            "socket file '{}' was not unlinked",
            p.display()
        );
    }
    let _ = std::fs::remove_dir_all(&proj_dir);
}

#[tokio::test]
async fn full_18_tool_unix_socket_roundtrip_and_clean_shutdown() {
    let proj_dir = temp_project_dir("all-18-tools");
    let init_state = SessionState::default();
    save_isor_folder(&proj_dir, &init_state).expect("save initial project");

    let mut store = SessionStore::new(init_state);
    let _ = store.mark_project_saved(proj_dir.clone());
    let backend = Arc::new(SessionBackend::from_store(store));
    let events_rx = backend.subscribe_events();

    let cluster = McpSocketCluster::bind_temp(Arc::clone(&backend))
        .await
        .expect("bind cluster");

    let producer = connect_role_client(&cluster, CrewRole::Producer).await;
    let composer = connect_role_client(&cluster, CrewRole::Composer).await;
    let sound = connect_role_client(&cluster, CrewRole::Sound).await;
    let mixer = connect_role_client(&cluster, CrewRole::Mixer).await;

    // --- Shared Tool 2: catalog.list_starter_presets ---
    let presets_res = call_tool_raw(
        &producer,
        McpToolId::CatalogListStarterPresets,
        &ListStarterPresetsArgs {
            category: Some(StarterPresetCategory::All),
        },
    )
    .await
    .expect("catalog.list_starter_presets");
    let presets: ListStarterPresetsResult = parse_structured_ok(&presets_res);
    assert!(presets.presets.len() >= 10);

    // --- Shared Tool 3: session.report_quick_choices ---
    let qc_args = ReportQuickChoicesArgs::new(
        "Which vibe for the verse?",
        vec![
            QuickChoiceOption::new("opt_lofi", "Warm Lo-Fi", Some(Arc::from("Dusty Rhodes")))
                .unwrap(),
            QuickChoiceOption::new("opt_synth", "80s Synthwave", None).unwrap(),
        ],
    )
    .unwrap();
    let qc_res = call_tool_raw(&producer, McpToolId::SessionReportQuickChoices, &qc_args)
        .await
        .expect("session.report_quick_choices");
    let qc_out: ReportQuickChoicesResult = parse_structured_ok(&qc_res);
    assert!(qc_out.delivered);
    assert_eq!(qc_out.prompt.role, CrewRole::Producer);
    assert_eq!(backend.recorded_quick_choices().len(), 1);

    // --- @producer Tool 4: session.set_globals ---
    let globals_args = SessionSetGlobalsArgs::new(
        Some(88.0),
        Some("4/4".to_owned()),
        Some("F".to_owned()),
        Some(ScaleMode::Aeolian),
        Some(true),
    )
    .unwrap();
    let res = call_tool_raw(&producer, McpToolId::SessionSetGlobals, &globals_args)
        .await
        .expect("session.set_globals");
    let m_globals: McpMutationResult = parse_structured_ok(&res);
    assert_eq!(m_globals.staged_file.as_deref(), Some("session.toml"));

    // --- @producer Tool 5: section.upsert_map ---
    let sec_args = SectionUpsertMapArgs::new(vec![
        SectionUpsertSpec::new(
            SectionId::new("sec_verse").unwrap(),
            "Verse 1",
            1,
            8,
            Some("warm-intimate".to_owned()),
            Some("#56A3A6".to_owned()),
        )
        .unwrap(),
    ])
    .unwrap();
    let res = call_tool_raw(&producer, McpToolId::SectionUpsertMap, &sec_args)
        .await
        .expect("section.upsert_map");
    let _: McpMutationResult = parse_structured_ok(&res);

    // --- @producer Tool 6: chord.set_progression ---
    let chord_args = ChordSetProgressionArgs::new(1, "Fm9:2 | Cm7:2 | DbMaj7:2 | C7alt:2").unwrap();
    let res = call_tool_raw(&producer, McpToolId::ChordSetProgression, &chord_args)
        .await
        .expect("chord.set_progression");
    let _: McpMutationResult = parse_structured_ok(&res);

    // --- @producer Tool 7: track.manage_roster ---
    let trk_drums = TrackId::new("trk_drums").unwrap();
    let trk_rhodes = TrackId::new("trk_rhodes").unwrap();
    let trk_reverb = TrackId::new("bus_reverb").unwrap();
    let roster_args = TrackManageRosterArgs::new(vec![
        TrackRosterOp::CreateTrack {
            track_id: trk_drums.clone(),
            name: "BoomBap Kit".to_owned(),
            kind: TrackKind::Midi,
            register_hint: Some("percussion".to_owned()),
        },
        TrackRosterOp::CreateTrack {
            track_id: trk_rhodes.clone(),
            name: "Warm Rhodes".to_owned(),
            kind: TrackKind::Midi,
            register_hint: Some("C3..C5".to_owned()),
        },
        TrackRosterOp::CreateTrack {
            track_id: trk_reverb.clone(),
            name: "Hall Verb Bus".to_owned(),
            kind: TrackKind::Bus,
            register_hint: None,
        },
        TrackRosterOp::SetRegisterHint {
            track_id: trk_rhodes.clone(),
            register_hint: Some("C3..G5".to_owned()),
        },
    ])
    .unwrap();
    let res = call_tool_raw(&producer, McpToolId::TrackManageRoster, &roster_args)
        .await
        .expect("track.manage_roster");
    let _: McpMutationResult = parse_structured_ok(&res);

    // Confirm OriginalA (base_state) is STILL pristine while PreviewB holds the mutations.
    assert!(backend.base_state().tracks().is_empty());
    assert_eq!(backend.snapshot().tracks.len(), 3);
    assert!(backend.snapshot().has_pending_preview);
    assert!(!backend.snapshot().can_undo);
    assert!(proj_dir.join(".isor-cache/preview/session.toml").exists());

    // --- @composer Tool 8 (Error Case 1: Scale-Lock violation returns ScoreCompileFailureDto without mutating) ---
    let rev_before_bad_score = backend.snapshot().revision_id;
    let clip_id = ClipId::new("clip_rhodes_v1").unwrap();
    // F Aeolian scale-lock: F#4 is out of F minor and not in Fm9; sustained 4.0 beats triggers ScaleLockOutOfKey.
    let bad_scale_dsl =
        "@isor-score v1\n[clip \"clip_rhodes_v1\" bars=1..5]\n1.1 : [F#4] * 4.0 @80\n";
    let bad_scale_args =
        ScoreWriteClipArgs::new(trk_rhodes.clone(), clip_id.clone(), 1, 4, bad_scale_dsl).unwrap();
    let bad_scale_res = call_tool_raw(&composer, McpToolId::ScoreWriteClip, &bad_scale_args)
        .await
        .expect("structured error response for scale-lock violation");
    let compile_fail: ScoreCompileFailureDto = parse_structured_err(&bad_scale_res);
    assert_eq!(compile_fail.track_id, trk_rhodes);
    assert_eq!(compile_fail.clip_id, clip_id);
    assert!(!compile_fail.diagnostics.is_empty());
    assert_eq!(compile_fail.diagnostics[0].line, 3);
    assert!(compile_fail.diagnostics[0].column >= 1);
    assert!(
        compile_fail.diagnostics[0].suggested_pitch.is_some(),
        "expected Scale-Lock suggested_pitch repair hint"
    );
    assert_eq!(backend.snapshot().revision_id, rev_before_bad_score);

    // --- @composer Tool 8 (Success Case: valid F minor chord voicing) ---
    let valid_dsl = "@isor-score v1\n[clip \"clip_rhodes_v1\" bars=1..5]\n1.1 : [F3 Ab3 C4 Eb4] * 4.0 @80\n3.1 : [C3 G3 Bb3 Eb4] * 4.0 @76\n";
    let write_args =
        ScoreWriteClipArgs::new(trk_rhodes.clone(), clip_id.clone(), 1, 4, valid_dsl).unwrap();
    let write_res = call_tool_raw(&composer, McpToolId::ScoreWriteClip, &write_args)
        .await
        .expect("score.write_clip");
    let write_out: ScoreWriteClipResult = parse_structured_ok(&write_res);
    assert_eq!(write_out.compiled_note_count, 8);
    assert_eq!(
        write_out.mutation.staged_file.as_deref(),
        Some("scores/trk_rhodes.score")
    );
    assert!(
        proj_dir
            .join(".isor-cache/preview/scores/trk_rhodes.score")
            .exists()
    );

    // --- @composer Tool 9: score.transform_clip (SetGroove + DuplicateBars) ---
    let groove_args = ScoreTransformClipArgs::new(
        trk_rhodes.clone(),
        clip_id.clone(),
        ScoreClipTransform::SetGroove {
            groove: Some("boombap-swing-58".to_owned()),
            humanize: HumanizeSpec::new(6.0, 10.0, 12.0, 1.0, 42).unwrap(),
        },
    )
    .unwrap();
    let res = call_tool_raw(&composer, McpToolId::ScoreTransformClip, &groove_args)
        .await
        .expect("score.transform_clip SetGroove");
    let _: McpMutationResult = parse_structured_ok(&res);

    let dup_clip_id = ClipId::new("clip_rhodes_v2").unwrap();
    let dup_args = ScoreTransformClipArgs::new(
        trk_rhodes.clone(),
        clip_id.clone(),
        ScoreClipTransform::DuplicateBars {
            target_bar_start: 5,
            new_clip_id: Some(dup_clip_id.clone()),
        },
    )
    .unwrap();
    let res = call_tool_raw(&composer, McpToolId::ScoreTransformClip, &dup_args)
        .await
        .expect("score.transform_clip DuplicateBars");
    let _: McpMutationResult = parse_structured_ok(&res);

    let quant_args = ScoreTransformClipArgs::new(
        trk_rhodes.clone(),
        clip_id.clone(),
        ScoreClipTransform::Quantize {
            resolution: GridResolution::Sixteenth,
            strength: 1.0,
        },
    )
    .unwrap();
    let res = call_tool_raw(&composer, McpToolId::ScoreTransformClip, &quant_args)
        .await
        .expect("score.transform_clip Quantize");
    let _: McpMutationResult = parse_structured_ok(&res);

    // --- @composer Tool 10: score.delete_clip ---
    let del_args = ScoreDeleteClipArgs::new(trk_rhodes.clone(), dup_clip_id);
    let res = call_tool_raw(&composer, McpToolId::ScoreDeleteClip, &del_args)
        .await
        .expect("score.delete_clip");
    let _: McpMutationResult = parse_structured_ok(&res);

    // --- @sound Tool 11: catalog.search_samples ---
    let smp_args = CatalogSearchSamplesArgs::new(
        "rhodes warm",
        Some("keys".to_owned()),
        Some(88.0),
        Some("Fm".to_owned()),
        4,
    )
    .unwrap();
    let res = call_tool_raw(&sound, McpToolId::CatalogSearchSamples, &smp_args)
        .await
        .expect("catalog.search_samples");
    let smp_out: CatalogSearchSamplesResult = parse_structured_ok(&res);
    assert!(!smp_out.matches.is_empty());

    // --- @sound Tool 12: catalog.search_plugins ---
    let plg_args = CatalogSearchPluginsArgs::new(
        "diva",
        PluginSearchKind::Instrument,
        Some(PluginFormatFilter::Clap),
    )
    .unwrap();
    let res = call_tool_raw(&sound, McpToolId::CatalogSearchPlugins, &plg_args)
        .await
        .expect("catalog.search_plugins");
    let plg_out: CatalogSearchPluginsResult = parse_structured_ok(&res);
    assert_eq!(plg_out.matches.len(), 1);
    assert_eq!(plg_out.matches[0].name, "Diva");

    // --- @sound Tool 13: rack.configure_chain ---
    let fx_sat_id = DeviceId::new("fx_sat").unwrap();
    let rack_cfg_args = RackConfigureChainArgs::new(
        trk_rhodes.clone(),
        RackInstrumentSpec::new(
            RackInstrumentKind::Core(CoreInstrumentKind::Keys),
            Some(Arc::from("vintage-mk1-warm")),
            None,
            BTreeMap::new(),
        )
        .unwrap(),
        vec![
            RackFxSpec::new(
                fx_sat_id.clone(),
                RackFxKind::Core(CoreFxKind::TapeSaturator),
                true,
                BTreeMap::new(),
            )
            .unwrap(),
        ],
    )
    .unwrap();
    let res = call_tool_raw(&sound, McpToolId::RackConfigureChain, &rack_cfg_args)
        .await
        .expect("rack.configure_chain");
    let m_rack: McpMutationResult = parse_structured_ok(&res);
    assert_eq!(
        m_rack.staged_file.as_deref(),
        Some("racks/trk_rhodes.rack.toml")
    );
    assert!(
        proj_dir
            .join(".isor-cache/preview/racks/trk_rhodes.rack.toml")
            .exists()
    );

    // --- @sound Tool 14: rack.set_params_and_macros ---
    let rack_pm_args = RackSetParamsAndMacrosArgs::new(
        trk_rhodes.clone(),
        vec![
            RackParamUpdate::new(MacroTargetDevice::Fx(fx_sat_id.clone()), "drive", 0.35).unwrap(),
        ],
        vec![
            MacroBinding::new(
                1,
                "Warmth",
                0.5,
                vec![
                    MacroTargetRef::new(MacroTargetDevice::Fx(fx_sat_id), "drive", 0.1, 0.7)
                        .unwrap(),
                ],
            )
            .unwrap(),
        ],
    )
    .unwrap();
    let res = call_tool_raw(&sound, McpToolId::RackSetParamsAndMacros, &rack_pm_args)
        .await
        .expect("rack.set_params_and_macros");
    let _: McpMutationResult = parse_structured_ok(&res);

    // --- @mixer Tool 15: analysis.bounce_metrics ---
    let bounce_args = AnalysisBounceMetricsArgs::new(1, 3, true).unwrap();
    let res = call_tool_raw(&mixer, McpToolId::AnalysisBounceMetrics, &bounce_args)
        .await
        .expect("analysis.bounce_metrics");
    let report: AcousticMetricsReport = parse_structured_ok(&res);
    assert_eq!(report.bar_start, 1);
    assert_eq!(report.bar_end, 3);
    assert_eq!(report.track_peaks_db.len(), 3);
    assert!(report.integrated_lufs.is_finite());
    assert!(report.true_peak_dbtp.is_finite());

    // Confirm preview acoustic metrics were populated on SessionViewSnapshot.pending_diff!
    let snap_after_bounce = backend.snapshot();
    let diff = snap_after_bounce
        .pending_diff
        .as_ref()
        .expect("pending_diff active after preview bounce");
    assert_eq!(diff.integrated_lufs, Some(report.integrated_lufs));
    assert_eq!(diff.true_peak_dbtp, Some(report.true_peak_dbtp));

    // --- @mixer Tool 16: mixer.set_strips ---
    let strips_args = MixerSetStripsArgs::new(vec![
        MixerStripPatch::new(
            trk_rhodes.clone(),
            Some(-4.5),
            Some(-0.15),
            Some(false),
            Some(false),
            Some(125.0),
            false,
        )
        .unwrap(),
    ])
    .unwrap();
    let res = call_tool_raw(&mixer, McpToolId::MixerSetStrips, &strips_args)
        .await
        .expect("mixer.set_strips");
    let m_mix: McpMutationResult = parse_structured_ok(&res);
    assert_eq!(m_mix.staged_file.as_deref(), Some("mixer.toml"));
    assert!(proj_dir.join(".isor-cache/preview/mixer.toml").exists());

    // --- @mixer Tool 17: mixer.configure_routing ---
    let routing_args = MixerConfigureRoutingArgs::new(
        vec![MixerSendSpec::new(trk_rhodes.clone(), trk_reverb.clone(), -12.0, false).unwrap()],
        vec![
            SidechainLinkSpec::new(trk_drums.clone(), trk_rhodes.clone(), -3.5, Some(140.0))
                .unwrap(),
        ],
    )
    .unwrap();
    let res = call_tool_raw(&mixer, McpToolId::MixerConfigureRouting, &routing_args)
        .await
        .expect("mixer.configure_routing");
    let _: McpMutationResult = parse_structured_ok(&res);

    // --- @mixer Tool 18: mixer.write_automation ---
    let auto_args = MixerWriteAutomationArgs::new(
        trk_rhodes.clone(),
        "gain_db",
        vec![
            AutomationPointSpec::new(1, 1, 0, -6.0, AutomationCurveShape::Linear).unwrap(),
            AutomationPointSpec::new(5, 1, 0, -3.0, AutomationCurveShape::Smooth).unwrap(),
        ],
    )
    .unwrap();
    let res = call_tool_raw(&mixer, McpToolId::MixerWriteAutomation, &auto_args)
        .await
        .expect("mixer.write_automation");
    let _: McpMutationResult = parse_structured_ok(&res);

    // --- Shared Tool 1: session.inspect_range (works even if UI toggled to OriginalA) ---
    backend
        .send_command(ProjectCommand::SetAbSlot(AbSlot::OriginalA))
        .expect("toggle UI to OriginalA");
    let inspect_args = InspectRangeArgs::new(1, 5, Some(vec![trk_rhodes.clone()])).unwrap();
    let res = call_tool_raw(&composer, McpToolId::SessionInspectRange, &inspect_args)
        .await
        .expect("session.inspect_range");
    let inspected: InspectRangeResult = parse_structured_ok(&res);
    assert!(inspected.has_pending_preview);
    assert_eq!(inspected.tracks.len(), 1);
    assert_eq!(inspected.tracks[0].track_id, trk_rhodes);
    assert_eq!(inspected.tracks[0].midi_clip_count, 1);
    assert!(inspected.tracks[0].score_excerpt.is_some());

    // Confirm ActionPillAdded and QuickChoicesReported events were broadcast.
    let mut saw_pill = false;
    let mut saw_qc = false;
    while let Ok(ev) = events_rx.try_recv() {
        match ev {
            BackendEvent::ActionPillAdded(_) => saw_pill = true,
            BackendEvent::QuickChoicesReported(_) => saw_qc = true,
            _ => {}
        }
    }
    assert!(saw_pill, "expected BackendEvent::ActionPillAdded");
    assert!(saw_qc, "expected BackendEvent::QuickChoicesReported");

    // Cleanly cancel clients & shut down cluster, verifying zero leftover .sock files.
    let _ = producer.cancel().await;
    let _ = composer.cancel().await;
    let _ = sound.cancel().await;
    let _ = mixer.cancel().await;

    let sock_paths: Vec<PathBuf> = cluster
        .socket_paths()
        .iter()
        .map(|(_, p)| p.clone())
        .collect();
    let runtime_dir = cluster.runtime_dir().to_path_buf();
    cluster.shutdown().await.expect("clean cluster shutdown");
    for p in &sock_paths {
        assert!(!p.exists(), "socket '{}' should be unlinked", p.display());
    }
    assert!(!runtime_dir.exists(), "temp runtime_dir should be removed");
    let _ = std::fs::remove_dir_all(&proj_dir);
}

#[tokio::test]
async fn socket_path_limit_enforced_and_shutdown_cancels_live_clients() {
    let backend = Arc::new(SessionBackend::default());

    // 1. Over-long socket directory (> 80 bytes with `/producer.sock`) must fail pre-flight with zero disk side effects.
    let overlong_dir = PathBuf::from(
        "/tmp/isor-mcp-overlong-directory-name-exceeding-eighty-byte-macos-sun-len-safety",
    );
    let _ = std::fs::remove_dir_all(&overlong_dir);
    let bind_err = match McpSocketCluster::bind_in_dir(&overlong_dir, Arc::clone(&backend)).await {
        Ok(_) => panic!("over-80-byte socket path must be rejected"),
        Err(err) => err,
    };
    assert!(matches!(
        bind_err,
        isor_harness::HarnessError::SocketPathTooLong {
            max_bytes: MAX_MCP_SOCKET_PATH_BYTES,
            ..
        }
    ));
    assert!(!overlong_dir.exists());

    // 2. Shutdown while live clients are still open (not pre-cancelled) cancels sessions and unlinks sockets cleanly.
    let cluster = McpSocketCluster::bind_temp(Arc::clone(&backend))
        .await
        .expect("bind temp cluster");
    let live_producer = connect_role_client(&cluster, CrewRole::Producer).await;
    let live_mixer = connect_role_client(&cluster, CrewRole::Mixer).await;
    let _ = live_producer
        .peer()
        .list_all_tools()
        .await
        .expect("live list_tools");

    let sock_paths: Vec<PathBuf> = cluster
        .socket_paths()
        .iter()
        .map(|(_, p)| p.clone())
        .collect();
    let runtime_dir = cluster.runtime_dir().to_path_buf();

    cluster
        .shutdown()
        .await
        .expect("shutdown with active clients");
    for p in &sock_paths {
        assert!(!p.exists(), "socket '{}' must be unlinked", p.display());
    }
    assert!(!runtime_dir.exists());

    drop(live_producer);
    drop(live_mixer);
}

#[tokio::test]
async fn score_syntax_error_preservation_and_low_end_masking_mitigation() {
    let backend = Arc::new(SessionBackend::default());
    let cluster = McpSocketCluster::bind_temp(Arc::clone(&backend))
        .await
        .expect("bind temp cluster");

    let producer = connect_role_client(&cluster, CrewRole::Producer).await;
    let composer = connect_role_client(&cluster, CrewRole::Composer).await;
    let sound = connect_role_client(&cluster, CrewRole::Sound).await;
    let mixer = connect_role_client(&cluster, CrewRole::Mixer).await;

    let trk_sub_a = TrackId::new("trk_sub_a").unwrap();
    let trk_sub_b = TrackId::new("trk_sub_b").unwrap();
    let roster_args = TrackManageRosterArgs::new(vec![
        TrackRosterOp::CreateTrack {
            track_id: trk_sub_a.clone(),
            name: "Sub Bass A".to_owned(),
            kind: TrackKind::Midi,
            register_hint: Some("C1..C3".to_owned()),
        },
        TrackRosterOp::CreateTrack {
            track_id: trk_sub_b.clone(),
            name: "Sub Bass B".to_owned(),
            kind: TrackKind::Midi,
            register_hint: Some("C1..C3".to_owned()),
        },
    ])
    .unwrap();
    let res = call_tool_raw(&producer, McpToolId::TrackManageRoster, &roster_args)
        .await
        .expect("create two bass tracks");
    let _: McpMutationResult = parse_structured_ok(&res);

    // 1. Headerless syntax error on line 2 must report line=2 and leave preview revision unchanged.
    let rev_before = backend.snapshot().revision_id;
    let bad_syntax_args = ScoreWriteClipArgs::new(
        trk_sub_a.clone(),
        ClipId::new("clip_bad").unwrap(),
        1,
        2,
        "# headerless clip\n1.1 : [INVALID_PITCH_TOKEN] * 4.0 @100",
    )
    .unwrap();
    let bad_syntax_res = call_tool_raw(&composer, McpToolId::ScoreWriteClip, &bad_syntax_args)
        .await
        .expect("structured error on syntax failure");
    let syntax_fail: ScoreCompileFailureDto = parse_structured_err(&bad_syntax_res);
    assert_eq!(syntax_fail.diagnostics[0].line, 2);
    assert_eq!(backend.snapshot().revision_id, rev_before);

    // 2. Configure both tracks as Sub 808 Poly synths and write overlapping F2 sustained basslines (87.3 Hz).
    for trk in [&trk_sub_a, &trk_sub_b] {
        let cfg = RackConfigureChainArgs::new(
            trk.clone(),
            RackInstrumentSpec::core(CoreInstrumentKind::Poly),
            Vec::new(),
        )
        .unwrap();
        let r = call_tool_raw(&sound, McpToolId::RackConfigureChain, &cfg)
            .await
            .expect("configure poly synth");
        let _: McpMutationResult = parse_structured_ok(&r);

        let score_args = ScoreWriteClipArgs::new(
            trk.clone(),
            ClipId::new(format!("clip_{trk}")).unwrap(),
            1,
            2,
            "1.1 : [F2] * 4.0 @115\n2.1 : [F2] * 4.0 @115",
        )
        .unwrap();
        let r = call_tool_raw(&composer, McpToolId::ScoreWriteClip, &score_args)
            .await
            .expect("write headerless F2 bass clip");
        let out: ScoreWriteClipResult = parse_structured_ok(&r);
        assert_eq!(out.compiled_note_count, 2);
    }

    // 3. Bounce bars 1..3: overlapping F2 energy in 45..=140 Hz triggers low_end_masking_pairs.
    let bounce_args = AnalysisBounceMetricsArgs::new(1, 3, true).unwrap();
    let r1 = call_tool_raw(&mixer, McpToolId::AnalysisBounceMetrics, &bounce_args)
        .await
        .expect("bounce before HPF");
    let rep1: AcousticMetricsReport = parse_structured_ok(&r1);
    assert!(
        !rep1.low_end_masking_pairs.is_empty(),
        "expected low-end masking alert between trk_sub_a and trk_sub_b, got {rep1:?}"
    );

    // 4. Carve trk_sub_b with HPF @ 130 Hz via mixer.set_strips -> low-end masking pair resolves.
    let hpf_args = MixerSetStripsArgs::new(vec![
        MixerStripPatch::new(
            trk_sub_b.clone(),
            None,
            None,
            None,
            None,
            Some(130.0),
            false,
        )
        .unwrap(),
    ])
    .unwrap();
    let r_hpf = call_tool_raw(&mixer, McpToolId::MixerSetStrips, &hpf_args)
        .await
        .expect("apply HPF");
    let _: McpMutationResult = parse_structured_ok(&r_hpf);

    let r2 = call_tool_raw(&mixer, McpToolId::AnalysisBounceMetrics, &bounce_args)
        .await
        .expect("bounce after HPF");
    let rep2: AcousticMetricsReport = parse_structured_ok(&r2);
    assert!(
        rep2.low_end_masking_pairs.is_empty(),
        "HPF @ 130Hz should clear low-end masking alert, got {rep2:?}"
    );

    let _ = producer.cancel().await;
    let _ = composer.cancel().await;
    let _ = sound.cancel().await;
    let _ = mixer.cancel().await;
    cluster.shutdown().await.expect("clean shutdown");
}

fn write_test_wav_pcm16_mono(path: &Path, sample_rate: u32, freq_hz: f32, duration_ms: u32) {
    let total_frames = ((u64::from(sample_rate) * u64::from(duration_ms)) / 1000).max(64) as usize;
    let data_bytes = (total_frames * 2) as u32;
    let riff_size = 36 + data_bytes;

    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16_u32.to_le_bytes());
    out.extend_from_slice(&1_u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1_u16.to_le_bytes()); // mono
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    out.extend_from_slice(&2_u16.to_le_bytes());
    out.extend_from_slice(&16_u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());

    let sr = sample_rate as f32;
    for i in 0..total_frames {
        let t = i as f32 / sr;
        let env = (-t * 6.0).exp();
        let sample = (std::f32::consts::TAU * freq_hz * t).sin() * env * 0.75;
        let pcm = (sample.clamp(-1.0, 1.0) * f32::from(i16::MAX)) as i16;
        out.extend_from_slice(&pcm.to_le_bytes());
    }

    std::fs::write(path, out).expect("write synthetic test WAV file");
}

#[tokio::test]
async fn sound_role_mcp_socket_queries_sqlite_fts5_catalog_with_role_isolation() {
    let work_dir = temp_project_dir("sqlite-fts5-mcp");
    let sample_dir = work_dir.join("samples");
    std::fs::create_dir_all(&sample_dir).expect("create temp sample dir");

    let kick_wav = sample_dir.join("dusty_lofi_kick_88_bpm_Fm.wav");
    let hat_wav = sample_dir.join("bright_vinyl_hat_120_bpm.wav");
    // 87.31 Hz = F2 (MIDI 41) so YIN pitch detection and filename metadata both resolve cleanly.
    write_test_wav_pcm16_mono(&kick_wav, 48_000, 87.31, 250);
    write_test_wav_pcm16_mono(&hat_wav, 48_000, 6_500.0, 180);

    let db_path = work_dir.join("catalog.db");
    let db = SampleCatalogDb::open(&db_path).expect("open SQLite WAL + FTS5 catalog");
    let shared_db = Arc::new(Mutex::new(db));
    let catalog_store = Arc::new(McpCatalogStore::with_catalog_db(Arc::clone(&shared_db)));

    let backend = Arc::new(SessionBackend::new(SessionState::default()));
    let cluster = McpSocketCluster::bind_temp_with_catalog(backend, catalog_store)
        .await
        .expect("bind 4-role MCP socket cluster with live SQLite catalog");

    let producer = connect_role_client(&cluster, CrewRole::Producer).await;
    let composer = connect_role_client(&cluster, CrewRole::Composer).await;
    let sound = connect_role_client(&cluster, CrewRole::Sound).await;
    let mixer = connect_role_client(&cluster, CrewRole::Mixer).await;

    // 1. Before indexing any user samples, `@sound` cleanly falls back to built-in studio samples.
    let initial_args = CatalogSearchSamplesArgs::new("kick", None, Some(88.0), None, 8).unwrap();
    let fallback_res = call_tool_raw(&sound, McpToolId::CatalogSearchSamples, &initial_args)
        .await
        .expect("fallback catalog.search_samples call");
    let fallback: CatalogSearchSamplesResult = parse_structured_ok(&fallback_res);
    assert!(
        fallback
            .matches
            .iter()
            .any(|m| m.sample_id == "smp_kick_boombap_01"),
        "expected built-in fallback when user SQLite catalog is empty, got {fallback:?}"
    );

    // 2. Index the temporary folder into the shared SQLite WAL + FTS5 database.
    {
        let mut db_guard = shared_db.lock().expect("lock catalog db");
        db_guard
            .add_folder(&sample_dir)
            .expect("register temp sample folder");
        let cancel = AtomicBool::new(false);
        let report = SampleIndexer::new()
            .with_worker_threads(2)
            .scan_catalog(&mut db_guard, None, &cancel, |_| {})
            .expect("scan temp sample folder");
        assert_eq!(report.newly_indexed, 2);
        assert!(!report.cancelled);
    }

    // 3. `@sound` calling `catalog.search_samples` over its real Unix socket now returns
    //    freshly indexed SQLite WAL + FTS5 samples with full acoustic metadata.
    let fts_args = CatalogSearchSamplesArgs::new(
        "lofi kick",
        Some("kick".to_owned()),
        Some(88.0),
        Some("F".to_owned()),
        8,
    )
    .unwrap();
    let sound_res = call_tool_raw(&sound, McpToolId::CatalogSearchSamples, &fts_args)
        .await
        .expect("@sound catalog.search_samples over Unix socket");
    let found: CatalogSearchSamplesResult = parse_structured_ok(&sound_res);
    assert_eq!(
        found.matches.len(),
        1,
        "expected 1 freshly indexed FTS5 kick match, got {found:?}"
    );
    let top = &found.matches[0];
    assert!(
        top.name.to_ascii_lowercase().contains("kick"),
        "unexpected match name: {}",
        top.name
    );
    assert!(
        top.path.ends_with("dusty_lofi_kick_88_bpm_Fm.wav"),
        "expected indexed filesystem path, got {}",
        top.path
    );
    assert_eq!(top.category.as_deref(), Some("kick"));
    assert_eq!(top.bpm, Some(88.0));
    assert_eq!(top.key.as_deref(), Some("F"));
    assert_eq!(top.root_midi_note, Some(41));
    assert_eq!(top.sample_rate, Some(48_000));
    assert!(top.duration_ms.is_some_and(|ms| ms >= 200));
    assert!(
        top.sha256.as_ref().is_some_and(|h| h.len() == 64),
        "expected 64-char sha256, got {:?}",
        top.sha256
    );
    assert!(
        top.integrated_lufs.is_some_and(f32::is_finite),
        "expected finite integrated_lufs, got {:?}",
        top.integrated_lufs
    );
    assert!(
        top.spectral_centroid_hz
            .is_some_and(|hz| hz.is_finite() && hz > 0.0),
        "expected positive finite spectral_centroid_hz, got {:?}",
        top.spectral_centroid_hz
    );
    assert!(
        top.crest_factor_db
            .is_some_and(|db| db.is_finite() && db >= 0.0),
        "expected non-negative finite crest_factor_db, got {:?}",
        top.crest_factor_db
    );
    assert!(
        !top.tags.is_empty(),
        "expected semantic/acoustic tags populated on FTS5 match"
    );

    // 4. Verify strict `@sound`-exclusive role isolation across the other 3 Unix sockets.
    let sound_tools = sound
        .peer()
        .list_all_tools()
        .await
        .expect("@sound list_tools");
    assert!(
        sound_tools
            .iter()
            .any(|t| t.name.as_ref() == McpToolId::CatalogSearchSamples.as_str()),
        "@sound must advertise catalog.search_samples"
    );

    for (role, client) in [
        (CrewRole::Producer, &producer),
        (CrewRole::Composer, &composer),
        (CrewRole::Mixer, &mixer),
    ] {
        let tools = client
            .peer()
            .list_all_tools()
            .await
            .expect("list_all_tools on non-sound role");
        assert!(
            !tools
                .iter()
                .any(|t| t.name.as_ref() == McpToolId::CatalogSearchSamples.as_str()),
            "{role} must NOT advertise catalog.search_samples"
        );
        let denied = call_tool_raw(client, McpToolId::CatalogSearchSamples, &fts_args).await;
        match denied {
            Err(ServiceError::McpError(err)) => {
                assert_eq!(
                    err.code,
                    ErrorCode::INVALID_REQUEST,
                    "{role} denial must use INVALID_REQUEST"
                );
                assert!(
                    err.message.contains("permission denied"),
                    "{role} denial message should mention permission denied: {}",
                    err.message
                );
            }
            other => panic!("expected McpError permission denial for {role}, got {other:?}"),
        }
    }

    let _ = producer.cancel().await;
    let _ = composer.cancel().await;
    let _ = sound.cancel().await;
    let _ = mixer.cancel().await;
    cluster.shutdown().await.expect("clean shutdown");
    let _ = std::fs::remove_dir_all(&work_dir);
}
