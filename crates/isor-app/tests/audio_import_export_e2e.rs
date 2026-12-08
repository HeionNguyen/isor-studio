//! Full-stack Slice 05 integration verification across `isor-engine`, `isor-session`,
//! `isor-timeline-ui`, `isor-workspace`, and `isor-app`:
//! - `SessionBackend::from_store_with_engine_bridge` wired to `AudioEngine::start_headless(48_000)`.
//! - `ImportMedia` for resampled stereo `.wav` -> `WaveformMipmap` + `DecodedAudioBuffer` + RT audio playback,
//!   and `.mid` -> canonical `IsorScore` `notes` DSL clip.
//! - `ExportMedia` for `MasterWav` (`24-bit PCM` and `32-bit Float`), `MasterFlac24`,
//!   4-track `StemsWav` (verifying sample-by-sample stem sum vs Master `< 1e-6` with active sidechain),
//!   and `StandardMidiFormat1`.
//! - Headless `#[gpui::test]` driving `IsorWorkspace` against the real `SessionBackend` + `AudioEngine`
//!   for media import, multi-zoom `WaveformMipmap` painting, and `Cmd+Shift+E` FLAC export.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use gpui::{
    Bounds, Entity, Modifiers, Pixels, Point, TestAppContext, VisualTestContext, point, px, size,
};
use isor_core::{DEFAULT_SAMPLE_RATE, Tick, TrackId};
use isor_engine::{AudioEngine, AudioHostMode, OfflineBounce};
use isor_protocol::{
    ASSETS_DIR, ASSETS_MANIFEST_FILE, AbSlot, BackendEvent, CANONICAL_MIPMAP_FACTORS, EngineBridge,
    ExportBarRange, ExportFormat, ExportJob, ImportJob, JobId, JobStatus, OfflineRenderBuffer,
    ProjectCommand, RealtimeTelemetryReader, ScoreClipMode, StereoPeakRms, StudioBackendHandle,
    TrackKind, WavBitDepth, format_stem_filename,
};
use isor_session::{
    SessionBackend, SessionStore, build_demo_core_rack_session, decode_audio_bytes_to_planar_f32,
    encode_wav_stereo, load_isor_folder,
};
use isor_workspace::{
    DEFAULT_WORKSPACE_WINDOW_HEIGHT_PX, DEFAULT_WORKSPACE_WINDOW_WIDTH_PX, EXPORT_DIALOG_SELECTOR,
    EXPORT_FMT_FLAC_24_SELECTOR, EXPORT_START_BTN_SELECTOR, IsorWorkspace,
    register_workspace_keybindings,
};

static E2E_MEDIA_TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempMediaDir {
    root: PathBuf,
}

impl TempMediaDir {
    fn new(tag: &str) -> Self {
        let pid = std::process::id();
        let seq = E2E_MEDIA_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("isor_app_media_e2e_{tag}_{pid}_{seq}"));
        if root.exists() {
            let _ = fs::remove_dir_all(&root);
        }
        fs::create_dir_all(&root).expect("create temp media e2e directory");
        Self { root }
    }

    fn path(&self, child: &str) -> PathBuf {
        self.root.join(child)
    }
}

impl Drop for TempMediaDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn write_test_stereo_wav(path: &Path, sample_rate: u32, frames: usize, amp: f32) {
    let mut left = Vec::with_capacity(frames);
    let mut right = Vec::with_capacity(frames);
    let sr = sample_rate as f32;
    for i in 0..frames {
        let t = (i as f32) / sr;
        left.push((std::f32::consts::TAU * 220.0 * t).sin() * amp);
        right.push((std::f32::consts::TAU * 330.0 * t).sin() * amp);
    }
    let buf = OfflineRenderBuffer {
        sample_rate,
        left,
        right,
    };
    let bytes = encode_wav_stereo(&buf, WavBitDepth::Pcm24).expect("encode test wav");
    fs::write(path, bytes).expect("write test wav file");
}

