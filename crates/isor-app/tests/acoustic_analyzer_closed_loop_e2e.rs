//! Slice 08 real-backend + headless GPUI closed-loop acoustic analyzer E2E integration test.
//!
//! Boots real headless `AudioEngine`, `SessionBackend`, `StudioCrewBackend` (`mock-acp-agent` +
//! `isor-cli` MCP bridge), and `IsorWorkspace` (`#[gpui::test]`), verifying:
//! 1. Offline `isor-analysis` bounce (EBU R128 LUFS, 4x polyphase FIR True-Peak, 40-160 Hz FFT
//!    low-end masking) populates `SessionViewSnapshot.pending_diff` (`Δ LUFS`, `Δ dBTP`,
//!    `clipping_tracks`, `masking_tracks`, `low_end_masking_count`) and caches revision-tied
//!    `latest_acoustic_alerts`.
//! 2. `MusicalContextSieve` automatically embeds `[ACOUSTIC_ALERTS]` within `<= 400 tokens` and
//!    `< 5ms`.
//! 3. Zone 4 `MusicalDiffBar` displays `Δ LUFS / Δ dBTP` + peak/masking badges simultaneously
//!    with Zone 3 `MixerConsoleView` per-strip `CLIP` / `LOW-END` and Master `TP!` badges, with
//!    zero 120Hz `cx.notify()` churn from RT telemetry updates.
//! 4. `@mixer` turn remediates strips via MCP (`mixer.set_strips`) and re-runs
//!    `analysis.bounce_metrics` -> acoustic alerts and UI badges clear cleanly -> `AcceptPreview`
//!    commits the remediated mix to disk and clears `pending_diff` -> `RevertPreview` rolls back a
//!    subsequent hot preview cleanly -> clean shutdown leaves zero orphan subprocesses (`ESRCH`).

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use gpui::{
    Bounds, Entity, Modifiers, Pixels, Point, TestAppContext, VisualTestContext, point, px, size,
};
use isor_core::{DEFAULT_SAMPLE_RATE, TrackId};
use isor_engine::{AudioEngine, DEFAULT_BUFFER_FRAMES};
use isor_harness::{
    ProcessGroupGuard, StudioCrewBackend, StudioCrewConfig,
    build_musical_context_sieve_from_backend, compute_acoustic_comparison_for_states,
};
use isor_mixer_ui::{
    MIXER_CONSOLE_ROOT_SELECTOR, MIXER_MASTER_CLIP_BADGE_SELECTOR, MIXER_MASTER_STRIP_SELECTOR,
    mixer_clip_badge_selector, mixer_masking_badge_selector, mixer_strip_selector,
};
use isor_protocol::{
    AcpHarnessConfig, AcpHarnessKind, ActionPillTarget, AnalysisBounceMetricsArgs,
    CoreInstrumentKind, CrewChatRequest, CrewRole, CrewTurnEvent, EngineBridge,
    ISOR_SCORE_V1_HEADER, LOW_END_MASKING_MAX_HZ, LOW_END_MASKING_MIN_HZ, McpToolId,
    MusicalSieveQuery, ProjectCommand, RackInstrumentSpec, SIEVE_HEADER_V1, SIEVE_MAX_TOKENS_CAP,
    SessionViewSnapshot, StudioBackendHandle, TRUE_PEAK_WARNING_THRESHOLD_DBTP, TrackKind,
    estimate_sieve_tokens,
};
use isor_session::{
    PreviewMutationPlan, SessionBackend, SessionState, load_isor_folder, save_isor_folder,
};
use isor_workspace::{
    AB_ACCEPT_BTN_SELECTOR, AB_ACOUSTIC_METRICS_SELECTOR, AB_MASKING_WARNING_BADGE_SELECTOR,
    AB_PEAK_WARNING_BADGE_SELECTOR, AB_REVERT_BTN_SELECTOR, ChatEntry, InspectorTab, IsorWorkspace,
    STICKY_AB_BAR_SELECTOR, ZONE_4_CREW_DOCK_SELECTOR, format_diff_acoustic_metrics,
    format_masking_warning_badge, format_peak_warning_badge,
};

static TEMP_DIR_SEQ: AtomicU64 = AtomicU64::new(1);
static MOCK_ACP_AGENT_BIN: OnceLock<PathBuf> = OnceLock::new();
static ISOR_CLI_BIN: OnceLock<PathBuf> = OnceLock::new();

struct TempIsorProjectDir {
    root: PathBuf,
}

impl TempIsorProjectDir {
    fn new(tag: &str) -> Self {
        let seq = TEMP_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let root = std::env::temp_dir().join(format!("isor_acoustic_e2e_{tag}_{pid}_{seq}"));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("create temporary acoustic E2E root directory");
        Self { root }
    }

    fn project_path(&self, folder_name: &str) -> PathBuf {
        self.root.join(folder_name)
    }
}

