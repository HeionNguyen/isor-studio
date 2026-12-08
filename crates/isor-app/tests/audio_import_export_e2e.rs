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
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use gpui::{
    point, px, size, Bounds, Entity, Modifiers, Pixels, Point, TestAppContext, VisualTestContext,
};
use isor_core::{SamplePos, Tick, TrackId, DEFAULT_SAMPLE_RATE};
use isor_engine::{AudioEngine, AudioHostMode, OfflineBounce};
use isor_protocol::{
    format_stem_filename, AbSlot, BackendEvent, EngineBridge, ExportBarRange, ExportFormat,
    ExportJob, ImportJob, JobId, JobStage, JobStatus, LiveMidiMessage, LiveMidiSource,
    OfflineRenderBuffer, ProjectCommand, ProtocolError, RealtimeTelemetryReader, ScoreClipMode,
    SessionViewSnapshot, StereoPeakRms, StudioBackendHandle, TrackKind, TransportMeta, WavBitDepth,
    ASSETS_DIR, ASSETS_MANIFEST_FILE, CANONICAL_MIPMAP_FACTORS,
};
use isor_session::{
    build_demo_core_rack_session, decode_audio_bytes_to_planar_f32, encode_wav_stereo,
    load_isor_folder, SessionBackend, SessionStore,
};
use isor_workspace::{
    register_workspace_keybindings, IsorWorkspace, DEFAULT_WORKSPACE_WINDOW_HEIGHT_PX,
    DEFAULT_WORKSPACE_WINDOW_WIDTH_PX, EXPORT_CANCEL_BTN_SELECTOR, EXPORT_DIALOG_SELECTOR,
    EXPORT_FMT_FLAC_24_SELECTOR, EXPORT_START_BTN_SELECTOR,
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

fn wait_for_workspace_media_idle(view: &Entity<IsorWorkspace>, vcx: &mut VisualTestContext) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while view.read_with(vcx, |ws, _| ws.in_flight_media_dispatches() > 0) {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for in-flight workspace media dispatches to finish"
        );
        std::thread::yield_now();
        std::thread::sleep(Duration::from_millis(1));
    }
    vcx.run_until_parked();
}

struct RenderGateState {
    arm_gate: bool,
    entered: bool,
    released: bool,
    cancelled_in_callback: bool,
}

struct GatedOfflineEngineBridge {
    inner: Arc<AudioEngine>,
    gate: Arc<(Mutex<RenderGateState>, Condvar)>,
}

impl GatedOfflineEngineBridge {
    fn new(inner: Arc<AudioEngine>) -> Self {
        Self {
            inner,
            gate: Arc::new((
                Mutex::new(RenderGateState {
                    arm_gate: true,
                    entered: false,
                    released: false,
                    cancelled_in_callback: false,
                }),
                Condvar::new(),
            )),
        }
    }

    fn wait_until_render_entered(&self) {
        let (lock, cvar) = &*self.gate;
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut guard = lock.lock().expect("render gate lock");
        while !guard.entered {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .expect("timed out waiting for render_offline_master to enter render loop");
            let (next_guard, _) = cvar
                .wait_timeout(guard, remaining)
                .expect("render gate condvar wait");
            guard = next_guard;
        }
    }

    fn release_gate(&self) {
        let (lock, cvar) = &*self.gate;
        let mut guard = lock.lock().expect("render gate lock");
        guard.released = true;
        cvar.notify_all();
    }

    fn disarm_gate(&self) {
        let (lock, cvar) = &*self.gate;
        let mut guard = lock.lock().expect("render gate lock");
        guard.arm_gate = false;
        guard.released = true;
        cvar.notify_all();
    }

    fn cancelled_in_callback(&self) -> bool {
        let (lock, _) = &*self.gate;
        lock.lock().expect("render gate lock").cancelled_in_callback
    }
}

impl EngineBridge for GatedOfflineEngineBridge {
    fn telemetry(&self) -> Arc<dyn RealtimeTelemetryReader> {
        self.inner.telemetry()
    }

    fn sync_session_graphs(
        &self,
        base_snapshot: &SessionViewSnapshot,
        preview_snapshot: Option<&SessionViewSnapshot>,
        active_slot: AbSlot,
    ) -> Result<(), ProtocolError> {
        self.inner
            .sync_session_graphs(base_snapshot, preview_snapshot, active_slot)
    }

    fn apply_transport(
        &self,
        transport: &TransportMeta,
        seek: Option<SamplePos>,
    ) -> Result<(), ProtocolError> {
        self.inner.apply_transport(transport, seek)
    }