fn drain_events(rx: &isor_protocol::async_channel::Receiver<BackendEvent>) -> Vec<BackendEvent> {
    let mut out = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        out.push(ev);
    }
    out
}

fn assert_job_completed(events: &[BackendEvent], job_id: JobId, expected_outputs: usize) {
    let matching: Vec<_> = events
        .iter()
        .filter_map(|ev| match ev {
            BackendEvent::JobProgressUpdated(p) if p.job_id == job_id => Some(p),
            _ => None,
        })
        .collect();
    assert!(
        !matching.is_empty(),
        "expected JobProgressUpdated events for {job_id}"
    );
    assert!(
        matching.len() <= 25,
        "JobProgressUpdated must be throttled to <= 25 updates, got {}",
        matching.len()
    );
    let last = matching.last().expect("terminal job progress");
    assert_eq!(last.status, JobStatus::Completed);
    assert!((last.fraction - 1.0).abs() < 1e-4);
    assert_eq!(last.output_paths.len(), expected_outputs);
}

#[test]
fn full_stack_audio_midi_import_rt_playback_and_phase_accurate_export_e2e() {
    let sr = DEFAULT_SAMPLE_RATE;
    let tmp = TempMediaDir::new("full_stack");

    // 1. Wire SessionBackend::from_store_with_engine_bridge to AudioEngine::start_headless(48_000).
    let demo = build_demo_core_rack_session(sr).expect("build starter session");
    let engine = Arc::new(AudioEngine::start_headless(sr).expect("start headless AudioEngine"));
    assert!(matches!(engine.host_mode(), AudioHostMode::Headless { .. }));
    assert_eq!(engine.sample_rate(), sr);

    let backend = SessionBackend::from_store_with_engine_bridge(
        SessionStore::new(demo),
        Arc::clone(&engine) as Arc<dyn EngineBridge>,
    );
    let rx = backend.subscribe_events();
    let _ = drain_events(&rx);

    // Leave 3 Core Rack MIDI tracks (drums, keys, bass with kick->bass sidechain) and ensure
    // generous master headroom (-6 dB) so linear 4-track stem summing never hits the brickwall limiter.
    backend
        .send_command(ProjectCommand::RemoveTrack {
            track_id: TrackId::new("trk_atmos").expect("atmos id"),
        })
        .expect("remove trk_atmos");
    backend
        .send_command(ProjectCommand::SetMasterGainDb(-6.0))
        .expect("set master gain headroom");
    assert_eq!(backend.snapshot().tracks.len(), 3);

    // 2. Import a 44.1 kHz stereo WAV file onto a new 4th TrackKind::Audio track.
    //    Verifies symphonia decode + rubato 44.1kHz->48kHz resampling + 4-level WaveformMipmap.
    let source_wav = tmp.path("lead_pad_44k1.wav");
    write_test_stereo_wav(&source_wav, 44_100, 44_100 * 2, 0.22);

    let import_audio_job = JobId::new(101);
    let _ = drain_events(&rx);
    backend
        .send_command(ProjectCommand::ImportMedia(
            ImportJob::new(import_audio_job, &source_wav, None, Tick::ZERO)
                .expect("valid audio import job"),
        ))
        .expect("import stereo wav");
    let events = drain_events(&rx);
    assert_job_completed(&events, import_audio_job, 0);

    let snap_4trk = backend.snapshot();
    assert_eq!(
        snap_4trk.tracks.len(),
        4,
        "expected 3 MIDI Core Rack tracks + 1 imported Audio track"
    );
    let audio_track = snap_4trk
        .tracks
        .iter()
        .find(|t| t.kind == TrackKind::Audio)
        .expect("imported Audio track");
    assert_eq!(audio_track.audio_clips.len(), 1);
    let imported_clip = &audio_track.audio_clips[0];
    assert!(imported_clip.asset_id.as_str().starts_with("sha256-"));
    assert_eq!(imported_clip.sample_rate, sr);

    let mipmap = imported_clip
        .waveform
        .as_ref()
        .expect("imported audio clip must carry Arc<WaveformMipmap>");
    let factors: Vec<u32> = mipmap.levels.iter().map(|l| l.frames_per_bucket).collect();
    assert_eq!(factors.as_slice(), &CANONICAL_MIPMAP_FACTORS);
    assert_eq!(mipmap.sample_rate, sr);

    let decoded_buf = imported_clip
        .audio_buffer
        .as_ref()
        .expect("imported audio clip must carry Arc<DecodedAudioBuffer>");
    assert_eq!(decoded_buf.sample_rate, sr);
    assert_eq!(decoded_buf.channels, 2);

    // 3. Verify RT audio playback of the imported clip + Core Rack tracks via OfflineBounce
    //    and live headless AudioEngine telemetry.
    let mut playing_snap = snap_4trk.clone();
    playing_snap.transport.is_playing = true;
    let mut bounce = OfflineBounce::from_snapshots(&playing_snap, None, AbSlot::OriginalA, sr)
        .expect("compile OfflineBounce with imported audio clip");
    let mut block = vec![0.0_f32; 256 * 2];
    let mut max_track_peaks = [0.0_f32; 4];
    let mut meters = [StereoPeakRms::SILENCE; 4];
    for _ in 0..32 {
        bounce.process_interleaved(&mut block, 2);
        assert!(block.iter().all(|s| s.is_finite()));
        bounce.telemetry().read_track_meters(&mut meters);
        for (idx, meter) in meters.iter().enumerate() {
            max_track_peaks[idx] = max_track_peaks[idx].max(meter.peak_l.max(meter.peak_r));
        }
    }
    let _ = bounce.drain_retired_graphs();
    assert!(
        max_track_peaks[3] > 0.01,
        "imported Audio track[3] must produce audible RT signal, got {:?}",
        max_track_peaks
    );

    backend
        .send_command(ProjectCommand::SetPlaying(true))
        .expect("start headless RT engine playback");
    let start_pos = engine.telemetry_bank().playhead_samples();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while engine.telemetry_bank().playhead_samples() <= start_pos + 512 {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for headless AudioEngine playhead advancement"
        );
        std::thread::yield_now();
    }
    backend
        .send_command(ProjectCommand::SetPlaying(false))
        .expect("stop headless RT engine playback");

    // 4. Verify `.isor/` persistence & asset/mipmap rehydration on reload.
    let project_dir = tmp.path("full_stack_audio.isor");
    backend
        .send_command(ProjectCommand::SaveProject {
            path: project_dir.clone(),
        })
        .expect("SaveProject with imported audio asset");
    assert!(
        project_dir
            .join(ASSETS_DIR)
            .join(ASSETS_MANIFEST_FILE)
            .is_file(),
        "expected assets/manifest.toml on disk"
    );
    let reloaded = load_isor_folder(&project_dir, sr).expect("reload .isor folder");
    let reloaded_audio_track = reloaded
        .tracks()
        .iter()
        .find(|t| t.kind == TrackKind::Audio)
        .expect("reloaded Audio track");
    assert_eq!(reloaded_audio_track.audio_clips.len(), 1);
    assert!(reloaded_audio_track.audio_clips[0].waveform.is_some());
    assert!(reloaded_audio_track.audio_clips[0].audio_buffer.is_some());

    // 5. Export Master WAV (24-bit PCM & 32-bit Float), Master FLAC 24-bit,
    //    4-track Stems WAV (24-bit PCM & 32-bit Float), and Standard MIDI Format 1.
    let bar_range = Some(ExportBarRange::new(1, 2).expect("bar 1..2"));

    let master_24_path = tmp.path("master_24.wav");
    let _ = drain_events(&rx);
    backend
        .send_command(ProjectCommand::ExportMedia(
            ExportJob::new(
                JobId::new(201),
                ExportFormat::MasterWav {
                    bit_depth: WavBitDepth::Pcm24,
                },
                &master_24_path,
                sr,
                bar_range,
            )
            .expect("master 24 job"),
        ))
        .expect("export master 24-bit WAV");
    assert_job_completed(&drain_events(&rx), JobId::new(201), 1);

    let master_32_path = tmp.path("master_32f.wav");
    backend
        .send_command(ProjectCommand::ExportMedia(
            ExportJob::new(
                JobId::new(202),
                ExportFormat::MasterWav {
                    bit_depth: WavBitDepth::Float32,
                },
                &master_32_path,
                sr,
                bar_range,
            )
            .expect("master 32f job"),
        ))
        .expect("export master 32-bit Float WAV");
    assert_job_completed(&drain_events(&rx), JobId::new(202), 1);

    let master_flac_path = tmp.path("master_24.flac");
    backend
        .send_command(ProjectCommand::ExportMedia(
            ExportJob::new(
                JobId::new(203),
                ExportFormat::MasterFlac24,
                &master_flac_path,
                sr,
                bar_range,
            )
            .expect("master flac job"),
        ))
        .expect("export master 24-bit FLAC");
    assert_job_completed(&drain_events(&rx), JobId::new(203), 1);

    let stems_24_dir = tmp.path("stems_24");
    backend
        .send_command(ProjectCommand::ExportMedia(
            ExportJob::new(
                JobId::new(204),
                ExportFormat::StemsWav {
                    bit_depth: WavBitDepth::Pcm24,
                    include_master_bus: true,
                },
                &stems_24_dir,
                sr,
                bar_range,
            )
            .expect("stems 24 job"),
        ))
        .expect("export 4-track stems 24-bit WAV");
    assert_job_completed(&drain_events(&rx), JobId::new(204), 4);

    let stems_32_dir = tmp.path("stems_32f");
    backend
        .send_command(ProjectCommand::ExportMedia(
            ExportJob::new(
                JobId::new(205),
                ExportFormat::StemsWav {
                    bit_depth: WavBitDepth::Float32,
                    include_master_bus: true,
                },
                &stems_32_dir,
                sr,
                bar_range,
            )
            .expect("stems 32f job"),
        ))
        .expect("export 4-track stems 32-bit Float WAV");
    assert_job_completed(&drain_events(&rx), JobId::new(205), 4);

    let smf_path = tmp.path("session_export.mid");
    backend
        .send_command(ProjectCommand::ExportMedia(
            ExportJob::new(
                JobId::new(206),
                ExportFormat::StandardMidiFormat1,
                &smf_path,
                sr,
                bar_range,
            )
            .expect("smf job"),
        ))
        .expect("export Standard MIDI Format 1");
    assert_job_completed(&drain_events(&rx), JobId::new(206), 1);

    // 6. Decode exported WAV/FLAC via symphonia and verify lossless FLAC parity and
    //    4-track stem sum == Master Bounce within < 1e-6 across every stereo sample!
    let decode = |p: &Path, ext: &str| {
        let bytes = fs::read(p).expect("read exported audio file");
        decode_audio_bytes_to_planar_f32(bytes, Some(ext), p, None, None)
            .expect("decode exported audio via symphonia")
    };

    let m24 = decode(&master_24_path, "wav");
    let m32 = decode(&master_32_path, "wav");
    let mflac = decode(&master_flac_path, "flac");
    assert_eq!(m24.sample_rate, sr);
    assert_eq!(m32.sample_rate, sr);
    assert_eq!(mflac.sample_rate, sr);
    assert_eq!(m24.planar[0].len(), mflac.planar[0].len());
    assert!(m24.planar[0].len() > sr as usize);

    let mut flac_diff = 0.0_f32;
    let mut master_peak = 0.0_f32;
    for ch in 0..2 {
        for i in 0..m24.planar[ch].len() {
            master_peak = master_peak.max(m24.planar[ch][i].abs());
            flac_diff = flac_diff.max((m24.planar[ch][i] - mflac.planar[ch][i]).abs());
        }
    }
    assert!(
        master_peak > 0.05 && master_peak < 0.85,
        "expected audible unclipped master peak, got {master_peak}"
    );
    assert!(
        flac_diff < 1e-6,
        "24-bit FLAC vs 24-bit WAV diff must be < 1e-6, got {flac_diff}"
    );

    let stem_filenames: Vec<String> = snap_4trk
        .tracks
        .iter()
        .enumerate()
        .map(|(i, t)| format_stem_filename(i + 1, t.name.as_ref()))
        .collect();
    assert_eq!(stem_filenames.len(), 4);

    for (dir, master_dec, label) in [
        (&stems_24_dir, &m24, "24-bit PCM"),
        (&stems_32_dir, &m32, "32-bit Float"),
    ] {
        let stem_decs: Vec<_> = stem_filenames
            .iter()
            .map(|name| decode(&dir.join(name), "wav"))
            .collect();
        let frames = master_dec.planar[0].len();
        let mut max_diff = 0.0_f32;
        for ch in 0..2 {
            for i in 0..frames {
                let sum: f32 = stem_decs.iter().map(|s| s.planar[ch][i]).sum();
                max_diff = max_diff.max((sum - master_dec.planar[ch][i]).abs());
            }
        }
        assert!(
            max_diff < 1e-6,
            "{label} 4-track stem sum vs master diff must be < 1e-6, got {max_diff}"
        );
    }

    // 7. Import the exported `.mid` file back via `ProjectCommand::ImportMedia` and verify
    //    it creates a MIDI track containing canonical `IsorScore` `notes` DSL + compiled notes.
    let _ = drain_events(&rx);
    let import_midi_job = JobId::new(301);
    backend
        .send_command(ProjectCommand::ImportMedia(
            ImportJob::new(import_midi_job, &smf_path, None, Tick::ZERO)
                .expect("valid midi import job"),
        ))
        .expect("import exported SMF .mid file");
    assert_job_completed(&drain_events(&rx), import_midi_job, 0);

    let snap_after_midi = backend.snapshot();
    assert_eq!(snap_after_midi.tracks.len(), 5);
    let imported_midi_track = snap_after_midi.tracks.last().expect("imported MIDI track");
    assert_eq!(imported_midi_track.kind, TrackKind::Midi);
    assert_eq!(imported_midi_track.clips.len(), 1);
    assert_eq!(imported_midi_track.clips[0].mode, ScoreClipMode::Notes);
    assert!(
        !imported_midi_track.clips[0].notes.is_empty(),
        "imported .mid clip must contain compiled MIDI notes"
    );
    let project_after_midi_dir = tmp.path("full_stack_with_midi.isor");
    backend
        .send_command(ProjectCommand::SaveProject {
            path: project_after_midi_dir.clone(),
        })
        .expect("SaveProject after MIDI import");
    let score_path = project_after_midi_dir
        .join(isor_protocol::SCORES_DIR)
        .join(format!("{}.score", imported_midi_track.id));
    let score_dsl = fs::read_to_string(&score_path).expect("read imported MIDI track .score file");
    assert!(score_dsl.contains("@isor-score v1"));
    assert!(score_dsl.contains("notes {"));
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
fn headless_gpui_workspace_imports_media_renders_waveforms_and_exports_flac_via_real_backend(
    cx: &mut TestAppContext,
) {
    cx.update(register_workspace_keybindings);

    let sr = DEFAULT_SAMPLE_RATE;
    let tmp = TempMediaDir::new("gpui_e2e");
    let source_wav = tmp.path("vocal_hook.wav");
    write_test_stereo_wav(&source_wav, sr, sr as usize, 0.35);

    let demo = build_demo_core_rack_session(sr).expect("build demo session");
    let engine = Arc::new(AudioEngine::start_headless(sr).expect("start headless AudioEngine"));
    let backend = SessionBackend::from_store_with_engine_bridge(
        SessionStore::new(demo),
        Arc::clone(&engine) as Arc<dyn EngineBridge>,
    );
    let initial_snapshot = backend.snapshot();

    let (view, vcx): (Entity<IsorWorkspace>, &mut VisualTestContext) =
        cx.add_window_view(|window, cx| {
            IsorWorkspace::new(backend.clone(), initial_snapshot, window, cx)
        });
    vcx.simulate_resize(size(
        px(DEFAULT_WORKSPACE_WINDOW_WIDTH_PX),
        px(DEFAULT_WORKSPACE_WINDOW_HEIGHT_PX),
    ));
    vcx.run_until_parked();

    // 1. Dispatch real WAV import via IsorWorkspace -> cx.background_executor() -> SessionBackend.
    view.update(vcx, |ws, cx| {
        ws.import_media_paths(vec![source_wav.clone()], None, Tick::ZERO, cx);
    });
    vcx.run_until_parked();

    let (probe_zoom_out, mipmap_bucket_out) = view.read_with(vcx, |ws, _| {
        assert_eq!(ws.snapshot().tracks.len(), 5);
        let audio_trk = ws
            .snapshot()
            .tracks
            .iter()
            .find(|t| t.kind == TrackKind::Audio)
            .expect("imported Audio track in workspace snapshot");
        assert!(audio_trk.audio_clips[0].waveform.is_some());
        let probe = ws.waveform_paint_probe();
        (probe.last_columns_painted(), probe.last_frames_per_bucket())
    });
    assert!(
        probe_zoom_out > 0,
        "expected GPU waveform mipmap columns painted on timeline"
    );

    // Zoom in tightly and verify a finer mipmap bucket resolution is selected.
    view.update(vcx, |ws, cx| {
        ws.set_pixels_per_bar(384.0, cx);
    });
    vcx.run_until_parked();
    let mipmap_bucket_in = view.read_with(vcx, |ws, _| {
        ws.waveform_paint_probe().last_frames_per_bucket()
    });
    assert!(
        mipmap_bucket_in <= mipmap_bucket_out,
        "zooming in must select equal or finer mipmap level (out={mipmap_bucket_out}, in={mipmap_bucket_in})"
    );

    // 2. Open Export dialog (`Cmd+Shift+E`), select Master FLAC 24-bit, set temp output path, and start export.
    vcx.simulate_keystrokes("cmd-shift-e");
    vcx.run_until_parked();
    assert!(view.read_with(vcx, |ws, _| ws.is_export_dialog_open()));
    assert!(vcx.debug_bounds(EXPORT_DIALOG_SELECTOR).is_some());

    click_selector(vcx, EXPORT_FMT_FLAC_24_SELECTOR);
    let flac_out_path = tmp.path("workspace_master_24.flac");
    view.update(vcx, |ws, cx| {
        ws.set_export_output_path(flac_out_path.clone(), cx);
        ws.set_export_bar_range(Some(ExportBarRange::new(1, 2).expect("1 bar")), cx);
    });
    vcx.run_until_parked();

    click_selector(vcx, EXPORT_START_BTN_SELECTOR);

    let export_progress = view.read_with(vcx, |ws, _| {
        ws.export_dialog_state()
            .job_progress
            .clone()
            .expect("export job progress after clicking Start Export")
    });
    assert_eq!(export_progress.status, JobStatus::Completed);
    assert!((export_progress.fraction - 1.0).abs() < 1e-4);
    assert!(
        flac_out_path.is_file(),
        "expected real exported FLAC file on disk at {}",
        flac_out_path.display()
    );

    let flac_bytes = fs::read(&flac_out_path).expect("read exported workspace flac");
    let decoded_flac =
        decode_audio_bytes_to_planar_f32(flac_bytes, Some("flac"), &flac_out_path, None, None)
            .expect("decode exported workspace flac");
    assert_eq!(decoded_flac.sample_rate, sr);
    assert_eq!(decoded_flac.channels, 2);
    assert!(decoded_flac.planar[0].len() > sr as usize);
}