impl Drop for TempIsorProjectDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn resolve_workspace_bin(
    cell: &'static OnceLock<PathBuf>,
    pkg: &str,
    bin_name: &str,
) -> &'static Path {
    cell.get_or_init(|| {
        let studio_bin = PathBuf::from(env!("CARGO_BIN_EXE_isor-studio"));
        let profile_dir = studio_bin
            .parent()
            .expect("CARGO_BIN_EXE_isor-studio has parent profile directory");
        let exe_name = format!("{bin_name}{}", std::env::consts::EXE_SUFFIX);
        let candidate = profile_dir.join(&exe_name);
        if candidate.is_file() {
            return candidate;
        }

        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .expect("resolve workspace root from crates/isor-app");
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"));
        let is_release = profile_dir
            .file_name()
            .is_some_and(|dir_name| dir_name == "release");

        let mut build_cmd = Command::new(cargo);
        build_cmd
            .current_dir(workspace_root)
            .args(["build", "-p", pkg, "--bin", bin_name, "--locked"]);
        if is_release {
            build_cmd.arg("--release");
        }
        if let Some(target_dir) = profile_dir.parent() {
            build_cmd.env("CARGO_TARGET_DIR", target_dir);
        }
        let status = build_cmd
            .status()
            .expect("build workspace helper binary for standalone -p isor-app test execution");
        assert!(
            status.success(),
            "cargo build -p {pkg} --bin {bin_name} failed with {status}"
        );
        assert!(
            candidate.is_file(),
            "expected built binary at '{}'",
            candidate.display()
        );
        candidate
    })
    .as_path()
}

fn resolve_mock_acp_agent_bin() -> &'static Path {
    resolve_workspace_bin(&MOCK_ACP_AGENT_BIN, "isor-harness", "mock-acp-agent")
}

fn resolve_isor_cli_bin() -> &'static Path {
    resolve_workspace_bin(&ISOR_CLI_BIN, "isor-cli", "isor-cli")
}

#[cfg(unix)]
const POSIX_ESRCH: i32 = 3;

#[cfg(unix)]
unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

#[cfg(unix)]
fn is_pid_reaped_esrch(pid: u32) -> bool {
    let Ok(raw_pid) = i32::try_from(pid) else {
        return false;
    };
    // SAFETY: signal `0` probes OS process existence without delivering a signal.
    let rc = unsafe { kill(raw_pid, 0) };
    let pid_reaped =
        rc == -1 && std::io::Error::last_os_error().raw_os_error() == Some(POSIX_ESRCH);
    if !pid_reaped {
        return false;
    }
    match ProcessGroupGuard::new(pid) {
        Ok(mut guard) => {
            let group_alive = guard.is_group_alive();
            guard.disarm();
            !group_alive
        }
        Err(_) => false,
    }
}

#[cfg(unix)]
fn wait_for_pid_esrch_blocking(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if is_pid_reaped_esrch(pid) {
            return true;
        }
        if Instant::now() >= deadline {
            return is_pid_reaped_esrch(pid);
        }
        std::thread::sleep(Duration::from_millis(15));
    }
}

fn center_of(bounds: Bounds<Pixels>) -> Point<Pixels> {
    point(
        bounds.origin.x + bounds.size.width * 0.5,
        bounds.origin.y + bounds.size.height * 0.5,
    )
}

fn click_selector(vcx: &mut VisualTestContext, selector: &'static str) {
    let bounds = vcx.debug_bounds(selector).unwrap_or_else(|| {
        panic!("expected debug selector `{selector}` in headless IsorWorkspace")
    });
    vcx.simulate_click(center_of(bounds), Modifiers::none());
    vcx.run_until_parked();
}

fn pump_workspace_until<F>(
    vcx: &mut VisualTestContext,
    timeout: Duration,
    description: &str,
    mut predicate: F,
) where
    F: FnMut(&mut VisualTestContext) -> bool,
{
    let deadline = Instant::now() + timeout;
    loop {
        vcx.run_until_parked();
        if predicate(vcx) {
            vcx.run_until_parked();
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out after {timeout:?} waiting for: {description}"
        );
        std::thread::sleep(Duration::from_millis(12));
    }
}

fn step_rt_processor_blocks(processor: &mut isor_engine::RtProcessor, block_count: usize) -> f32 {
    let frames_per_block = DEFAULT_BUFFER_FRAMES as usize;
    let mut interleaved = vec![0.0_f32; frames_per_block * 2];
    let mut max_peak = 0.0_f32;
    for _ in 0..block_count {
        interleaved.fill(0.0);
        processor.process_interleaved_f32(&mut interleaved, 2);
        for &sample in &interleaved {
            assert!(
                sample.is_finite(),
                "non-finite RT sample rendered: {sample}"
            );
            max_peak = max_peak.max(sample.abs());
        }
    }
    max_peak
}

