//! Slice 08 integration tests for the closed-loop acoustic analyzer in `isor-harness`:
//! - `analysis.bounce_metrics` A/B `pending_diff` population (`base_integrated_lufs`,
//!   `base_true_peak_dbtp`, `lufs_delta`, `true_peak_delta_dbtp`, `clipping_tracks`,
//!   `masking_tracks`, `low_end_masking_count`, `low_end_masking_summary`) and revision-tied
//!   `latest_acoustic_alerts` caching
//! - Automatic `[ACOUSTIC_ALERTS]` injection in `CrewRouter` (`<= 400 tokens`, `< 5ms` on 32 tracks)
//!   and clean clearing after `AcceptPreview`, `RevertPreview`, or clean re-bounce
//! - Closed-loop `@mixer` remediation via `mock-acp-agent` (`mixer.set_strips` gain trim + HPF
//!   and `mixer.configure_routing` sidechain ducking) clearing alerts and preserving A/B deltas

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use isor_core::{
    BarBeat, DEFAULT_PPQ, DEFAULT_SAMPLE_RATE, PitchClass, Scale, ScaleMode, SectionId,
    TimeSignature, TrackId,
};
use isor_harness::{
    ALL_CREW_ROLES, AcpSessionPool, AcpSessionPoolConfig, AgentProvider, CrewRouter, HarnessError,
    McpSocketCluster, RolePromptOutcome, RoleSession, RoleSessionConfig, RoleSessionUpdate,
    RoleStopReason, StudioCrewBackend, StudioCrewConfig, build_musical_context_sieve_from_backend,
    compute_acoustic_comparison_for_states,
};
use isor_protocol::{
    AcousticMetricsReport, AcpHarnessConfig, AcpHarnessKind, ActionPillTarget,
    AnalysisBounceMetricsArgs, BackendEvent, ChordEvent, CoreInstrumentKind, CrewChatRequest,
    CrewRole, CrewTurnEvent, ISOR_SCORE_V1_HEADER, LOW_END_MASKING_MAX_HZ, LOW_END_MASKING_MIN_HZ,
    MasterBusSnapshot, McpMutationResult, McpToolId, MixerSetStripsArgs, MixerStripPatch,
    MusicalSieveQuery, PreviewAcousticUpdate, ProjectCommand, ProviderKind, RackInstrumentSpec,
    SIEVE_HEADER_V1, SIEVE_MAX_TOKENS_CAP, SieveAcousticAlert, SongSection, StudioBackendHandle,
    TrackKind, TrackSnapshot, TurnId, estimate_sieve_tokens,
};
use isor_session::{
    PreviewMutationPlan, SessionBackend, SessionState, SessionStore, save_isor_folder,
};
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ClientCapabilities, ClientConfig, Implementation,
};
use rmcp::service::{RoleClient, RunningService, ServiceError, ServiceExt};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use tokio::net::UnixStream;

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn mock_agent_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_mock-acp-agent"))
}

