//! End-to-end Slice 04 integration verification across `isor-session`, `isor-engine`,
//! `isor-mixer-ui`, `isor-workspace`, and the `isor-studio` binary (`--verify-boot`).
//!
//! Runs 100% headlessly (`force_headless: true` + `TestAppContext` / `VisualTestContext`)
//! without opening any macOS desktop windows (`AGENTS.md` §2.3 & §3.4).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use gpui::{
    Bounds, Entity, Modifiers, Pixels, Point, TestAppContext, VisualTestContext, point, px, size,
};
use isor_core::{DEFAULT_SAMPLE_RATE, TrackId};
use isor_engine::{AudioEngine, AudioHostMode, EngineConfig, OfflineBounce, RtCommand};
use isor_mixer_ui::{
    MIXER_MASTER_CEILING_DOWN_SELECTOR, fx_bypass_selector, macro_knob_selector,
    mixer_hpf_selector, mixer_mute_selector, mixer_sidechain_selector,
};
use isor_protocol::{
    AbSlot, CoreFxKind, CoreInstrumentKind, EngineBridge, MIXER_TOML_FILE, ProjectCommand,
    RACKS_DIR, RealtimeTelemetryReader, SCORES_DIR, SESSION_TOML_FILE, StereoPeakRms,
    StudioBackendHandle, topological_sidechain_order,
};
use isor_session::{SessionBackend, build_demo_core_rack_session, save_isor_folder};
use isor_workspace::{InspectorTab, IsorWorkspace};

static E2E_TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempProjectDir {
    root: PathBuf,
}

impl TempProjectDir {
    fn new(tag: &str) -> Self {
        let pid = std::process::id();
        let seq = E2E_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("isor_app_core_rack_e2e_{tag}_{pid}_{seq}"));
        if root.exists() {
            let _ = fs::remove_dir_all(&root);
        }
        fs::create_dir_all(&root).expect("create temp e2e directory");
        Self { root }
    }

    fn path(&self, child: &str) -> PathBuf {
        self.root.join(child)
    }
}

impl Drop for TempProjectDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn collect_tree_bytes(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        let mut entries: Vec<_> = fs::read_dir(dir)
            .expect("read_dir")
            .map(|e| e.expect("dir entry"))
            .collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            if path.is_dir() {
                walk(base, &path, out);
            } else if path.is_file() {
                let rel = path
                    .strip_prefix(base)
                    .expect("relative path")
                    .to_string_lossy()
                    .replace('\\', "/");
                out.insert(rel, fs::read(&path).expect("read file bytes"));
            }
        }
    }

    let mut files = BTreeMap::new();
    walk(root, root, &mut files);
    files
}

fn compute_stereo_stats(interleaved: &[f32]) -> (f32, f32, f32, f32) {
    assert_eq!(interleaved.len() % 2, 0);
    let frames = interleaved.len() / 2;
    assert!(frames > 0);
    let mut peak_l = 0.0_f32;
    let mut peak_r = 0.0_f32;
    let mut sum_sq_l = 0.0_f64;
    let mut sum_sq_r = 0.0_f64;
    for &[l, r] in interleaved.as_chunks::<2>().0 {
        assert!(l.is_finite(), "non-finite Left sample detected: {l}");
        assert!(r.is_finite(), "non-finite Right sample detected: {r}");
        peak_l = peak_l.max(l.abs());
        peak_r = peak_r.max(r.abs());
        sum_sq_l += f64::from(l) * f64::from(l);
        sum_sq_r += f64::from(r) * f64::from(r);
    }
    let inv = 1.0 / (frames as f64);
    let rms_l = (sum_sq_l * inv).sqrt() as f32;
    let rms_r = (sum_sq_r * inv).sqrt() as f32;
    (peak_l, peak_r, rms_l, rms_r)
}