/// Builds a clean 3-track baseline `.isor` session:
/// - `trk_sub_a` & `trk_sub_b` play F2 (~87 Hz, squarely inside 40..=160 Hz), with `trk_sub_b`
///   cleanly high-passed at 130 Hz and both moderated at `-10 dB` (zero clipping, zero masking).
/// - `trk_keys` is a clean control strip (`-12 dB`, HPF 140 Hz) to verify badges target only
///   flagged tracks.
fn build_clean_three_track_base_session() -> SessionState {
    let trk_sub_a = TrackId::new("trk_sub_a").expect("trk_sub_a");
    let trk_sub_b = TrackId::new("trk_sub_b").expect("trk_sub_b");
    let trk_keys = TrackId::new("trk_keys").expect("trk_keys");

    let mut state = SessionState::default()
        .with_master_limiter_ceiling_dbtp(0.0)
        .expect("set master ceiling 0.0 dBTP");
    state = state
        .with_added_track(
            trk_sub_a.clone(),
            "Sub Bass A",
            TrackKind::Midi,
            Some("C1..C3"),
        )
        .expect("add trk_sub_a");
    state = state
        .with_added_track(
            trk_sub_b.clone(),
            "Sub Bass B",
            TrackKind::Midi,
            Some("C1..C3"),
        )
        .expect("add trk_sub_b");
    state = state
        .with_added_track(
            trk_keys.clone(),
            "Clean Keys",
            TrackKind::Midi,
            Some("C3..C6"),
        )
        .expect("add trk_keys");

    for (tid, gain_db, hpf_hz) in [
        (&trk_sub_a, -10.0_f32, None),
        (&trk_sub_b, -10.0_f32, Some(130.0_f32)),
    ] {
        state = state
            .with_rack_instrument(tid, RackInstrumentSpec::core(CoreInstrumentKind::Poly))
            .expect("attach Poly synth");
        let dsl = format!(
            "{ISOR_SCORE_V1_HEADER}\n[clip \"clip_{tid}\" bars=1..3]\n1.1 : [F2] * 4.0 @120\n2.1 : [F2] * 4.0 @120"
        );
        state = state
            .with_track_score_dsl(tid, &dsl)
            .expect("compile F2 bass score");
        state = state
            .with_track_gain_db(tid, gain_db)
            .expect("set sub gain");
        state = state.with_track_hpf_hz(tid, hpf_hz).expect("set sub hpf");
    }

    state = state
        .with_rack_instrument(
            &trk_keys,
            RackInstrumentSpec::core(CoreInstrumentKind::Keys),
        )
        .expect("attach Keys instrument");
    let keys_dsl = format!(
        "{ISOR_SCORE_V1_HEADER}\n[clip \"clip_trk_keys\" bars=1..3]\n1.1 : [C5] * 2.0 @72\n2.1 : [G5] * 2.0 @72"
    );
    state = state
        .with_track_score_dsl(&trk_keys, &keys_dsl)
        .expect("compile keys score");
    state = state
        .with_track_gain_db(&trk_keys, -12.0)
        .expect("set keys gain");
    state = state
        .with_track_hpf_hz(&trk_keys, Some(140.0))
        .expect("set keys hpf");

    state
}

fn assert_fresh_workspace_badges_cleared(
    cx: &mut TestAppContext,
    crew_arc: &Arc<StudioCrewBackend>,
    snapshot: SessionViewSnapshot,
    expect_diff_bar: bool,
) {
    let (_fresh_view, fresh_vcx): (Entity<IsorWorkspace>, &mut VisualTestContext) = cx
        .add_window_view(|window, cx| {
            IsorWorkspace::from_arc(Arc::clone(crew_arc), snapshot, window, cx)
        });
    fresh_vcx.simulate_resize(size(px(1440.0), px(900.0)));
    fresh_vcx.run_until_parked();

    click_selector(fresh_vcx, "tab-mixer");

    assert!(
        fresh_vcx
            .debug_bounds(MIXER_CONSOLE_ROOT_SELECTOR)
            .is_some()
    );
    assert!(fresh_vcx.debug_bounds(ZONE_4_CREW_DOCK_SELECTOR).is_some());
    assert_eq!(
        fresh_vcx.debug_bounds(STICKY_AB_BAR_SELECTOR).is_some(),
        expect_diff_bar,
        "unexpected sticky A/B diff bar mount state (expected {expect_diff_bar})"
    );
    assert_eq!(
        fresh_vcx
            .debug_bounds(AB_ACOUSTIC_METRICS_SELECTOR)
            .is_some(),
        expect_diff_bar,
        "unexpected A/B acoustic metrics mount state (expected {expect_diff_bar})"
    );
    assert!(
        fresh_vcx
            .debug_bounds(AB_PEAK_WARNING_BADGE_SELECTOR)
            .is_none(),
        "Zone 4 peak warning badge must be unmounted"
    );
    assert!(
        fresh_vcx
            .debug_bounds(AB_MASKING_WARNING_BADGE_SELECTOR)
            .is_none(),
        "Zone 4 low-end masking badge must be unmounted"
    );
    for idx in 0..3 {
        let clip_sel = mixer_clip_badge_selector(idx).expect("strip clip selector");
        let mask_sel = mixer_masking_badge_selector(idx).expect("strip mask selector");
        assert!(
            fresh_vcx.debug_bounds(clip_sel).is_none(),
            "Zone 3 strip {idx} CLIP badge must be unmounted"
        );
        assert!(
            fresh_vcx.debug_bounds(mask_sel).is_none(),
            "Zone 3 strip {idx} LOW-END badge must be unmounted"
        );
    }
    assert!(
        fresh_vcx
            .debug_bounds(MIXER_MASTER_CLIP_BADGE_SELECTOR)
            .is_none(),
        "Zone 3 master TP! badge must be unmounted"
    );
}