fn temp_project_dir(label: &str) -> PathBuf {
    let pid = std::process::id();
    let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = PathBuf::from(format!("/tmp/isor-s8-{label}-{pid:x}-{seq:x}.isor"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp project dir");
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
        Implementation::new(format!("s8-client-{}", role.as_str()), "0.1.0"),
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

async fn wait_for_turn_completed(
    rx: &async_channel::Receiver<BackendEvent>,
    target_turn: TurnId,
    timeout: Duration,
) -> Vec<BackendEvent> {
    let mut collected = Vec::new();
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for TurnCompleted({target_turn}); collected so far: {collected:#?}"
        );
        let ev = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out awaiting BackendEvent")
            .expect("event channel closed unexpectedly");
        let is_done =
            matches!(ev, BackendEvent::TurnCompleted { turn_id } if turn_id == target_turn);
        collected.push(ev);
        if is_done {
            return collected;
        }
    }
}

fn build_two_track_low_end_session(
    track_a_id: &str,
    track_a_name: &str,
    track_b_id: &str,
    track_b_name: &str,
    gain_a_db: f32,
    gain_b_db: f32,
    hpf_b_hz: Option<f32>,
) -> SessionState {
    let trk_a = TrackId::new(track_a_id).unwrap();
    let trk_b = TrackId::new(track_b_id).unwrap();

    let mut state = SessionState::default()
        .with_master_limiter_ceiling_dbtp(0.0)
        .unwrap();
    state = state
        .with_added_track(trk_a.clone(), track_a_name, TrackKind::Midi, Some("C1..C3"))
        .unwrap();
    state = state
        .with_added_track(trk_b.clone(), track_b_name, TrackKind::Midi, Some("C1..C3"))
        .unwrap();

    for (tid, gain_db, hpf_hz) in [(&trk_a, gain_a_db, None), (&trk_b, gain_b_db, hpf_b_hz)] {
        state = state
            .with_rack_instrument(tid, RackInstrumentSpec::core(CoreInstrumentKind::Poly))
            .unwrap();
        let dsl = format!(
            "{ISOR_SCORE_V1_HEADER}\n[clip \"clip_{tid}\" bars=1..3]\n1.1 : [F2] * 4.0 @120\n2.1 : [F2] * 4.0 @120"
        );
        state = state
            .with_track_score_dsl(tid, &dsl)
            .expect("compile F2 bass score");
        state = state.with_track_gain_db(tid, gain_db).unwrap();
        state = state.with_track_hpf_hz(tid, hpf_hz).unwrap();
    }

    state
}

fn build_32_track_session_with_alerts_tracks() -> SessionState {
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
            "Chorus",
            13,
            8,
            "#DB504A",
        )
        .unwrap(),
    ];
    let chords = vec![
        ChordEvent::new(BarBeat::new(1, 1, 0), "Fm9").unwrap(),
        ChordEvent::new(BarBeat::new(5, 1, 0), "Cm7").unwrap(),
        ChordEvent::new(BarBeat::new(9, 1, 0), "DbMaj7").unwrap(),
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
        trk.pan = if idx % 2 == 0 { 0.1 } else { -0.1 };
        tracks.push(Arc::new(trk));
    }

    SessionState::build_validated(
        "Slice 08 32-Track Sieve",
        96.0,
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

fn open_saved_backend_with_state(proj_dir: &Path, init_state: SessionState) -> Arc<SessionBackend> {
    save_isor_folder(proj_dir, &init_state).expect("save initial .isor project");
    let mut store = SessionStore::new(init_state);
    let _ = store.mark_project_saved(proj_dir.to_path_buf());
    Arc::new(SessionBackend::from_store(store))
}

struct CapturingSession {
    role: CrewRole,
    captured: Arc<Mutex<Vec<(CrewRole, String)>>>,
}

#[async_trait::async_trait]
impl RoleSession for CapturingSession {
    fn role(&self) -> CrewRole {
        self.role
    }

    fn pid(&self) -> Option<u32> {
        None
    }

    async fn prompt(
        &self,
        _turn_id: TurnId,
        text: String,
        _event_tx: async_channel::Sender<RoleSessionUpdate>,
    ) -> Result<RolePromptOutcome, HarnessError> {
        self.captured
            .lock()
            .expect("lock captured prompts")
            .push((self.role, text));
        Ok(RolePromptOutcome {
            response_text: "Acknowledged.".to_owned(),
            stop_reason: RoleStopReason::EndTurn,
        })
    }

    fn cancel(&self) -> Result<(), HarnessError> {
        Ok(())
    }

    fn resolve_quick_choice(&self, _option_id: &str) -> bool {
        false
    }

    fn is_alive(&self) -> bool {
        true
    }

    async fn shutdown(&mut self) -> Result<(), HarnessError> {
        Ok(())
    }
}

struct CapturingProvider {
    captured: Arc<Mutex<Vec<(CrewRole, String)>>>,
}

#[async_trait::async_trait]
impl AgentProvider for CapturingProvider {
    fn provider_kind(&self) -> ProviderKind {
        ProviderKind::AcpCli
    }

    async fn spawn_role_session(
        &self,
        cfg: RoleSessionConfig,
    ) -> Result<Box<dyn RoleSession>, HarnessError> {
        Ok(Box::new(CapturingSession {
            role: cfg.role,
            captured: Arc::clone(&self.captured),
        }))
    }
}

#[tokio::test]
async fn analysis_bounce_metrics_populates_ab_diff_and_caches_alerts() {
    // Base A: clean moderate mix with trk_sub_b carved at 130 Hz (no clipping, no masking).
    let base_state = build_two_track_low_end_session(
        "trk_sub_a",
        "Sub Bass A",
        "trk_sub_b",
        "Sub Bass B",
        -12.0,
        -12.0,
        Some(130.0),
    );
    let backend = Arc::new(SessionBackend::from_store(SessionStore::new(base_state)));
    let cluster = McpSocketCluster::bind_temp(Arc::clone(&backend))
        .await
        .expect("bind temp cluster");
    let mixer = connect_role_client(&cluster, CrewRole::Mixer).await;

    let trk_sub_a = TrackId::new("trk_sub_a").unwrap();
    let trk_sub_b = TrackId::new("trk_sub_b").unwrap();

    // Mutate Preview B via mixer.set_strips: push both strips hot (+12 dB) & remove HPF on trk_sub_b.
    let hot_strips = MixerSetStripsArgs::new(vec![
        MixerStripPatch::new(trk_sub_a.clone(), Some(12.0), None, None, None, None, false).unwrap(),
        MixerStripPatch::new(trk_sub_b.clone(), Some(12.0), None, None, None, None, true).unwrap(),
    ])
    .unwrap();
    let res = call_tool_raw(&mixer, McpToolId::MixerSetStrips, &hot_strips)
        .await
        .expect("apply hot preview strips");
    let _: McpMutationResult = parse_structured_ok(&res);

    // Run MCP analysis.bounce_metrics over bars 1..3 with per-track metrics enabled.
    let bounce_args = AnalysisBounceMetricsArgs::new(1, 3, true).unwrap();
    let bounce_res = call_tool_raw(&mixer, McpToolId::AnalysisBounceMetrics, &bounce_args)
        .await
        .expect("analysis.bounce_metrics over MCP");
    let report: AcousticMetricsReport = parse_structured_ok(&bounce_res);

    assert!(
        report.has_peak_warning(),
        "hot +12dB preview must trigger peak/clipping warning, got {report:?}"
    );
    assert!(
        report.has_low_end_masking(),
        "overlapping F2 sub tracks must trigger FFT low-end masking, got {report:?}"
    );
    assert_eq!(report.track_peaks_db.len(), 2);
    assert!(
        report
            .track_peaks_db
            .iter()
            .all(|m| m.true_peak_dbtp.is_some()),
        "isor-analysis must populate per-track 4x true_peak_dbtp"
    );
    let first_pair = &report.low_end_masking_pairs[0];
    let clash_hz = first_pair
        .peak_clash_hz
        .expect("FFT masking must report peak_clash_hz");
    assert!(
        (LOW_END_MASKING_MIN_HZ as f32..=LOW_END_MASKING_MAX_HZ as f32).contains(&clash_hz),
        "peak_clash_hz {clash_hz} outside 40..=160 Hz"
    );
    assert!(first_pair.overlap_db.is_some());

    // Verify full A/B pending_diff population on SessionViewSnapshot.
    let snap = backend.snapshot();
    assert!(snap.has_pending_preview);
    let diff = snap
        .pending_diff
        .as_ref()
        .expect("pending_diff populated after analysis.bounce_metrics");
    assert!(diff.base_integrated_lufs.is_some());
    assert!(diff.base_true_peak_dbtp.is_some());
    assert!(diff.integrated_lufs.is_some());
    assert!(diff.true_peak_dbtp.is_some());
    let lufs_delta = diff.lufs_delta().expect("A/B lufs_delta");
    let tp_delta = diff
        .true_peak_delta_dbtp()
        .expect("A/B true_peak_delta_dbtp");
    assert!(
        lufs_delta > 6.0,
        "expected Preview B much louder than Base A, got lufs_delta={lufs_delta}"
    );
    assert!(
        tp_delta > 6.0,
        "expected Preview B True-Peak much higher than Base A, got tp_delta={tp_delta}"
    );
    assert!(diff.has_peak_warning());
    assert!(diff.has_low_end_masking());
    assert_eq!(diff.low_end_masking_count, 1);
    assert!(diff.low_end_masking_summary.is_some());
    assert!(
        diff.is_track_clipping(&trk_sub_a) && diff.is_track_clipping(&trk_sub_b),
        "expected both hot tracks in diff.clipping_tracks, got {:?}",
        diff.clipping_tracks
    );
    assert!(
        diff.is_track_masking(&trk_sub_a) && diff.is_track_masking(&trk_sub_b),
        "expected both clashing tracks in diff.masking_tracks, got {:?}",
        diff.masking_tracks
    );

    // Verify revision-tied latest_acoustic_alerts cache is populated with prioritized alerts.
    let alerts = backend.latest_acoustic_alerts();
    assert!(
        !alerts.is_empty(),
        "expected cached latest_acoustic_alerts after hot/clashing bounce"
    );
    assert!(
        alerts
            .iter()
            .any(|a| a.kind == "master_clipping" || a.kind == "master_true_peak"),
        "expected master clipping/true-peak alert, got {alerts:?}"
    );
    assert!(
        alerts.iter().any(|a| a.kind == "low_end_masking"),
        "expected low_end_masking alert, got {alerts:?}"
    );

    // AcceptPreview must clear both pending_diff and cached latest_acoustic_alerts.
    backend
        .send_command(ProjectCommand::AcceptPreview)
        .expect("AcceptPreview");
    assert!(backend.snapshot().pending_diff.is_none());
    assert!(backend.latest_acoustic_alerts().is_empty());

    let _ = mixer.cancel().await;
    cluster.shutdown().await.expect("clean cluster shutdown");
}

#[tokio::test]
async fn crew_router_auto_injects_acoustic_alerts_under_budget_and_clears_after_lifecycle_events() {
    let proj_dir = temp_project_dir("router-sieve");
    let init_state = build_32_track_session_with_alerts_tracks();
    let backend = open_saved_backend_with_state(&proj_dir, init_state);

    let captured: Arc<Mutex<Vec<(CrewRole, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(CapturingProvider {
        captured: Arc::clone(&captured),
    });

    let sockets =
        ALL_CREW_ROLES.map(|role| (role, proj_dir.join(format!("{}.sock", role.as_str()))));
    let pool_cfg = AcpSessionPoolConfig::new(
        AcpHarnessConfig::for_kind(AcpHarnessKind::AgyAcp),
        proj_dir.clone(),
        mock_agent_bin(),
        sockets,
    )
    .expect("valid pool config");
    let pool = Arc::new(AcpSessionPool::with_provider(pool_cfg, provider));
    let router = CrewRouter::new(Arc::clone(&backend), Arc::clone(&pool));

    let sample_alerts = vec![
        SieveAcousticAlert::new(
            "master_clipping",
            None,
            vec![TrackId::new("master").unwrap()],
            Some((1, 3)),
            "+2.4dBTP (120 clips); reduce master/track gain",
        )
        .unwrap(),
        SieveAcousticAlert::new(
            "track_clipping",
            None,
            vec![TrackId::new("trk_01").unwrap()],
            Some((1, 3)),
            "+1.8dBTP (64 clips); lower strip gain",
        )
        .unwrap(),
        SieveAcousticAlert::new(
            "low_end_masking",
            Some((40, 160)),
            vec![
                TrackId::new("trk_01").unwrap(),
                TrackId::new("trk_02").unwrap(),
            ],
            Some((1, 3)),
            "HPF trk_02 @ 125Hz or sidechain duck",
        )
        .unwrap(),
    ];

    // Helper: create a pending preview branch so we can test clean re-bounce, RevertPreview, and AcceptPreview.
    let start_preview = |backend: &Arc<SessionBackend>| {
        backend
            .apply_preview_mutation(CrewRole::Mixer, McpToolId::MixerSetStrips, None, |state| {
                let next = state.with_track_gain_db(&TrackId::new("trk_01").unwrap(), 0.0)?;
                Ok(PreviewMutationPlan {
                    next_state: next,
                    summary: "Preview strip tweak".to_owned(),
                    target: ActionPillTarget::new(None, None, None)?,
                    staged_rel_path: None,
                    output: (),
                })
            })
            .expect("start preview mutation");
    };

    // 1. Cache alerts on active preview revision and verify 32-track sieve < 5ms & <= 400 tokens.
    start_preview(&backend);
    let rev = backend.snapshot().revision_id;
    let applied = backend
        .record_acoustic_analysis_result(rev, None, sample_alerts.clone())
        .expect("cache alerts on preview rev");
    assert!(applied);

    let sieve_query = MusicalSieveQuery::new(
        None,
        Vec::new(),
        backend.latest_acoustic_alerts(),
        SIEVE_MAX_TOKENS_CAP,
    )
    .unwrap();
    let mut durations_us = Vec::with_capacity(25);
    for _ in 0..25 {
        let t0 = Instant::now();
        let sieve = build_musical_context_sieve_from_backend(&backend, &sieve_query)
            .expect("build 32-track sieve with alerts");
        let elapsed_us = t0.elapsed().as_micros();
        assert!(sieve.markdown.starts_with(SIEVE_HEADER_V1));
        assert!(sieve.markdown.contains("[ACOUSTIC_ALERTS]"));
        assert!(sieve.estimated_tokens <= SIEVE_MAX_TOKENS_CAP);
        assert_eq!(
            sieve.estimated_tokens,
            estimate_sieve_tokens(&sieve.markdown)
        );
        durations_us.push(elapsed_us);
    }
    durations_us.sort_unstable();
    let median_us = durations_us[durations_us.len() / 2];
    assert!(
        median_us < 5_000,
        "32-track sieve with [ACOUSTIC_ALERTS] median latency {median_us}us exceeded 5000us"
    );

    // Execute a CrewRouter turn -> prompt MUST auto-inject [ACOUSTIC_ALERTS] within <= 400 tokens.
    let t1 = backend.allocate_turn_id();
    let _ = router
        .execute_turn(
            t1,
            CrewChatRequest::new("@mixer Inspect clipping and masking", None).unwrap(),
        )
        .await
        .expect("router turn with cached alerts");
    {
        let prompts = captured.lock().expect("lock prompts");
        let (role, prompt_text) = prompts.last().expect("captured turn 1");
        assert_eq!(*role, CrewRole::Mixer);
        let (sieve_md, _) = prompt_text
            .split_once("\n\n")
            .expect("sieve header separated from instruction");
        assert!(
            sieve_md.contains("[ACOUSTIC_ALERTS]"),
            "CrewRouter must auto-inject [ACOUSTIC_ALERTS], got:\n{sieve_md}"
        );
        assert!(sieve_md.contains("master_clipping"));
        assert!(sieve_md.contains("low_end_masking"));
        assert!(
            estimate_sieve_tokens(sieve_md) <= SIEVE_MAX_TOKENS_CAP,
            "injected sieve exceeded 400 tokens"
        );
    }

    // 2. Clean re-bounce overwrites cached alerts with empty Vec -> CrewRouter stops injecting.
    let rev_now = backend.snapshot().revision_id;
    let clean_update = PreviewAcousticUpdate {
        integrated_lufs: Some(-14.0),
        true_peak_dbtp: Some(-1.5),
        clipped_samples: 0,
        ..PreviewAcousticUpdate::default()
    };
    let clean_applied = backend
        .record_acoustic_analysis_result(rev_now, Some(clean_update), Vec::new())
        .expect("record clean re-bounce");
    assert!(clean_applied);
    assert!(backend.latest_acoustic_alerts().is_empty());

    let t2 = backend.allocate_turn_id();
    let _ = router
        .execute_turn(
            t2,
            CrewChatRequest::new("@mixer Check clean mix", None).unwrap(),
        )
        .await
        .expect("router turn after clean re-bounce");
    {
        let prompts = captured.lock().expect("lock prompts");
        let (_, prompt_text) = prompts.last().expect("captured turn 2");
        assert!(
            !prompt_text.contains("[ACOUSTIC_ALERTS]"),
            "clean re-bounce must stop [ACOUSTIC_ALERTS] injection"
        );
    }

    // 3. RevertPreview clears cached alerts -> CrewRouter stops injecting.
    let rev_for_revert = backend.snapshot().revision_id;
    assert!(
        backend
            .record_acoustic_analysis_result(rev_for_revert, None, sample_alerts.clone())
            .expect("re-cache alerts")
    );
    assert!(!backend.latest_acoustic_alerts().is_empty());
    backend
        .send_command(ProjectCommand::RevertPreview)
        .expect("RevertPreview");
    assert!(backend.latest_acoustic_alerts().is_empty());

    let t3 = backend.allocate_turn_id();
    let _ = router
        .execute_turn(
            t3,
            CrewChatRequest::new("@mixer Post revert check", None).unwrap(),
        )
        .await
        .expect("router turn after RevertPreview");
    {
        let prompts = captured.lock().expect("lock prompts");
        let (_, prompt_text) = prompts.last().expect("captured turn 3");
        assert!(
            !prompt_text.contains("[ACOUSTIC_ALERTS]"),
            "RevertPreview must stop [ACOUSTIC_ALERTS] injection"
        );
    }

    // 4. AcceptPreview clears cached alerts -> CrewRouter stops injecting.
    start_preview(&backend);
    let rev_for_accept = backend.snapshot().revision_id;
    assert!(
        backend
            .record_acoustic_analysis_result(rev_for_accept, None, sample_alerts)
            .expect("cache alerts before accept")
    );
    assert!(!backend.latest_acoustic_alerts().is_empty());
    backend
        .send_command(ProjectCommand::AcceptPreview)
        .expect("AcceptPreview");
    assert!(backend.latest_acoustic_alerts().is_empty());

    let t4 = backend.allocate_turn_id();
    let _ = router
        .execute_turn(
            t4,
            CrewChatRequest::new("@mixer Post accept check", None).unwrap(),
        )
        .await
        .expect("router turn after AcceptPreview");
    {
        let prompts = captured.lock().expect("lock prompts");
        let (_, prompt_text) = prompts.last().expect("captured turn 4");
        assert!(
            !prompt_text.contains("[ACOUSTIC_ALERTS]"),
            "AcceptPreview must stop [ACOUSTIC_ALERTS] injection"
        );
    }

    pool.shutdown_all().await.expect("clean pool shutdown");
    let _ = std::fs::remove_dir_all(&proj_dir);
}

#[tokio::test]
async fn closed_loop_mixer_agent_remediates_clipping_and_low_end_masking_and_clears_alerts() {
    let proj_dir = temp_project_dir("mixer-closed-loop");
    // Base A: clean moderate mix (-10 dB each, trk_sub_b HPF @ 130 Hz).
    let base_state = build_two_track_low_end_session(
        "trk_sub_a",
        "Sub Bass A",
        "trk_sub_b",
        "Sub Bass B",
        -10.0,
        -10.0,
        Some(130.0),
    );
    let session = open_saved_backend_with_state(&proj_dir, base_state);

    let trk_sub_a = TrackId::new("trk_sub_a").unwrap();
    let trk_sub_b = TrackId::new("trk_sub_b").unwrap();

    // Create a hot & low-end clashing Preview B (+12 dB both tracks, no HPF on trk_sub_b).
    session
        .apply_preview_mutation(CrewRole::Mixer, McpToolId::MixerSetStrips, None, |state| {
            let next = state
                .with_track_gain_db(&trk_sub_a, 12.0)?
                .with_track_gain_db(&trk_sub_b, 12.0)?
                .with_track_hpf_hz(&trk_sub_b, None)?;
            Ok(PreviewMutationPlan {
                next_state: next,
                summary: "Hot clashing preview mix".to_owned(),
                target: ActionPillTarget::new(None, Some(trk_sub_a.clone()), None)?,
                staged_rel_path: None,
                output: (),
            })
        })
        .expect("stage hot clashing preview");

    // Pre-run offline bounce analysis so pending_diff shows clipping/masking and alerts are cached.
    let (active_state, maybe_base, rev, has_preview) = session.preview_and_base_states();
    let initial_outcome = compute_acoustic_comparison_for_states(
        &active_state,
        maybe_base.as_ref(),
        rev,
        has_preview,
        &AnalysisBounceMetricsArgs::new(1, 3, true).unwrap(),
    )
    .expect("initial hot bounce comparison");
    assert!(initial_outcome.report.has_peak_warning());
    assert!(initial_outcome.report.has_low_end_masking());
    assert!(!initial_outcome.sieve_alerts.is_empty());
    assert!(
        session
            .record_acoustic_analysis_result(
                rev,
                Some(initial_outcome.preview_update),
                initial_outcome.sieve_alerts,
            )
            .expect("record initial hot acoustic analysis")
    );
    assert!(!session.latest_acoustic_alerts().is_empty());

    // Boot real StudioCrewBackend backed by mock-acp-agent.
    let harness_cfg = AcpHarnessConfig::for_kind(AcpHarnessKind::AgyAcp)
        .with_command_override(mock_agent_bin(), Vec::new())
        .expect("override mock-acp-agent");
    let crew = StudioCrewBackend::boot(
        Arc::clone(&session),
        StudioCrewConfig::new(harness_cfg).with_mcp_bridge_exe(mock_agent_bin()),
    )
    .await
    .expect("boot StudioCrewBackend");
    let events_rx = crew.subscribe_events();

    // Direct @mixer turn to remediate clipping and low-end masking on bars 1..3.
    let turn_id = crew
        .submit_chat_turn(
            CrewChatRequest::new(
                "@mixer Fix clipping and low-end masking on bars 1..3",
                Some(CrewRole::Mixer),
            )
            .unwrap(),
        )
        .expect("submit @mixer remediation turn");
    let events = wait_for_turn_completed(&events_rx, turn_id, Duration::from_secs(10)).await;

    // Confirm CrewRouter injected [ACOUSTIC_ALERTS] into @mixer's prompt.
    assert!(
        events.iter().any(|ev| matches!(
            ev,
            BackendEvent::CrewTurn(CrewTurnEvent::RoleMessageChunk {
                role: CrewRole::Mixer,
                is_thought: true,
                text,
                ..
            }) if text.contains("[ACOUSTIC_ALERTS]")
        )),
        "expected @mixer thought acknowledging [ACOUSTIC_ALERTS] from sieve"
    );

    // Post-remediation: cached alerts MUST be empty and pending_diff MUST show clean A/B deltas.
    let remaining_alerts = session.latest_acoustic_alerts();
    assert!(
        remaining_alerts.is_empty(),
        "expected @mixer remediation + re-bounce to clear all alerts, remaining: {remaining_alerts:?}"
    );

    let snap = session.snapshot();
    assert!(snap.has_pending_preview);
    let diff = snap
        .pending_diff
        .as_ref()
        .expect("pending_diff present after @mixer closed-loop re-bounce");
    assert!(diff.base_integrated_lufs.is_some());
    assert!(diff.base_true_peak_dbtp.is_some());
    assert!(diff.lufs_delta().is_some());
    assert!(diff.true_peak_delta_dbtp().is_some());
    assert!(
        !diff.has_peak_warning(),
        "post-remediation mix must have zero peak warning, got {diff:?}"
    );
    assert!(
        !diff.has_low_end_masking(),
        "post-remediation mix must have zero low-end masking, got {diff:?}"
    );
    assert_eq!(diff.low_end_masking_count, 0);
    assert!(diff.clipping_tracks.is_empty());
    assert!(diff.masking_tracks.is_empty());

    // Verify trk_sub_b received HPF >= 120 Hz and both strips were trimmed below 0 dB.
    let sub_a = snap.tracks.iter().find(|t| t.id == trk_sub_a).unwrap();
    let sub_b = snap.tracks.iter().find(|t| t.id == trk_sub_b).unwrap();
    assert!(sub_a.gain_db <= -4.5);
    assert!(sub_b.gain_db <= -4.5);
    assert!(
        sub_b.hpf_hz.is_some_and(|hz| hz >= 120.0),
        "expected HPF >= 120 Hz on trk_sub_b, got {:?}",
        sub_b.hpf_hz
    );

    // Follow-up turn must NOT receive [ACOUSTIC_ALERTS].
    let turn_id_2 = crew
        .submit_chat_turn(
            CrewChatRequest::new("@mixer Verify mix bars 1..3", Some(CrewRole::Mixer)).unwrap(),
        )
        .expect("submit follow-up @mixer turn");
    let events_2 = wait_for_turn_completed(&events_rx, turn_id_2, Duration::from_secs(10)).await;
    assert!(
        !events_2.iter().any(|ev| matches!(
            ev,
            BackendEvent::CrewTurn(CrewTurnEvent::RoleMessageChunk {
                role: CrewRole::Mixer,
                is_thought: true,
                text,
                ..
            }) if text.contains("[ACOUSTIC_ALERTS]")
        )),
        "clean mix must not re-inject [ACOUSTIC_ALERTS] on subsequent turn"
    );

    // AcceptPreview commits cleanly and clears pending_diff.
    crew.send_command(ProjectCommand::AcceptPreview)
        .expect("AcceptPreview");
    assert!(!session.snapshot().has_pending_preview);
    assert!(session.snapshot().pending_diff.is_none());
    assert!(session.latest_acoustic_alerts().is_empty());

    crew.shutdown().await.expect("clean crew shutdown");
    let _ = std::fs::remove_dir_all(&proj_dir);
}

#[tokio::test]
async fn closed_loop_mixer_agent_remediates_kick_bass_masking_via_sidechain_routing() {
    let proj_dir = temp_project_dir("mixer-sidechain-loop");
    let base_state = build_two_track_low_end_session(
        "trk_kick",
        "Punchy Kick",
        "trk_bass",
        "Sub Bass",
        -8.0,
        -8.0,
        None,
    );
    let session = open_saved_backend_with_state(&proj_dir, base_state);

    let trk_kick = TrackId::new("trk_kick").unwrap();
    let trk_bass = TrackId::new("trk_bass").unwrap();

    // Stage hot preview without HPF or sidechain so kick & bass clash in 40..=160 Hz.
    session
        .apply_preview_mutation(CrewRole::Mixer, McpToolId::MixerSetStrips, None, |state| {
            let next = state
                .with_track_gain_db(&trk_kick, 6.0)?
                .with_track_gain_db(&trk_bass, 6.0)?;
            Ok(PreviewMutationPlan {
                next_state: next,
                summary: "Hot kick/bass clash".to_owned(),
                target: ActionPillTarget::new(None, Some(trk_bass.clone()), None)?,
                staged_rel_path: None,
                output: (),
            })
        })
        .expect("stage kick/bass clash");

    let harness_cfg = AcpHarnessConfig::for_kind(AcpHarnessKind::AgyAcp)
        .with_command_override(mock_agent_bin(), Vec::new())
        .expect("override mock-acp-agent");
    let crew = StudioCrewBackend::boot(
        Arc::clone(&session),
        StudioCrewConfig::new(harness_cfg).with_mcp_bridge_exe(mock_agent_bin()),
    )
    .await
    .expect("boot StudioCrewBackend");
    let events_rx = crew.subscribe_events();

    let turn_id = crew
        .submit_chat_turn(
            CrewChatRequest::new(
                "@mixer Resolve kick and bass low-end masking with sidechain ducking on bars 1..3",
                Some(CrewRole::Mixer),
            )
            .unwrap(),
        )
        .expect("submit sidechain remediation turn");
    let _ = wait_for_turn_completed(&events_rx, turn_id, Duration::from_secs(10)).await;

    let snap = session.snapshot();
    let bass = snap.tracks.iter().find(|t| t.id == trk_bass).unwrap();
    let sc = bass
        .sidechain
        .as_ref()
        .expect("expected @mixer to configure sidechain ducking on trk_bass");
    assert_eq!(sc.source_track_id, trk_kick);
    assert!(sc.amount_db <= -1.0);

    let diff = snap
        .pending_diff
        .as_ref()
        .expect("pending_diff populated after re-bounce");
    assert!(!diff.has_peak_warning());
    assert!(!diff.has_low_end_masking());
    assert_eq!(diff.low_end_masking_count, 0);
    assert!(session.latest_acoustic_alerts().is_empty());

    crew.shutdown().await.expect("clean crew shutdown");
    let _ = std::fs::remove_dir_all(&proj_dir);
}