fn render_blocks_with_track_peaks(
    snapshot: &isor_protocol::SessionViewSnapshot,
    sample_rate: u32,
    total_frames: usize,
) -> (Vec<f32>, Vec<f32>) {
    let mut playing = snapshot.clone();
    playing.transport.is_playing = true;
    let mut bounce = OfflineBounce::from_snapshots(&playing, None, AbSlot::OriginalA, sample_rate)
        .expect("compile OfflineBounce");
    let track_count = playing.tracks.len();
    let mut max_track_peaks = vec![0.0_f32; track_count];
    let mut track_meters = vec![StereoPeakRms::SILENCE; track_count];
    let mut rendered = vec![0.0_f32; total_frames * 2];

    let mut frame_cursor = 0usize;
    while frame_cursor < total_frames {
        let block_frames = (total_frames - frame_cursor).min(256);
        let start = frame_cursor * 2;
        let end = (frame_cursor + block_frames) * 2;
        bounce.process_interleaved(&mut rendered[start..end], 2);
        bounce.telemetry().read_track_meters(&mut track_meters);
        for (idx, meter) in track_meters.iter().enumerate() {
            max_track_peaks[idx] = max_track_peaks[idx].max(meter.peak_l.max(meter.peak_r));
        }
        frame_cursor += block_frames;
    }
    let _ = bounce.drain_retired_graphs();
    (rendered, max_track_peaks)
}

fn max_abs_sample_diff(a: &[f32], b: &[f32]) -> f32 {
    assert_eq!(a.len(), b.len());
    a.iter()
        .zip(b.iter())
        .map(|(x, y)| (x - y).abs())
        .fold(0.0_f32, f32::max)
}