    fn set_active_ab_slot(&self, slot: AbSlot) -> Result<(), ProtocolError> {
        self.inner.set_active_ab_slot(slot)
    }

    fn send_live_midi(
        &self,
        target_track_id: Option<&TrackId>,
        target_track_index: Option<u16>,
        message: LiveMidiMessage,
        source: LiveMidiSource,
    ) -> Result<(), ProtocolError> {
        self.inner
            .send_live_midi(target_track_id, target_track_index, message, source)
    }

    fn render_offline_master(
        &self,
        snapshot: &SessionViewSnapshot,
        sample_rate: u32,
        start_sample: u64,
        frame_count: u64,
        on_progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> Result<OfflineRenderBuffer, ProtocolError> {
        if !on_progress(0, frame_count) {
            let (lock, _) = &*self.gate;
            lock.lock().expect("render gate lock").cancelled_in_callback = true;
            return Err(ProtocolError::InvalidCommand("cancelled".to_owned()));
        }

        let gated = {
            let (lock, cvar) = &*self.gate;
            let mut guard = lock.lock().expect("render gate lock");
            if guard.arm_gate {
                guard.entered = true;
                cvar.notify_all();
                let deadline = Instant::now() + Duration::from_secs(5);
                while !guard.released {
                    let remaining = deadline
                        .checked_duration_since(Instant::now())
                        .expect("timed out waiting for render gate release");
                    let (next_guard, _) = cvar
                        .wait_timeout(guard, remaining)
                        .expect("render gate condvar wait");
                    guard = next_guard;
                }
                true
            } else {
                false
            }
        };

        if gated && !on_progress(frame_count / 2, frame_count) {
            let (lock, _) = &*self.gate;
            lock.lock().expect("render gate lock").cancelled_in_callback = true;
            return Err(ProtocolError::InvalidCommand("cancelled".to_owned()));
        }

        self.inner.render_offline_master(
            snapshot,
            sample_rate,
            start_sample,
            frame_count,
            on_progress,
        )
    }

    fn render_offline_stems(
        &self,
        snapshot: &SessionViewSnapshot,
        sample_rate: u32,
        start_sample: u64,
        frame_count: u64,
        include_master_bus: bool,
        on_progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> Result<Vec<(TrackId, OfflineRenderBuffer)>, ProtocolError> {
        self.inner.render_offline_stems(
            snapshot,
            sample_rate,
            start_sample,
            frame_count,
            include_master_bus,
            on_progress,
        )
    }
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

    // 1. Dispatch real WAV import via IsorWorkspace -> dedicated media worker -> SessionBackend.
    view.update(vcx, |ws, cx| {
        ws.import_media_paths(vec![source_wav.clone()], None, Tick::ZERO, cx);
    });
    wait_for_workspace_media_idle(&view, vcx);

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
    wait_for_workspace_media_idle(&view, vcx);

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

#[gpui::test]
fn headless_gpui_workspace_cancels_in_flight_real_session_export_without_partial_output(
    cx: &mut TestAppContext,
) {
    cx.update(register_workspace_keybindings);

    let sr = DEFAULT_SAMPLE_RATE;
    let tmp = TempMediaDir::new("gpui_cancel_e2e");

    let demo = build_demo_core_rack_session(sr).expect("build demo session");
    let engine = Arc::new(AudioEngine::start_headless(sr).expect("start headless AudioEngine"));
    let gated_bridge = Arc::new(GatedOfflineEngineBridge::new(Arc::clone(&engine)));
    let backend = SessionBackend::from_store_with_engine_bridge(
        SessionStore::new(demo),
        Arc::clone(&gated_bridge) as Arc<dyn EngineBridge>,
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

    // 1. Open Export dialog, configure output path and bar range, and start export.
    vcx.simulate_keystrokes("cmd-shift-e");
    vcx.run_until_parked();
    assert!(view.read_with(vcx, |ws, _| ws.is_export_dialog_open()));

    let cancelled_out_path = tmp.path("cancelled_master_24.wav");
    view.update(vcx, |ws, cx| {
        ws.set_export_format(
            ExportFormat::MasterWav {
                bit_depth: WavBitDepth::Pcm24,
            },
            cx,
        );
        ws.set_export_output_path(cancelled_out_path.clone(), cx);
        ws.set_export_bar_range(Some(ExportBarRange::new(1, 2).expect("bar 1..2")), cx);
    });
    vcx.run_until_parked();

    click_selector(vcx, EXPORT_START_BTN_SELECTOR);

    // 2. Confirm the media worker thread entered `render_offline_master` while the dialog shows running.
    gated_bridge.wait_until_render_entered();
    let cancelled_job_id = view.read_with(vcx, |ws, _| {
        assert!(
            ws.export_dialog_state().is_job_running(),
            "ExportDialogState must report running while offline render is blocked"
        );
        assert!(
            ws.has_in_flight_media_dispatch(),
            "workspace must track in-flight media dispatch"
        );
        ws.export_dialog_state()
            .active_job_id
            .expect("active_job_id while export is running")
    });

    // 3. While offline rendering is blocked on the media worker thread, dispatch a control-plane
    //    command (`SetPlaying(true)`) AND click Cancel (`CancelJob`) before releasing the render gate.
    view.update(vcx, |ws, cx| {
        ws.dispatch_project_command(ProjectCommand::SetPlaying(true), cx);
    });
    click_selector(vcx, EXPORT_CANCEL_BTN_SELECTOR);

    view.read_with(vcx, |ws, _| {
        assert!(
            ws.is_playing(),
            "control-plane SetPlaying(true) must complete while ExportMedia is blocked"
        );
        assert!(
            ws.has_in_flight_media_dispatch(),
            "ExportMedia must still be blocked at the render gate before release"
        );
    });

    // 4. Release the render gate, wait for the media thread to finish, and verify clean cancellation.
    gated_bridge.release_gate();
    wait_for_workspace_media_idle(&view, vcx);

    assert!(
        gated_bridge.cancelled_in_callback(),
        "CancelJob must flip SessionBackend cancellation flag before render gate releases"
    );
    assert!(
        !cancelled_out_path.exists(),
        "cancelled export must abort before writing output file at {}",
        cancelled_out_path.display()
    );

    view.read_with(vcx, |ws, _| {
        assert!(ws.is_playing());
        assert_eq!(ws.in_flight_media_dispatches(), 0);
        assert!(ws.last_error().is_none());
        let dialog = ws.export_dialog_state();
        assert_eq!(dialog.active_job_id, None);
        assert!(!dialog.is_job_running());
        let prog = dialog
            .job_progress
            .as_ref()
            .expect("cancelled export must report terminal JobProgressUpdated");
        assert_eq!(prog.job_id, cancelled_job_id);
        assert_eq!(prog.status, JobStatus::Cancelled);
        assert_eq!(prog.stage, JobStage::Cancelled);
        assert!(prog.output_paths.is_empty());
    });

    // 5. Run a real completed export, then dispatch a late CancelJob for that completed job ID
    //    and confirm the completed progress is never clobbered by a fabricated Cancelled event.
    gated_bridge.disarm_gate();
    let completed_out_path = tmp.path("completed_master_24.wav");
    view.update(vcx, |ws, cx| {
        ws.set_export_output_path(completed_out_path.clone(), cx);
    });
    vcx.run_until_parked();

    let completed_job_id = view
        .update(vcx, |ws, cx| ws.start_export(cx))
        .expect("start second real export after cancellation");
    wait_for_workspace_media_idle(&view, vcx);

    assert!(
        completed_out_path.is_file(),
        "expected completed export file at {}",
        completed_out_path.display()
    );
    view.read_with(vcx, |ws, _| {
        let dialog = ws.export_dialog_state();
        assert_eq!(dialog.active_job_id, None);
        let prog = dialog
            .job_progress
            .as_ref()
            .expect("completed export progress");
        assert_eq!(prog.job_id, completed_job_id);
        assert_eq!(prog.status, JobStatus::Completed);
        assert_eq!(
            prog.output_paths.as_ref(),
            std::slice::from_ref(&completed_out_path)
        );
    });

    view.update(vcx, |ws, cx| {
        ws.dispatch_project_command(
            ProjectCommand::CancelJob {
                job_id: completed_job_id,
            },
            cx,
        );
    });
    vcx.run_until_parked();

    view.read_with(vcx, |ws, _| {
        assert!(ws.last_error().is_none());
        let prog = ws
            .export_dialog_state()
            .job_progress
            .as_ref()
            .expect("completed export progress preserved after late CancelJob");
        assert_eq!(prog.job_id, completed_job_id);
        assert_eq!(prog.status, JobStatus::Completed);
        assert_eq!(prog.stage, JobStage::Completed);
        assert_eq!(
            prog.output_paths.as_ref(),
            std::slice::from_ref(&completed_out_path)
        );
    });
}