#[gpui::test]
fn acoustic_analyzer_closed_loop_real_backend_mixer_remediation_and_gpui_badges_e2e(
    cx: &mut TestAppContext,
) {
    let mock_agent_exe = resolve_mock_acp_agent_bin().to_path_buf();
    let isor_cli_exe = resolve_isor_cli_bin().to_path_buf();
    assert!(mock_agent_exe.is_absolute() && mock_agent_exe.is_file());
    assert!(isor_cli_exe.is_absolute() && isor_cli_exe.is_file());

    let temp = TempIsorProjectDir::new("closed_loop");
    let project_dir = temp.project_path("closed_loop_mix.isor");

    // 1. Save clean 3-track Base A project on disk and boot real headless AudioEngine +
    //    SessionBackend + StudioCrewBackend.
    let base_state = build_clean_three_track_base_session();
    save_isor_folder(&project_dir, &base_state).expect("save baseline .isor project");

    let (engine, mut rt_processor) =
        AudioEngine::start_offline_pair(DEFAULT_SAMPLE_RATE).expect("start offline AudioEngine");
    let engine = Arc::new(engine);
    let session = Arc::new(
        SessionBackend::open_with_engine_bridge(
            &project_dir,
            Arc::clone(&engine) as Arc<dyn EngineBridge>,
        )
        .expect("open .isor project in SessionBackend"),
    );

    let tokio_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("start Tokio runtime for StudioCrewBackend");

    let harness_cfg = AcpHarnessConfig::for_kind(AcpHarnessKind::AgyAcp)
        .with_command_override(&mock_agent_exe, Vec::new())
        .expect("configure mock-acp-agent override")
        .with_shutdown_grace_ms(250)
        .expect("250ms shutdown grace");

    let crew = tokio_rt
        .block_on(StudioCrewBackend::boot(
            Arc::clone(&session),
            StudioCrewConfig::new(harness_cfg)
                .with_mcp_bridge_exe(&isor_cli_exe)
                .with_warm_producer_on_boot(false),
        ))
        .expect("boot StudioCrewBackend");

    let crew_arc = Arc::new(crew.clone());
    let initial_snapshot = session.snapshot();

    // 2. Mount headless IsorWorkspace with Zone 3 Mixer Console + Zone 4 Crew Dock open.
    let (view, vcx): (Entity<IsorWorkspace>, &mut VisualTestContext) =
        cx.add_window_view(|window, cx| {
            IsorWorkspace::from_arc(Arc::clone(&crew_arc), initial_snapshot, window, cx)
        });
    vcx.simulate_resize(size(px(1440.0), px(900.0)));
    vcx.run_until_parked();

    click_selector(vcx, "tab-mixer");
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.active_inspector_tab()),
        InspectorTab::Mixer
    );
    assert!(view.read_with(vcx, |ws, _| ws.is_bottom_drawer_open()));
    assert!(view.read_with(vcx, |ws, _| ws.is_crew_dock_open()));

    let clip_0 = mixer_clip_badge_selector(0).expect("strip 0 clip selector");
    let clip_1 = mixer_clip_badge_selector(1).expect("strip 1 clip selector");
    let clip_2 = mixer_clip_badge_selector(2).expect("strip 2 clip selector");
    let mask_0 = mixer_masking_badge_selector(0).expect("strip 0 mask selector");
    let mask_1 = mixer_masking_badge_selector(1).expect("strip 1 mask selector");
    let mask_2 = mixer_masking_badge_selector(2).expect("strip 2 mask selector");

    // Baseline clean verification: Mixer strips mounted, zero acoustic warning badges anywhere.
    assert!(vcx.debug_bounds(MIXER_CONSOLE_ROOT_SELECTOR).is_some());
    assert!(
        vcx.debug_bounds(mixer_strip_selector(0).expect("strip 0"))
            .is_some()
    );
    assert!(
        vcx.debug_bounds(mixer_strip_selector(1).expect("strip 1"))
            .is_some()
    );
    assert!(
        vcx.debug_bounds(mixer_strip_selector(2).expect("strip 2"))
            .is_some()
    );
    assert!(vcx.debug_bounds(MIXER_MASTER_STRIP_SELECTOR).is_some());
    assert!(vcx.debug_bounds(ZONE_4_CREW_DOCK_SELECTOR).is_some());
    assert!(vcx.debug_bounds(STICKY_AB_BAR_SELECTOR).is_none());
    assert!(vcx.debug_bounds(AB_PEAK_WARNING_BADGE_SELECTOR).is_none());
    assert!(
        vcx.debug_bounds(AB_MASKING_WARNING_BADGE_SELECTOR)
            .is_none()
    );
    assert!(vcx.debug_bounds(clip_0).is_none());
    assert!(vcx.debug_bounds(clip_1).is_none());
    assert!(vcx.debug_bounds(clip_2).is_none());
    assert!(vcx.debug_bounds(mask_0).is_none());
    assert!(vcx.debug_bounds(mask_1).is_none());
    assert!(vcx.debug_bounds(mask_2).is_none());
    assert!(vcx.debug_bounds(MIXER_MASTER_CLIP_BADGE_SELECTOR).is_none());

    let trk_sub_a = TrackId::new("trk_sub_a").expect("trk_sub_a");
    let trk_sub_b = TrackId::new("trk_sub_b").expect("trk_sub_b");
    let trk_keys = TrackId::new("trk_keys").expect("trk_keys");

    // =========================================================================
    // PHASE 1: Stage hot + low-end clashing Preview B -> offline isor-analysis bounce
    // =========================================================================
    session
        .apply_preview_mutation(CrewRole::Mixer, McpToolId::MixerSetStrips, None, |state| {
            let next = state
                .with_track_gain_db(&trk_sub_a, 12.0)?
                .with_track_gain_db(&trk_sub_b, 12.0)?
                .with_track_hpf_hz(&trk_sub_b, None)?;
            Ok(PreviewMutationPlan {
                next_state: next,
                summary: "Hot clashing bass preview".to_owned(),
                target: ActionPillTarget::new(None, Some(trk_sub_a.clone()), None)?,
                staged_rel_path: None,
                output: (),
            })
        })
        .expect("stage hot clashing preview");

    // Enable real-time transport playback BEFORE recording the offline bounce analysis so we can
    // step `RtProcessor` while the hot/masked badges are mounted without advancing `revision_id`
    // (which intentionally invalidates revision-tied `latest_acoustic_alerts` before `@mixer` runs).
    session
        .send_command(ProjectCommand::SetPlaying(true))
        .expect("start playback on headless engine");
    vcx.run_until_parked();

    let (active_state, maybe_base, rev, has_preview) = session.preview_and_base_states();
    assert!(has_preview);
    assert!(maybe_base.is_some());

    let initial_outcome = compute_acoustic_comparison_for_states(
        &active_state,
        maybe_base.as_ref(),
        rev,
        has_preview,
        &AnalysisBounceMetricsArgs::new(1, 3, true).expect("bounce args"),
    )
    .expect("offline isor-analysis comparison bounce");

    assert!(
        initial_outcome.report.has_peak_warning(),
        "hot preview must exceed True-Peak warning threshold, got {:?}",
        initial_outcome.report
    );
    assert!(
        initial_outcome.report.true_peak_dbtp > TRUE_PEAK_WARNING_THRESHOLD_DBTP,
        "expected true_peak_dbtp > {TRUE_PEAK_WARNING_THRESHOLD_DBTP}, got {}",
        initial_outcome.report.true_peak_dbtp
    );
    assert!(
        initial_outcome.report.has_low_end_masking(),
        "overlapping F2 sub tracks must trigger 40-160 Hz FFT low-end masking"
    );
    let clash_hz = initial_outcome.report.low_end_masking_pairs[0]
        .peak_clash_hz
        .expect("FFT masking must report peak_clash_hz");
    assert!(
        (LOW_END_MASKING_MIN_HZ as f32..=LOW_END_MASKING_MAX_HZ as f32).contains(&clash_hz),
        "peak_clash_hz {clash_hz} must lie within 40..=160 Hz"
    );
    assert!(initial_outcome.base_report.is_some());
    assert!(
        !initial_outcome.sieve_alerts.is_empty(),
        "hot + masked bounce must produce prioritized SieveAcousticAlert entries"
    );

    let recorded = session
        .record_acoustic_analysis_result(
            rev,
            Some(initial_outcome.preview_update),
            initial_outcome.sieve_alerts,
        )
        .expect("record initial acoustic analysis on SessionBackend");
    assert!(recorded);

    // =========================================================================
    // PHASE 2: MusicalContextSieve auto-embeds [ACOUSTIC_ALERTS] (<= 400 tokens, < 5ms)
    // =========================================================================
    let cached_alerts = session.latest_acoustic_alerts();
    assert!(
        !cached_alerts.is_empty(),
        "expected revision-tied cached acoustic alerts"
    );
    let sieve_query = MusicalSieveQuery::new(None, Vec::new(), cached_alerts, SIEVE_MAX_TOKENS_CAP)
        .expect("valid sieve query");
    let mut sieve_durations_us = Vec::with_capacity(15);
    for _ in 0..15 {
        let t0 = Instant::now();
        let sieve = build_musical_context_sieve_from_backend(&session, &sieve_query)
            .expect("build musical context sieve");
        let elapsed_us = t0.elapsed().as_micros();
        assert!(sieve.markdown.starts_with(SIEVE_HEADER_V1));
        assert!(sieve.markdown.contains("[ACOUSTIC_ALERTS]"));
        assert!(sieve.estimated_tokens <= SIEVE_MAX_TOKENS_CAP);
        assert_eq!(
            sieve.estimated_tokens,
            estimate_sieve_tokens(&sieve.markdown)
        );
        sieve_durations_us.push(elapsed_us);
    }
    sieve_durations_us.sort_unstable();
    let median_us = sieve_durations_us[sieve_durations_us.len() / 2];
    assert!(
        median_us < 5_000,
        "MusicalContextSieve median latency {median_us}us exceeded 5000us budget"
    );

    // =========================================================================
    // PHASE 3: Verify Zone 4 Sticky A/B Diff Bar + Zone 3 Mixer Strip Badges simultaneously
    // =========================================================================
    let view_for_hot = view.clone();
    pump_workspace_until(
        vcx,
        Duration::from_secs(5),
        "Zone 3 and Zone 4 hot/masked acoustic diff snapshot",
        |vcx| {
            view_for_hot.read_with(vcx, |ws, _| {
                let d = ws.diff_bar_state();
                ws.has_sticky_ab_bar()
                    && d.has_peak_warning
                    && d.has_low_end_masking_warning
                    && d.lufs_delta.is_some()
                    && d.true_peak_delta_dbtp.is_some()
            })
        },
    );

    let hot_diff = view.read_with(vcx, |ws, _| ws.diff_bar_state());
    assert!(hot_diff.visible);
    assert!(hot_diff.has_peak_warning);
    assert!(hot_diff.has_low_end_masking_warning);
    assert!(hot_diff.low_end_masking_count >= 1);
    assert!(hot_diff.lufs_delta.is_some_and(|d| d > 6.0));
    assert!(hot_diff.true_peak_delta_dbtp.is_some_and(|d| d > 6.0));
    assert!(hot_diff.clipping_tracks.contains(&trk_sub_a));
    assert!(hot_diff.clipping_tracks.contains(&trk_sub_b));
    assert!(!hot_diff.clipping_tracks.contains(&trk_keys));
    assert!(hot_diff.masking_tracks.contains(&trk_sub_a));
    assert!(hot_diff.masking_tracks.contains(&trk_sub_b));
    assert!(!hot_diff.masking_tracks.contains(&trk_keys));

    let metrics_text = format_diff_acoustic_metrics(&hot_diff);
    assert!(
        metrics_text.contains("LU)") && metrics_text.contains("dB)"),
        "expected inline A/B Δ LUFS / Δ dBTP formatting, got `{metrics_text}`"
    );
    assert!(
        format_peak_warning_badge(&hot_diff).is_some(),
        "expected peak warning badge text"
    );
    assert!(
        format_masking_warning_badge(&hot_diff)
            .is_some_and(|s| s.contains("LOW-END MASKING (40-160Hz)")),
        "expected low-end masking badge text"
    );

    // Zone 4 diff bar + peak & masking warning badges mounted.
    assert!(vcx.debug_bounds(STICKY_AB_BAR_SELECTOR).is_some());
    assert!(vcx.debug_bounds(AB_ACOUSTIC_METRICS_SELECTOR).is_some());
    assert!(vcx.debug_bounds(AB_PEAK_WARNING_BADGE_SELECTOR).is_some());
    assert!(
        vcx.debug_bounds(AB_MASKING_WARNING_BADGE_SELECTOR)
            .is_some()
    );

    // Zone 3 Mixer Console per-strip CLIP/LOW-END badges ONLY on flagged strips (0, 1) + Master TP!.
    assert!(vcx.debug_bounds(clip_0).is_some());
    assert!(vcx.debug_bounds(mask_0).is_some());
    assert!(vcx.debug_bounds(clip_1).is_some());
    assert!(vcx.debug_bounds(mask_1).is_some());
    assert!(vcx.debug_bounds(clip_2).is_none());
    assert!(vcx.debug_bounds(mask_2).is_none());
    assert!(vcx.debug_bounds(MIXER_MASTER_CLIP_BADGE_SELECTOR).is_some());

    // Step real headless AudioEngine RT processor while acoustic warning badges are mounted and
    // confirm 120Hz telemetry updates produce zero cx.notify() churn on IsorWorkspace.
    let renders_before_rt = view.read_with(vcx, |ws, _| ws.render_count());
    let rt_peak = step_rt_processor_blocks(&mut rt_processor, 24);
    assert!(rt_peak > 0.01, "expected audible RT output, got {rt_peak}");
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.render_count()),
        renders_before_rt,
        "120Hz RT telemetry atomics must never emit cx.notify() churn on IsorWorkspace"
    );

    // =========================================================================
    // PHASE 4: Closed-Loop `@mixer` Remediation Turn via ACP + MCP -> Alerts & Badges Clear
    // =========================================================================
    let mut all_spawned_pids = BTreeSet::new();
    vcx.update(|_, app| {
        view.update(app, |ws, cx| {
            let req = CrewChatRequest::new(
                "@mixer Fix clipping and low-end masking on bars 1..3",
                Some(CrewRole::Mixer),
            )
            .expect("valid @mixer remediation request");
            ws.submit_chat_request(req, cx);
        });
    });

    let view_for_remediation = view.clone();
    pump_workspace_until(
        vcx,
        Duration::from_secs(15),
        "@mixer closed-loop remediation turn completion and clean acoustic diff",
        |vcx| {
            view_for_remediation.read_with(vcx, |ws, _| {
                let d = ws.diff_bar_state();
                let saw_summary = ws.chat_log().iter().any(|entry| {
                    matches!(
                        entry,
                        ChatEntry::CrewTurnSummary {
                            has_pending_preview: true,
                            ..
                        }
                    )
                });
                ws.active_crew_turn_id().is_none()
                    && saw_summary
                    && ws.has_sticky_ab_bar()
                    && !d.has_peak_warning
                    && !d.has_low_end_masking_warning
                    && d.lufs_delta.is_some()
                    && d.true_peak_delta_dbtp.is_some()
            })
        },
    );

    for (_, pid) in crew.active_pids() {
        all_spawned_pids.insert(pid);
    }
    assert!(
        !all_spawned_pids.is_empty(),
        "expected @mixer ACP subprocess spawned during closed-loop turn"
    );

    // Confirm CrewRouter automatically injected [ACOUSTIC_ALERTS] into @mixer's prompt.
    let turn_events = session.recorded_crew_turn_events();
    assert!(
        turn_events.iter().any(|ev| matches!(
            ev,
            CrewTurnEvent::RoleMessageChunk {
                role: CrewRole::Mixer,
                is_thought: true,
                text,
                ..
            } if text.contains("[ACOUSTIC_ALERTS]")
        )),
        "expected @mixer thought acknowledging auto-injected [ACOUSTIC_ALERTS]"
    );

    // Confirm backend alerts cleared and remediated strip parameters applied.
    assert!(
        session.latest_acoustic_alerts().is_empty(),
        "post-remediation cached acoustic alerts must be empty"
    );
    let remediated_snap = view.read_with(vcx, |ws, _| ws.snapshot().clone());
    assert!(remediated_snap.has_pending_preview);
    let remediated_diff = view.read_with(vcx, |ws, _| ws.diff_bar_state());
    assert!(remediated_diff.visible);
    assert!(!remediated_diff.has_peak_warning);
    assert!(!remediated_diff.has_low_end_masking_warning);
    assert_eq!(remediated_diff.low_end_masking_count, 0);
    assert!(remediated_diff.clipping_tracks.is_empty());
    assert!(remediated_diff.masking_tracks.is_empty());
    assert!(remediated_diff.lufs_delta.is_some());
    assert!(remediated_diff.true_peak_delta_dbtp.is_some());
    assert_eq!(format_peak_warning_badge(&remediated_diff), None);
    assert_eq!(format_masking_warning_badge(&remediated_diff), None);

    let sub_a = remediated_snap
        .tracks
        .iter()
        .find(|t| t.id == trk_sub_a)
        .expect("trk_sub_a present");
    let sub_b = remediated_snap
        .tracks
        .iter()
        .find(|t| t.id == trk_sub_b)
        .expect("trk_sub_b present");
    assert!(
        sub_a.gain_db <= -4.5,
        "expected sub_a gain trimmed, got {}",
        sub_a.gain_db
    );
    assert!(
        sub_b.gain_db <= -4.5,
        "expected sub_b gain trimmed, got {}",
        sub_b.gain_db
    );
    assert!(
        sub_b.hpf_hz.is_some_and(|hz| hz >= 120.0),
        "expected HPF >= 120 Hz on trk_sub_b, got {:?}",
        sub_b.hpf_hz
    );

    // Retain remediated snapshot to verify on a fresh window after live window interactions end.

    // =========================================================================
    // PHASE 5: Click [Accept] -> Commits Remediated Mix to Disk & Resets pending_diff
    // =========================================================================
    click_selector(vcx, AB_ACCEPT_BTN_SELECTOR);
    let view_for_accept = view.clone();
    pump_workspace_until(
        vcx,
        Duration::from_secs(5),
        "AcceptPreview clearing pending_diff and Sticky A/B Diff Bar",
        |vcx| {
            view_for_accept.read_with(vcx, |ws, _| {
                !ws.has_sticky_ab_bar() && ws.snapshot().pending_diff.is_none()
            })
        },
    );

    assert!(!session.snapshot().has_pending_preview);
    assert!(session.snapshot().pending_diff.is_none());
    assert!(session.latest_acoustic_alerts().is_empty());

    let accepted_snap = view.read_with(vcx, |ws, _| ws.snapshot().clone());

    // Verify committed .isor/ project on disk persisted @mixer's remediated gains & HPF.
    let reloaded = load_isor_folder(&project_dir, DEFAULT_SAMPLE_RATE)
        .expect("reload committed .isor folder from disk");
    let disk_sub_b = reloaded
        .tracks()
        .iter()
        .find(|t| t.id == trk_sub_b)
        .expect("trk_sub_b on disk");
    assert!(disk_sub_b.gain_db <= -4.5);
    assert!(disk_sub_b.hpf_hz.is_some_and(|hz| hz >= 120.0));

    // =========================================================================
    // PHASE 6: Second Hot Preview + Click [Revert] -> Clean Rollback & Zero Badges/Alerts
    // =========================================================================
    session
        .apply_preview_mutation(CrewRole::Mixer, McpToolId::MixerSetStrips, None, |state| {
            let next = state
                .with_track_gain_db(&trk_sub_a, 12.0)?
                .with_track_gain_db(&trk_sub_b, 12.0)?
                .with_track_hpf_hz(&trk_sub_b, None)?;
            Ok(PreviewMutationPlan {
                next_state: next,
                summary: "Second hot preview to revert".to_owned(),
                target: ActionPillTarget::new(None, Some(trk_sub_a.clone()), None)?,
                staged_rel_path: None,
                output: (),
            })
        })
        .expect("stage second hot preview");
    let (active2, base2, rev2, has_prev2) = session.preview_and_base_states();
    let hot2 = compute_acoustic_comparison_for_states(
        &active2,
        base2.as_ref(),
        rev2,
        has_prev2,
        &AnalysisBounceMetricsArgs::new(1, 3, true).expect("bounce args 2"),
    )
    .expect("second hot bounce");
    assert!(
        session
            .record_acoustic_analysis_result(rev2, Some(hot2.preview_update), hot2.sieve_alerts)
            .expect("record second hot analysis")
    );
    assert!(!session.latest_acoustic_alerts().is_empty());

    let view_for_hot2 = view.clone();
    pump_workspace_until(
        vcx,
        Duration::from_secs(5),
        "second hot preview showing warnings before revert",
        |vcx| {
            view_for_hot2.read_with(vcx, |ws, _| {
                let d = ws.diff_bar_state();
                ws.has_sticky_ab_bar() && d.has_peak_warning && d.has_low_end_masking_warning
            })
        },
    );

    click_selector(vcx, AB_REVERT_BTN_SELECTOR);
    let view_for_revert = view.clone();
    pump_workspace_until(
        vcx,
        Duration::from_secs(5),
        "RevertPreview clearing pending_diff and warnings",
        |vcx| {
            view_for_revert.read_with(vcx, |ws, _| {
                !ws.has_sticky_ab_bar() && ws.snapshot().pending_diff.is_none()
            })
        },
    );

    assert!(!session.snapshot().has_pending_preview);
    assert!(session.snapshot().pending_diff.is_none());
    assert!(session.latest_acoustic_alerts().is_empty());
    let reverted_snap = view.read_with(vcx, |ws, _| ws.snapshot().clone());

    // Confirm on fresh GPUI windows (free of gpui 0.2.2's retained Frame::debug_bounds map) that
    // remediated, post-Accept, and post-Revert snapshots unmount every Zone 3 & Zone 4 warning badge.
    assert_fresh_workspace_badges_cleared(cx, &crew_arc, remediated_snap, true);
    assert_fresh_workspace_badges_cleared(cx, &crew_arc, accepted_snap, false);
    assert_fresh_workspace_badges_cleared(cx, &crew_arc, reverted_snap, false);

    // =========================================================================
    // PHASE 7: Clean Shutdown & Zero Orphan Subprocesses (`ESRCH`)
    // =========================================================================
    session
        .send_command(ProjectCommand::SetPlaying(false))
        .expect("stop playback before shutdown");
    tokio_rt
        .block_on(crew.shutdown())
        .expect("clean StudioCrewBackend shutdown");

    #[cfg(unix)]
    for pid in all_spawned_pids {
        assert!(
            wait_for_pid_esrch_blocking(pid, Duration::from_secs(3)),
            "ACP subprocess PID {pid} survived shutdown (orphan leak)"
        );
    }
}