#[test]
fn demo_core_rack_showcase_offline_bounce_macros_ab_preview_and_zero_drift_persistence() {
    let sr = DEFAULT_SAMPLE_RATE;
    let demo = build_demo_core_rack_session(sr).expect("build Midnight Core Showcase");

    let engine = AudioEngine::start(EngineConfig {
        force_headless: true,
        ..EngineConfig::default()
    })
    .expect("start headless AudioEngine");
    assert!(matches!(engine.host_mode(), AudioHostMode::Headless { .. }));

    let engine_arc = Arc::new(engine);
    let backend =
        SessionBackend::with_engine_bridge(demo, Arc::clone(&engine_arc) as Arc<dyn EngineBridge>);
    let initial = backend.snapshot();
    initial.transport.validate().expect("valid demo transport");
    assert_eq!(initial.tracks.len(), 4);

    // 1. Verify all 4 Core Instruments, all 5 Core FX, 8-Knob Smart Macros, and acyclic sidechain DAG.
    let mut seen_instruments = BTreeSet::new();
    let mut seen_fx = BTreeSet::new();
    for trk in initial.tracks.iter() {
        let rack = trk
            .rack
            .as_ref()
            .expect("demo track must carry authored CoreRackSpec");
        let core_inst = rack
            .instrument
            .kind
            .as_core()
            .expect("demo track must use built-in CoreInstrumentKind");
        seen_instruments.insert(core_inst.wire_id());
        assert_eq!(
            rack.macros.len(),
            8,
            "track {} must bind 8 Smart Macro slots",
            trk.id
        );
        assert!(
            rack.macros.iter().any(|m| !m.targets.is_empty()),
            "track {} must wire at least one Smart Macro target",
            trk.id
        );
        for fx in rack.fx_chain.iter() {
            assert!(fx.enabled, "demo FX {} should start enabled", fx.id);
            let core_fx = fx.kind.as_core().expect("demo FX must be CoreFxKind");
            seen_fx.insert(core_fx.wire_id());
        }
    }
    for kind in CoreInstrumentKind::ALL {
        assert!(
            seen_instruments.contains(kind.wire_id()),
            "missing CoreInstrumentKind {:?} in demo session",
            kind
        );
    }
    for kind in CoreFxKind::ALL {
        assert!(
            seen_fx.contains(kind.wire_id()),
            "missing CoreFxKind {:?} in demo session",
            kind
        );
    }

    let drums_id = TrackId::new("trk_drums").expect("trk_drums");
    let keys_id = TrackId::new("trk_keys").expect("trk_keys");
    let bass_id = TrackId::new("trk_bass").expect("trk_bass");
    assert_eq!(
        initial.tracks[2]
            .sidechain
            .as_ref()
            .map(|sc| &sc.source_track_id),
        Some(&drums_id),
        "trk_bass must sidechain from trk_drums"
    );
    let topo = topological_sidechain_order(&initial.tracks).expect("acyclic sidechain order");
    let drums_pos = topo
        .iter()
        .position(|&idx| idx == 0)
        .expect("drums in topo");
    let bass_pos = topo.iter().position(|&idx| idx == 2).expect("bass in topo");
    assert!(
        drums_pos < bass_pos,
        "trk_drums must render before trk_bass"
    );

    // 2. Render >2 full bars at 88 BPM 4/4 48kHz (`1 bar ≈ 130,909` samples -> `264,192` frames > 2 bars).
    let two_plus_bars_frames = 264_192;
    let (full_mix, track_peaks) =
        render_blocks_with_track_peaks(&initial, sr, two_plus_bars_frames);
    let (peak_l, peak_r, rms_l, rms_r) = compute_stereo_stats(&full_mix);
    assert!(
        peak_l > 0.05 && peak_r > 0.05,
        "expected strong stereo peaks, got L={peak_l} R={peak_r}"
    );
    assert!(
        rms_l > 0.005 && rms_r > 0.005,
        "expected non-zero stereo RMS, got L={rms_l} R={rms_r}"
    );
    for (idx, &trk_peak) in track_peaks.iter().enumerate() {
        assert!(
            trk_peak > 0.002,
            "expected demo track index {idx} ({}) to render audible signal across 2 bars, got peak={trk_peak}",
            initial.tracks[idx].id
        );
    }

    // 3. Mutating a Smart Macro (`ProjectCommand::SetMacroValue`) produces an audible, finite DSP change.
    let probe_frames = 24_576;
    backend
        .send_command(ProjectCommand::SetMacroValue {
            track_id: drums_id.clone(),
            slot: 2, // Brightness (IsorDrum LPF cutoff 4.5kHz..19kHz)
            value: 0.0,
        })
        .expect("set macro 2 low");
    backend
        .send_command(ProjectCommand::SetMacroValue {
            track_id: drums_id.clone(),
            slot: 5, // Drive (TapeSaturator drive 0.05..0.70)
            value: 0.0,
        })
        .expect("set macro 5 low");
    let snap_macro_low = backend.snapshot();
    let (mix_macro_low, _) = render_blocks_with_track_peaks(&snap_macro_low, sr, probe_frames);
    let _ = compute_stereo_stats(&mix_macro_low);

    backend
        .send_command(ProjectCommand::SetMacroValue {
            track_id: drums_id.clone(),
            slot: 2,
            value: 1.0,
        })
        .expect("set macro 2 high");
    backend
        .send_command(ProjectCommand::SetMacroValue {
            track_id: drums_id.clone(),
            slot: 5,
            value: 1.0,
        })
        .expect("set macro 5 high");
    let snap_macro_high = backend.snapshot();
    let (mix_macro_high, _) = render_blocks_with_track_peaks(&snap_macro_high, sr, probe_frames);
    let _ = compute_stereo_stats(&mix_macro_high);
    let macro_delta = max_abs_sample_diff(&mix_macro_low, &mix_macro_high);
    assert!(
        macro_delta > 1e-3,
        "mutating Smart Macro values must audibly alter rendered DSP output (max_diff={macro_delta})"
    );

    // 4. Musical Diff A/B Preview (`BeginPreview` -> `SetMacroValue` + `SetTrackMute` -> `ToggleAbSlot` -> `AcceptPreview`).
    backend
        .send_command(ProjectCommand::BeginPreview {
            summary: "Mute Drums + Lush Keys Space".to_owned(),
        })
        .expect("BeginPreview");
    assert!(backend.snapshot().has_pending_preview);
    assert_eq!(backend.snapshot().active_ab_slot, AbSlot::PreviewB);
    assert!(!backend.snapshot().can_undo);

    backend
        .send_command(ProjectCommand::SetTrackMute {
            track_id: drums_id.clone(),
            mute: true,
        })
        .expect("mute drums in PreviewB");
    backend
        .send_command(ProjectCommand::SetMacroValue {
            track_id: keys_id.clone(),
            slot: 4, // Space (LushReverb mix)
            value: 1.0,
        })
        .expect("boost keys space in PreviewB");
    let snap_preview_b = backend.snapshot();
    assert!(snap_preview_b.tracks[0].mute);

    // Toggle back to OriginalA and verify base branch still has unmuted drums.
    backend
        .send_command(ProjectCommand::ToggleAbSlot)
        .expect("toggle to OriginalA");
    let snap_orig_a = backend.snapshot();
    assert_eq!(snap_orig_a.active_ab_slot, AbSlot::OriginalA);
    assert!(!snap_orig_a.tracks[0].mute);

    let (mix_a, peaks_a) = render_blocks_with_track_peaks(&snap_orig_a, sr, probe_frames);
    let (mix_b, peaks_b) = render_blocks_with_track_peaks(&snap_preview_b, sr, probe_frames);
    assert!(peaks_a[0] > 0.05, "OriginalA drums should be audible");
    assert_eq!(
        peaks_b[0], 0.0,
        "PreviewB muted drums must render silent strip meter"
    );
    assert!(
        max_abs_sample_diff(&mix_a, &mix_b) > 0.02,
        "OriginalA vs PreviewB must produce distinct stereo mixes"
    );

    // Verify dual-graph RT crossfade between OriginalA and PreviewB produces 0 NaN/Inf.
    let mut playing_a = snap_orig_a.clone();
    playing_a.transport.is_playing = true;
    let mut playing_b = snap_preview_b.clone();
    playing_b.transport.is_playing = true;
    let mut ab_bounce =
        OfflineBounce::from_snapshots(&playing_a, Some(&playing_b), AbSlot::OriginalA, sr)
            .expect("dual-slot OfflineBounce");
    let mut xfade_buf = vec![0.0_f32; 512 * 2];
    ab_bounce.process_interleaved(&mut xfade_buf, 2);
    let _ = compute_stereo_stats(&xfade_buf);
    ab_bounce
        .send_rt_command(RtCommand::SetAbSlot(AbSlot::PreviewB))
        .expect("switch RT slot to PreviewB");
    ab_bounce.process_interleaved(&mut xfade_buf, 2);
    let _ = compute_stereo_stats(&xfade_buf);
    assert!(
        (ab_bounce.crossfade_phase() - 1.0).abs() < 1e-4,
        "expected crossfader to settle at PreviewB (1.0), got {}",
        ab_bounce.crossfade_phase()
    );

    // Accept PreviewB -> unmute drums so saved project has all 4 tracks audible, and verify 0-byte-drift round-trip!
    backend
        .send_command(ProjectCommand::AcceptPreview)
        .expect("AcceptPreview");
    assert!(!backend.snapshot().has_pending_preview);
    assert!(backend.snapshot().can_undo);
    backend
        .send_command(ProjectCommand::SetTrackMute {
            track_id: drums_id.clone(),
            mute: false,
        })
        .expect("unmute drums before save");

    // 5. 0-byte-drift `SaveProject` -> `OpenProject` -> `SaveProject` round-trip (including `racks/*.rack.toml` & `mixer.toml`).
    let tmp = TempProjectDir::new("roundtrip");
    let save_dir_1 = tmp.path("midnight_1.isor");
    let save_dir_2 = tmp.path("midnight_2.isor");

    backend
        .send_command(ProjectCommand::SaveProject {
            path: save_dir_1.clone(),
        })
        .expect("SaveProject #1");

    assert!(save_dir_1.join(SESSION_TOML_FILE).is_file());
    assert!(save_dir_1.join(MIXER_TOML_FILE).is_file());
    for id in [&drums_id, &keys_id, &bass_id] {
        assert!(
            save_dir_1
                .join(RACKS_DIR)
                .join(format!("{id}.rack.toml"))
                .is_file(),
            "expected racks/{id}.rack.toml on disk"
        );
        assert!(
            save_dir_1
                .join(SCORES_DIR)
                .join(format!("{id}.score"))
                .is_file(),
            "expected scores/{id}.score on disk"
        );
    }

    backend
        .send_command(ProjectCommand::OpenProject {
            path: save_dir_1.clone(),
        })
        .expect("OpenProject from save_dir_1");
    backend
        .send_command(ProjectCommand::SaveProject {
            path: save_dir_2.clone(),
        })
        .expect("SaveProject #2");

    let tree_1 = collect_tree_bytes(&save_dir_1);
    let tree_2 = collect_tree_bytes(&save_dir_2);
    assert_eq!(
        tree_1.keys().collect::<Vec<_>>(),
        tree_2.keys().collect::<Vec<_>>(),
        "saved .isor directory file manifests must match 1-for-1"
    );
    for (rel_path, bytes_1) in &tree_1 {
        let bytes_2 = tree_2.get(rel_path).expect("matching file in save_dir_2");
        assert_eq!(
            bytes_1, bytes_2,
            "0-byte-drift violation on round-tripped file `{rel_path}`"
        );
    }
}

fn center_of(bounds: Bounds<Pixels>) -> Point<Pixels> {
    point(
        bounds.origin.x + bounds.size.width * 0.5,
        bounds.origin.y + bounds.size.height * 0.5,
    )
}

fn click_selector(vcx: &mut VisualTestContext, selector: &'static str) {
    let bounds = vcx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("expected selector `{selector}` in headless IsorWorkspace"));
    vcx.simulate_click(center_of(bounds), Modifiers::none());
    vcx.run_until_parked();
}

#[gpui::test]
fn headless_gpui_workspace_drives_real_session_backend_and_audio_engine(cx: &mut TestAppContext) {
    let demo =
        build_demo_core_rack_session(DEFAULT_SAMPLE_RATE).expect("build demo showcase session");
    let engine = Arc::new(
        AudioEngine::start(EngineConfig::headless(DEFAULT_SAMPLE_RATE))
            .expect("start headless AudioEngine"),
    );
    let backend =
        SessionBackend::with_engine_bridge(demo, Arc::clone(&engine) as Arc<dyn EngineBridge>);
    let initial_snapshot = backend.snapshot();

    let (view, vcx): (Entity<IsorWorkspace>, &mut VisualTestContext) =
        cx.add_window_view(|window, cx| {
            IsorWorkspace::new(backend.clone(), initial_snapshot, window, cx)
        });
    vcx.simulate_resize(size(px(1440.0), px(900.0)));
    vcx.run_until_parked();

    // Collapse Zone 4 Crew Dock (`Cmd+J`) and switch Zone 3 to Tab 2 (`MacroRackView`).
    vcx.simulate_keystrokes("cmd-j");
    vcx.run_until_parked();
    click_selector(vcx, "tab-macro-rack");
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.active_inspector_tab()),
        InspectorTab::MacroRackAndDevices
    );

    // 1. Click Smart Macro Knob 1 on selected track (`trk_drums`) and verify real SessionBackend mutation + Undo.
    let (_, macro_before) = backend.snapshot().tracks[0]
        .resolved_rack()
        .macro_value_or_default(1);
    click_selector(vcx, macro_knob_selector(1).expect("macro slot 1 selector"));
    let (_, macro_after) = backend.snapshot().tracks[0]
        .resolved_rack()
        .macro_value_or_default(1);
    assert!(
        (macro_after - macro_before).abs() > 0.05,
        "MacroRackView click must update real SessionBackend macro value (before={macro_before}, after={macro_after})"
    );
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().revision_id),
        backend.snapshot().revision_id
    );

    // Toggle FX 0 bypass (`ParametricEq4`) and verify real SessionBackend + Cmd+Z Undo.
    assert!(backend.snapshot().tracks[0].resolved_rack().fx_chain[0].enabled);
    click_selector(vcx, fx_bypass_selector(0).expect("fx 0 bypass selector"));
    assert!(!backend.snapshot().tracks[0].resolved_rack().fx_chain[0].enabled);

    vcx.simulate_keystrokes("cmd-z");
    vcx.run_until_parked();
    assert!(backend.snapshot().tracks[0].resolved_rack().fx_chain[0].enabled);

    // 2. Switch Zone 3 to Tab 3 (`MixerConsoleView`) and drive real strip + master controls.
    click_selector(vcx, "tab-mixer");
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.active_inspector_tab()),
        InspectorTab::Mixer
    );

    assert!(!backend.snapshot().tracks[0].mute);
    click_selector(vcx, mixer_mute_selector(0).expect("track 0 mute"));
    assert!(backend.snapshot().tracks[0].mute);

    let hpf_before = backend.snapshot().tracks[1].hpf_hz;
    click_selector(vcx, mixer_hpf_selector(1).expect("track 1 hpf"));
    assert_ne!(backend.snapshot().tracks[1].hpf_hz, hpf_before);

    let sc_before = backend.snapshot().tracks[1].sidechain.clone();
    click_selector(vcx, mixer_sidechain_selector(1).expect("track 1 sidechain"));
    assert_ne!(backend.snapshot().tracks[1].sidechain, sc_before);

    let ceiling_before = backend.snapshot().master.limiter_ceiling_dbtp;
    click_selector(vcx, MIXER_MASTER_CEILING_DOWN_SELECTOR);
    assert!(backend.snapshot().master.limiter_ceiling_dbtp < ceiling_before);

    // Unmute track 0 (`trk_drums`) and start real headless RT playback (`Space` -> TogglePlay).
    click_selector(vcx, mixer_mute_selector(0).expect("track 0 unmute"));
    assert!(!backend.snapshot().tracks[0].mute);

    backend
        .send_command(ProjectCommand::SetPlaying(true))
        .expect("start real headless AudioEngine playback");
    vcx.run_until_parked();

    // Wait for the headless AudioEngine RT thread (`isor-audio-host`) to render real Core Rack DSP blocks.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while engine.telemetry_bank().master_meter().peak_l <= 0.005 {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for headless AudioEngine to publish non-zero Core Rack meters"
        );
        std::thread::yield_now();
    }

    // 3. Verify multiple live RT audio buffer updates produce ZERO cx.notify() re-renders on IsorWorkspace,
    // while animation-frame paint (`MixerMeterPaintProbe`) samples real DSP stereo meters directly.
    let renders_before_rt_ticks = view.read_with(vcx, |ws, _| ws.render_count());
    let start_playhead = engine.telemetry_bank().playhead_samples();
    let tick_deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while engine.telemetry_bank().playhead_samples() < start_playhead + 2_048 {
        assert!(
            std::time::Instant::now() < tick_deadline,
            "timed out waiting for headless AudioEngine playhead to advance 2048 samples"
        );
        std::thread::yield_now();
    }
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.render_count()),
        renders_before_rt_ticks,
        "live RT audio buffer & meter updates must produce ZERO IsorWorkspace cx.notify() re-renders"
    );

    let probe = view.read_with(vcx, |ws, _| Arc::clone(ws.mixer_meter_probe()));
    let paints_before = probe.paint_count();
    vcx.simulate_resize(size(px(1442.0), px(900.0)));
    vcx.run_until_parked();

    assert!(probe.paint_count() > paints_before);
    assert!(probe.last_requested_animation_frame());
    let (master_peak_l, master_peak_r) = probe.last_master_peaks();
    assert!(
        master_peak_l > 0.005 && master_peak_r > 0.005,
        "expected MixerConsoleView paint pass to sample live Core Rack master peaks, got ({master_peak_l}, {master_peak_r})"
    );

    backend
        .send_command(ProjectCommand::SetPlaying(false))
        .expect("stop headless AudioEngine playback");
}

#[test]
fn binary_verify_boot_flag_exits_zero_for_demo_and_saved_isor_project() {
    let bin = env!("CARGO_BIN_EXE_isor-studio");

    let demo_status = Command::new(bin)
        .args(["--verify-boot", "--autoplay"])
        .status()
        .expect("spawn isor-studio --verify-boot --autoplay");
    assert!(
        demo_status.success(),
        "isor-studio --verify-boot --autoplay exited with {demo_status}"
    );

    let tmp = TempProjectDir::new("verify_boot");
    let project_dir = tmp.path("boot_check.isor");
    let demo = build_demo_core_rack_session(DEFAULT_SAMPLE_RATE).expect("demo state");
    save_isor_folder(&project_dir, &demo).expect("save boot_check.isor");

    let open_status = Command::new(bin)
        .arg("--verify-boot")
        .arg(&project_dir)
        .status()
        .expect("spawn isor-studio --verify-boot <path.isor>");
    assert!(
        open_status.success(),
        "isor-studio --verify-boot <path.isor> exited with {open_status}"
    );
}
