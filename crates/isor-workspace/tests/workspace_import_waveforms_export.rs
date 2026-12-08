use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext, px, size};
use isor_core::{Tick, TrackId};
use isor_protocol::{
    BackendEvent, CrewChatRequest, ExportFormat, JobId, JobKind, JobProgress, JobStage, JobStatus,
    MockStudioBackend, ProjectCommand, ProtocolError, RealtimeTelemetryReader, SessionViewSnapshot,
    StudioBackendHandle, TrackKind, TrackSnapshot, TurnId, WavBitDepth, async_channel,
};
use isor_timeline_ui::{audio_clip_selector, waveform_element_selector};
use isor_workspace::{
    DEFAULT_COMMAND_QUEUE_CAPACITY, DEFAULT_WORKSPACE_WINDOW_HEIGHT_PX,
    DEFAULT_WORKSPACE_WINDOW_WIDTH_PX, EXPORT_CANCEL_BTN_SELECTOR, EXPORT_CLOSE_BTN_SELECTOR,
    EXPORT_DIALOG_SELECTOR, EXPORT_FMT_FLAC_24_SELECTOR, EXPORT_FMT_MIDI_1_SELECTOR,
    EXPORT_FMT_STEMS_WAV_SELECTOR, EXPORT_FMT_WAV_24_SELECTOR, EXPORT_FMT_WAV_32_SELECTOR,
    EXPORT_PROGRESS_BAR_SELECTOR, EXPORT_PROGRESS_STAGE_SELECTOR, EXPORT_SR_48000_SELECTOR,
    EXPORT_SR_96000_SELECTOR, EXPORT_START_BTN_SELECTOR, EXPORT_STEMS_BIT_DEPTH_SELECTOR,
    EXPORT_STEMS_MASTER_BUS_SELECTOR, InspectorTab, IsorWorkspace, TOP_EXPORT_BTN_SELECTOR,
    register_workspace_keybindings,
};

fn fixture_workspace_snapshot() -> SessionViewSnapshot {
    let mut snap = SessionViewSnapshot::default();
    let audio_trk = TrackSnapshot::new(
        TrackId::new("trk_audio").expect("valid track id"),
        "Lead Vocal",
        TrackKind::Audio,
    )
    .expect("valid audio track");
    let midi_trk = TrackSnapshot::new(
        TrackId::new("trk_keys").expect("valid track id"),
        "Rhodes",
        TrackKind::Midi,
    )
    .expect("valid midi track");
    snap.tracks = Arc::from([Arc::new(audio_trk), Arc::new(midi_trk)]);
    snap
}

fn mount_workspace(
    cx: &mut TestAppContext,
    initial: SessionViewSnapshot,
) -> (
    Arc<MockStudioBackend>,
    Entity<IsorWorkspace>,
    &mut VisualTestContext,
) {
    cx.update(register_workspace_keybindings);
    let backend = Arc::new(MockStudioBackend::new(initial.clone()));
    let backend_for_view = Arc::clone(&backend);
    let (view, vcx) = cx.add_window_view(move |window, cx| {
        IsorWorkspace::from_arc(backend_for_view, initial, window, cx)
    });
    vcx.simulate_resize(size(
        px(DEFAULT_WORKSPACE_WINDOW_WIDTH_PX),
        px(DEFAULT_WORKSPACE_WINDOW_HEIGHT_PX),
    ));
    vcx.run_until_parked();
    (backend, view, vcx)
}

fn click_selector(vcx: &mut VisualTestContext, selector: &'static str) {
    let bounds = vcx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("expected selector '{selector}' to be painted"));
    vcx.simulate_click(bounds.center(), Modifiers::default());
    vcx.run_until_parked();
}

fn wait_for_media_idle(view: &Entity<IsorWorkspace>, vcx: &mut VisualTestContext) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while view.read_with(vcx, |ws, _| ws.in_flight_media_dispatches() > 0) {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for in-flight media dispatches to finish"
        );
        std::thread::yield_now();
        std::thread::sleep(Duration::from_millis(1));
    }
    vcx.run_until_parked();
}

#[gpui::test]
fn workspace_imports_audio_and_midi_and_renders_waveforms_across_zoom_scales(
    cx: &mut TestAppContext,
) {
    let (backend, view, vcx) = mount_workspace(cx, fixture_workspace_snapshot());

    // Import mixed audio (.wav), MIDI (.mid), and unsupported (.txt) paths via background executor.
    view.update(vcx, |ws, cx| {
        ws.import_media_paths(
            vec![
                PathBuf::from("/samples/lead_vocal.wav"),
                PathBuf::from("/samples/rhodes_voicing.mid"),
                PathBuf::from("/samples/ignore_me.txt"),
            ],
            Some(TrackId::new("trk_audio").expect("tid")),
            Tick::ZERO,
            cx,
        );
    });
    wait_for_media_idle(&view, vcx);

    let recorded_imports = backend.recorded_import_jobs();
    assert_eq!(
        recorded_imports.len(),
        2,
        "unsupported .txt must be filtered out; only .wav and .mid should dispatch"
    );
    assert_eq!(
        recorded_imports[0]
            .target_track_id
            .as_ref()
            .map(TrackId::as_str),
        Some("trk_audio"),
        "audio file targeting Audio track preserves target_track_id"
    );
    assert_eq!(
        recorded_imports[1].target_track_id, None,
        "MIDI file dropped onto Audio track resolves to None so backend creates a MIDI track"
    );

    let (audio_clip_id, probe) = view.read_with(vcx, |ws, _| {
        let import_prog = ws
            .last_import_progress()
            .expect("import progress received from backend");
        assert_eq!(import_prog.status, JobStatus::Completed);
        assert!((import_prog.fraction - 1.0).abs() < 1e-4);

        let audio_trk = ws
            .snapshot()
            .tracks
            .iter()
            .find(|t| t.id.as_str() == "trk_audio")
            .expect("audio track exists");
        let clip = audio_trk.audio_clips.first().expect("audio clip imported");
        assert!(clip.waveform.is_some());
        (clip.id.clone(), Arc::clone(ws.waveform_paint_probe()))
    });

    assert_eq!(
        audio_clip_selector(&TrackId::new("trk_audio").expect("tid"), &audio_clip_id),
        "timeline-audio-clip-trk_audio-clip_audio_1"
    );
    assert_eq!(
        waveform_element_selector(&TrackId::new("trk_audio").expect("tid"), &audio_clip_id),
        "timeline-waveform-trk_audio-clip_audio_1"
    );

    // Zoom level 1: 24.0 px/bar (coarsest mipmap level 4096).
    view.update(vcx, |ws, cx| ws.set_pixels_per_bar(24.0, cx));
    vcx.run_until_parked();
    let cols_24 = probe.last_columns_painted();
    let bucket_24 = probe.last_frames_per_bucket();
    assert_eq!(bucket_24, 4096, "24 px/bar should select 4096-frame mipmap");
    assert!(cols_24 > 0);

    // Zoom level 2: 96.0 px/bar (finer mipmap level).
    view.update(vcx, |ws, cx| ws.set_pixels_per_bar(96.0, cx));
    vcx.run_until_parked();
    let cols_96 = probe.last_columns_painted();
    let bucket_96 = probe.last_frames_per_bucket();
    assert!(cols_96 > cols_24, "cols_96={cols_96} > cols_24={cols_24}");
    assert!(
        bucket_96 < bucket_24,
        "bucket_96={bucket_96} < bucket_24={bucket_24}"
    );

    // Zoom level 3: 384.0 px/bar (finest mipmap level).
    view.update(vcx, |ws, cx| ws.set_pixels_per_bar(384.0, cx));
    vcx.run_until_parked();
    let cols_384 = probe.last_columns_painted();
    let bucket_384 = probe.last_frames_per_bucket();
    assert!(
        cols_384 > cols_96,
        "cols_384={cols_384} > cols_96={cols_96}"
    );
    assert!(bucket_384 <= bucket_96 && bucket_384 <= 256);

    assert!(
        vcx.debug_bounds("timeline-audio-clip-trk_audio-clip_audio_1")
            .is_some()
    );
    assert!(
        vcx.debug_bounds("timeline-waveform-trk_audio-clip_audio_1")
            .is_some()
    );

    // Clicking an audio clip selects it without forcing the Piano Roll tab open.
    view.update(vcx, |ws, cx| ws.set_inspector_tab(InspectorTab::Mixer, cx));
    vcx.run_until_parked();
    click_selector(vcx, "timeline-audio-clip-trk_audio-clip_audio_1");
    view.read_with(vcx, |ws, _| {
        assert_eq!(
            ws.selected_track_id().map(TrackId::as_str),
            Some("trk_audio")
        );
        assert_eq!(
            ws.selected_clip_id().map(|c| c.as_str()),
            Some("clip_audio_1")
        );
        assert_eq!(ws.active_inspector_tab(), InspectorTab::Mixer);
    });
}

#[gpui::test]
fn export_dialog_cmd_shift_e_format_switching_live_progress_and_cancel(cx: &mut TestAppContext) {
    let (backend, view, vcx) = mount_workspace(cx, fixture_workspace_snapshot());
    backend.set_manual_job_stepping(true);

    // Initially closed.
    assert!(!view.read_with(vcx, |ws, _| ws.is_export_dialog_open()));
    assert!(vcx.debug_bounds(EXPORT_DIALOG_SELECTOR).is_none());

    // Open via Cmd+Shift+E.
    vcx.simulate_keystrokes("cmd-shift-e");
    vcx.run_until_parked();
    assert!(view.read_with(vcx, |ws, _| ws.is_export_dialog_open()));
    assert!(vcx.debug_bounds(EXPORT_DIALOG_SELECTOR).is_some());
    assert!(vcx.debug_bounds(EXPORT_PROGRESS_BAR_SELECTOR).is_some());
    assert!(vcx.debug_bounds(EXPORT_PROGRESS_STAGE_SELECTOR).is_some());

    // Close via Escape.
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    assert!(!view.read_with(vcx, |ws, _| ws.is_export_dialog_open()));

    // Open via Zone 1 [Export] button.
    click_selector(vcx, TOP_EXPORT_BTN_SELECTOR);
    assert!(view.read_with(vcx, |ws, _| ws.is_export_dialog_open()));

    // Switch through all 5 formats.
    click_selector(vcx, EXPORT_FMT_WAV_32_SELECTOR);
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.export_dialog_state().format),
        ExportFormat::MasterWav {
            bit_depth: WavBitDepth::Float32
        }
    );

    click_selector(vcx, EXPORT_FMT_FLAC_24_SELECTOR);
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.export_dialog_state().format),
        ExportFormat::MasterFlac24
    );

    click_selector(vcx, EXPORT_FMT_STEMS_WAV_SELECTOR);
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.export_dialog_state().format),
        ExportFormat::StemsWav {
            bit_depth: WavBitDepth::Pcm24,
            include_master_bus: true,
        }
    );

    // Toggle stems options.
    click_selector(vcx, EXPORT_STEMS_MASTER_BUS_SELECTOR);
    click_selector(vcx, EXPORT_STEMS_BIT_DEPTH_SELECTOR);
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.export_dialog_state().format),
        ExportFormat::StemsWav {
            bit_depth: WavBitDepth::Float32,
            include_master_bus: false,
        }
    );

    click_selector(vcx, EXPORT_FMT_MIDI_1_SELECTOR);
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.export_dialog_state().format),
        ExportFormat::StandardMidiFormat1
    );

    click_selector(vcx, EXPORT_FMT_WAV_24_SELECTOR);
    click_selector(vcx, EXPORT_SR_96000_SELECTOR);
    assert_eq!(
        view.read_with(vcx, |ws, _| (
            ws.export_dialog_state().format,
            ws.export_dialog_state().sample_rate
        )),
        (
            ExportFormat::MasterWav {
                bit_depth: WavBitDepth::Pcm24
            },
            96_000
        )
    );
    click_selector(vcx, EXPORT_SR_48000_SELECTOR);

    // Start Export #1 (Master FLAC 24-bit) and step progress 0.25 -> 0.75 -> 1.00.
    click_selector(vcx, EXPORT_FMT_FLAC_24_SELECTOR);
    click_selector(vcx, EXPORT_START_BTN_SELECTOR);
    wait_for_media_idle(&view, vcx);

    let jobs_after_start = backend.recorded_export_jobs();
    assert_eq!(jobs_after_start.len(), 1);
    let job1_id = jobs_after_start[0].job_id;
    assert_eq!(jobs_after_start[0].format, ExportFormat::MasterFlac24);
    assert_eq!(jobs_after_start[0].sample_rate, 48_000);

    view.read_with(vcx, |ws, _| {
        let state = ws.export_dialog_state();
        assert!(state.is_job_running());
        let prog = state.job_progress.as_ref().expect("initial 0.25 progress");
        assert_eq!(prog.status, JobStatus::Running);
        assert!((prog.fraction - 0.25).abs() < 1e-4);
    });

    // Push intermediate 0.75 progress.
    let mid_prog = JobProgress::new(
        job1_id,
        JobKind::Export,
        JobStatus::Running,
        JobStage::EncodingOutput,
        75,
        100,
        0.75,
        "Encoding 24-bit FLAC",
        Vec::<PathBuf>::new(),
    )
    .expect("valid mid progress");
    backend.emit_job_progress(mid_prog).expect("emit progress");
    vcx.run_until_parked();

    view.read_with(vcx, |ws, _| {
        let state = ws.export_dialog_state();
        let prog = state.job_progress.as_ref().expect("0.75 progress");
        assert_eq!(prog.stage, JobStage::EncodingOutput);
        assert!((prog.fraction - 0.75).abs() < 1e-4);
        assert!(state.formatted_progress_readout().contains("75%"));
    });

    // Complete job #1 -> 1.00.
    backend
        .complete_pending_job(job1_id)
        .expect("complete job 1");
    vcx.run_until_parked();

    view.read_with(vcx, |ws, _| {
        let state = ws.export_dialog_state();
        assert!(!state.is_job_running());
        let prog = state.job_progress.as_ref().expect("completed progress");
        assert_eq!(prog.status, JobStatus::Completed);
        assert!((prog.fraction - 1.0).abs() < 1e-4);
        assert!(state.formatted_progress_readout().contains("100%"));
    });

    // Start Export #2 (Stems WAV) and cancel it mid-flight via [Cancel] button.
    click_selector(vcx, EXPORT_FMT_STEMS_WAV_SELECTOR);
    click_selector(vcx, EXPORT_START_BTN_SELECTOR);
    wait_for_media_idle(&view, vcx);
    let jobs_after_second = backend.recorded_export_jobs();
    assert_eq!(jobs_after_second.len(), 2);
    let job2_id = jobs_after_second[1].job_id;
    assert!(view.read_with(vcx, |ws, _| ws.export_dialog_state().is_job_running()));

    click_selector(vcx, EXPORT_CANCEL_BTN_SELECTOR);

    assert!(
        backend.cancelled_job_ids().contains(&job2_id),
        "Cancel button must dispatch ProjectCommand::CancelJob"
    );
    view.read_with(vcx, |ws, _| {
        let state = ws.export_dialog_state();
        assert!(!state.is_job_running());
        let prog = state.job_progress.as_ref().expect("cancelled progress");
        assert_eq!(prog.status, JobStatus::Cancelled);
        assert_eq!(prog.stage, JobStage::Cancelled);
    });

    // Close button closes dialog cleanly.
    click_selector(vcx, EXPORT_CLOSE_BTN_SELECTOR);
    assert!(!view.read_with(vcx, |ws, _| ws.is_export_dialog_open()));
}

#[gpui::test]
fn escape_closes_export_dialog_without_reverting_pending_preview(cx: &mut TestAppContext) {
    let (backend, view, vcx) = mount_workspace(cx, fixture_workspace_snapshot());
    backend
        .send_command(ProjectCommand::BeginPreview {
            summary: "Pending crew mix polish".to_owned(),
        })
        .expect("begin preview");
    vcx.run_until_parked();
    assert!(view.read_with(vcx, |ws, _| ws.has_sticky_ab_bar()));

    vcx.simulate_keystrokes("cmd-shift-e");
    vcx.run_until_parked();
    assert!(view.read_with(vcx, |ws, _| ws.is_export_dialog_open()));

    // First Escape closes Export dialog, preserving the pending AI preview.
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    view.read_with(vcx, |ws, _| {
        assert!(!ws.is_export_dialog_open());
        assert!(
            ws.has_sticky_ab_bar(),
            "Escape while ExportDialog is open must not revert pending A/B preview"
        );
    });
}

#[derive(Default)]
struct GatedExportState {
    export_started: Option<JobId>,
    set_playing_seen_while_export_blocked: bool,
    cancelled_job_id: Option<JobId>,
    export_aborted_cleanly: bool,
}

#[derive(Clone)]
struct GatedExportBackend {
    inner: MockStudioBackend,
    gate: Arc<(Mutex<GatedExportState>, Condvar)>,
}

impl GatedExportBackend {
    fn new(initial: SessionViewSnapshot) -> Self {
        Self {
            inner: MockStudioBackend::new(initial),
            gate: Arc::new((Mutex::new(GatedExportState::default()), Condvar::new())),
        }
    }

    fn wait_until_export_in_flight(&self) -> JobId {
        let (lock, cvar) = &*self.gate;
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut guard = lock.lock().expect("gate lock");
        while guard.export_started.is_none() {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .expect("timed out waiting for ExportMedia to enter media worker");
            let (next_guard, _) = cvar.wait_timeout(guard, remaining).expect("condvar wait");
            guard = next_guard;
        }
        guard.export_started.expect("export started")
    }

    fn set_playing_seen_while_export_blocked(&self) -> bool {
        self.gate
            .0
            .lock()
            .expect("gate lock")
            .set_playing_seen_while_export_blocked
    }

    fn export_aborted_cleanly(&self) -> bool {
        self.gate
            .0
            .lock()
            .expect("gate lock")
            .export_aborted_cleanly
    }
}

impl StudioBackendHandle for GatedExportBackend {
    fn telemetry(&self) -> Arc<dyn RealtimeTelemetryReader> {
        self.inner.telemetry()
    }

    fn send_command(&self, cmd: ProjectCommand) -> Result<(), ProtocolError> {
        match cmd {
            ProjectCommand::ExportMedia(job) => {
                let job_id = job.job_id;
                let running = JobProgress::new(
                    job_id,
                    JobKind::Export,
                    JobStatus::Running,
                    JobStage::RenderingAudio,
                    25,
                    100,
                    0.25,
                    "Rendering offline master",
                    Vec::<PathBuf>::new(),
                )
                .expect("valid running progress");
                self.inner.emit_job_progress(running)?;

                let (lock, cvar) = &*self.gate;
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut guard = lock.lock().expect("gate lock");
                guard.export_started = Some(job_id);
                cvar.notify_all();

                while guard.cancelled_job_id != Some(job_id) {
                    let remaining = deadline
                        .checked_duration_since(Instant::now())
                        .expect("timed out waiting for CancelJob while ExportMedia blocked");
                    let (next_guard, _) =
                        cvar.wait_timeout(guard, remaining).expect("condvar wait");
                    guard = next_guard;
                }
                guard.export_aborted_cleanly = true;
                drop(guard);

                let cancelled = JobProgress::new(
                    job_id,
                    JobKind::Export,
                    JobStatus::Cancelled,
                    JobStage::Cancelled,
                    25,
                    100,
                    0.25,
                    "Export cancelled mid-flight",
                    Vec::<PathBuf>::new(),
                )
                .expect("valid cancelled progress");
                self.inner.emit_job_progress(cancelled)?;
                Ok(())
            }
            ProjectCommand::CancelJob { job_id } => {
                let (lock, cvar) = &*self.gate;
                let mut guard = lock.lock().expect("gate lock");
                assert_eq!(
                    guard.export_started,
                    Some(job_id),
                    "CancelJob must arrive while ExportMedia is mid-flight"
                );
                assert!(
                    !guard.export_aborted_cleanly,
                    "ExportMedia must still be blocked when CancelJob arrives"
                );
                guard.cancelled_job_id = Some(job_id);
                cvar.notify_all();
                Ok(())
            }
            ProjectCommand::SetPlaying(true) => {
                {
                    let mut guard = self.gate.0.lock().expect("gate lock");
                    if guard.export_started.is_some() && !guard.export_aborted_cleanly {
                        guard.set_playing_seen_while_export_blocked = true;
                    }
                }
                self.inner.send_command(ProjectCommand::SetPlaying(true))
            }
            other => self.inner.send_command(other),
        }
    }

    fn submit_chat_turn(&self, req: CrewChatRequest) -> Result<TurnId, ProtocolError> {
        self.inner.submit_chat_turn(req)
    }

    fn subscribe_events(&self) -> async_channel::Receiver<BackendEvent> {
        self.inner.subscribe_events()
    }
}

#[gpui::test]
fn export_media_does_not_head_of_line_block_transport_or_cancel(cx: &mut TestAppContext) {
    cx.update(register_workspace_keybindings);
    let initial = fixture_workspace_snapshot();
    let backend = Arc::new(GatedExportBackend::new(initial.clone()));
    let backend_for_view = Arc::clone(&backend);
    let (view, vcx) = cx.add_window_view(move |window, cx| {
        IsorWorkspace::from_arc(backend_for_view, initial, window, cx)
    });
    vcx.simulate_resize(size(
        px(DEFAULT_WORKSPACE_WINDOW_WIDTH_PX),
        px(DEFAULT_WORKSPACE_WINDOW_HEIGHT_PX),
    ));
    vcx.run_until_parked();

    // Open Export dialog and start a long-running blocked ExportMedia job on the media thread.
    view.update(vcx, |ws, cx| ws.open_export_dialog(cx));
    vcx.run_until_parked();
    let started_job_id = view
        .update(vcx, |ws, cx| ws.start_export(cx))
        .expect("export job enqueued");

    let blocked_job_id = backend.wait_until_export_in_flight();
    assert_eq!(blocked_job_id, started_job_id);
    vcx.run_until_parked();

    view.read_with(vcx, |ws, _| {
        assert!(ws.has_in_flight_media_dispatch());
        assert_eq!(ws.in_flight_media_dispatches(), 1);
        assert!(ws.export_dialog_state().is_job_running());
        assert_eq!(ws.export_dialog_state().active_job_id, Some(started_job_id));
    });

    // While ExportMedia is blocked, dispatch a control-plane command (`SetPlaying(true)`).
    view.update(vcx, |ws, cx| {
        ws.dispatch_project_command(ProjectCommand::SetPlaying(true), cx);
    });
    vcx.run_until_parked();

    assert!(
        backend.set_playing_seen_while_export_blocked(),
        "SetPlaying(true) must execute on control-plane lane while ExportMedia is blocked"
    );
    view.read_with(vcx, |ws, _| {
        assert!(
            ws.is_playing(),
            "workspace snapshot must reflect SetPlaying(true)"
        );
        assert!(
            ws.has_in_flight_media_dispatch(),
            "ExportMedia should still be blocked mid-flight"
        );
    });

    // Now click/dispatch Cancel on the out-of-band cancellation lane while ExportMedia is blocked.
    let cancelled = view.update(vcx, |ws, cx| ws.cancel_active_export(cx));
    assert!(cancelled, "cancel_active_export must enqueue CancelJob");
    vcx.run_until_parked();
    wait_for_media_idle(&view, vcx);

    assert!(
        backend.export_aborted_cleanly(),
        "ExportMedia worker must receive mid-flight CancelJob and abort cleanly"
    );
    view.read_with(vcx, |ws, _| {
        assert!(!ws.has_in_flight_media_dispatch());
        assert_eq!(ws.in_flight_media_dispatches(), 0);
        let dialog = ws.export_dialog_state();
        assert!(!dialog.is_job_running());
        assert_eq!(dialog.active_job_id, None);
        let prog = dialog
            .job_progress
            .as_ref()
            .expect("terminal cancelled progress");
        assert_eq!(prog.status, JobStatus::Cancelled);
        assert_eq!(prog.stage, JobStage::Cancelled);
    });
}

#[derive(Clone)]
struct FailingExportBackend {
    inner: MockStudioBackend,
    error_message: String,
}

impl FailingExportBackend {
    fn new(initial: SessionViewSnapshot, error_message: impl Into<String>) -> Self {
        Self {
            inner: MockStudioBackend::new(initial),
            error_message: error_message.into(),
        }
    }
}

impl StudioBackendHandle for FailingExportBackend {
    fn telemetry(&self) -> Arc<dyn RealtimeTelemetryReader> {
        self.inner.telemetry()
    }

    fn send_command(&self, cmd: ProjectCommand) -> Result<(), ProtocolError> {
        match cmd {
            ProjectCommand::ExportMedia(_) => {
                // Intentionally return Err without emitting any terminal JobProgressUpdated event.
                Err(ProtocolError::Persistence(self.error_message.clone()))
            }
            other => self.inner.send_command(other),
        }
    }

    fn submit_chat_turn(&self, req: CrewChatRequest) -> Result<TurnId, ProtocolError> {
        self.inner.submit_chat_turn(req)
    }

    fn subscribe_events(&self) -> async_channel::Receiver<BackendEvent> {
        self.inner.subscribe_events()
    }
}

#[gpui::test]
fn export_early_backend_error_clears_active_job_id_and_unlocks_dialog(cx: &mut TestAppContext) {
    cx.update(register_workspace_keybindings);
    let initial = fixture_workspace_snapshot();
    let backend = Arc::new(FailingExportBackend::new(
        initial.clone(),
        "export target directory is read-only",
    ));
    let backend_for_view = Arc::clone(&backend);
    let (view, vcx) = cx.add_window_view(move |window, cx| {
        IsorWorkspace::from_arc(backend_for_view, initial, window, cx)
    });
    vcx.simulate_resize(size(
        px(DEFAULT_WORKSPACE_WINDOW_WIDTH_PX),
        px(DEFAULT_WORKSPACE_WINDOW_HEIGHT_PX),
    ));
    vcx.run_until_parked();

    view.update(vcx, |ws, cx| ws.open_export_dialog(cx));
    vcx.run_until_parked();

    let job_id = view
        .update(vcx, |ws, cx| ws.start_export(cx))
        .expect("export job enqueued");
    wait_for_media_idle(&view, vcx);

    view.read_with(vcx, |ws, _| {
        assert_eq!(ws.in_flight_media_dispatches(), 0);
        assert!(
            ws.last_error()
                .is_some_and(|e| e.contains("export target directory is read-only")),
            "expected last_error to capture early export failure, got {:?}",
            ws.last_error()
        );
        let dialog = ws.export_dialog_state();
        assert_eq!(
            dialog.active_job_id, None,
            "early ExportMedia Err must clear active_job_id"
        );
        assert!(
            !dialog.is_job_running(),
            "Export dialog controls must unlock after early backend Err"
        );
        let prog = dialog
            .job_progress
            .as_ref()
            .expect("synthesized terminal Failed progress");
        assert_eq!(prog.job_id, job_id);
        assert_eq!(prog.status, JobStatus::Failed);
        assert_eq!(prog.stage, JobStage::Failed);
        assert!(dialog.formatted_progress_readout().contains("Failed"));
    });

    // Verify Export dialog controls are unlocked and accept format changes again.
    view.update(vcx, |ws, cx| {
        ws.set_export_format(ExportFormat::MasterFlac24, cx);
    });
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.export_dialog_state().format),
        ExportFormat::MasterFlac24
    );
}

#[derive(Default)]
struct GatedImportState {
    first_import_entered: bool,
    release_all: bool,
}

#[derive(Clone)]
struct GatedImportBackend {
    inner: MockStudioBackend,
    gate: Arc<(Mutex<GatedImportState>, Condvar)>,
}

impl GatedImportBackend {
    fn new(initial: SessionViewSnapshot) -> Self {
        Self {
            inner: MockStudioBackend::new(initial),
            gate: Arc::new((Mutex::new(GatedImportState::default()), Condvar::new())),
        }
    }

    fn wait_until_first_import_blocked(&self) {
        let (lock, cvar) = &*self.gate;
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut guard = lock.lock().expect("gate lock");
        while !guard.first_import_entered {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .expect("timed out waiting for ImportMedia to block media thread");
            let (next_guard, _) = cvar.wait_timeout(guard, remaining).expect("condvar wait");
            guard = next_guard;
        }
    }

    fn release_all(&self) {
        let (lock, cvar) = &*self.gate;
        let mut guard = lock.lock().expect("gate lock");
        guard.release_all = true;
        cvar.notify_all();
    }
}

impl StudioBackendHandle for GatedImportBackend {
    fn telemetry(&self) -> Arc<dyn RealtimeTelemetryReader> {
        self.inner.telemetry()
    }

    fn send_command(&self, cmd: ProjectCommand) -> Result<(), ProtocolError> {
        match cmd {
            ProjectCommand::ImportMedia(_) => {
                let (lock, cvar) = &*self.gate;
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut guard = lock.lock().expect("gate lock");
                guard.first_import_entered = true;
                cvar.notify_all();
                while !guard.release_all {
                    let remaining = deadline
                        .checked_duration_since(Instant::now())
                        .expect("timed out waiting for import gate release");
                    let (next_guard, _) =
                        cvar.wait_timeout(guard, remaining).expect("condvar wait");
                    guard = next_guard;
                }
                Ok(())
            }
            other => self.inner.send_command(other),
        }
    }

    fn submit_chat_turn(&self, req: CrewChatRequest) -> Result<TurnId, ProtocolError> {
        self.inner.submit_chat_turn(req)
    }

    fn subscribe_events(&self) -> async_channel::Receiver<BackendEvent> {
        self.inner.subscribe_events()
    }
}

#[gpui::test]
fn export_start_keeps_active_job_none_when_media_queue_is_full(cx: &mut TestAppContext) {
    cx.update(register_workspace_keybindings);
    let initial = fixture_workspace_snapshot();
    let backend = Arc::new(GatedImportBackend::new(initial.clone()));
    let backend_for_view = Arc::clone(&backend);
    let (view, vcx) = cx.add_window_view(move |window, cx| {
        IsorWorkspace::from_arc(backend_for_view, initial, window, cx)
    });
    vcx.run_until_parked();

    // Block the media worker thread with 1 ImportMedia job.
    view.update(vcx, |ws, cx| {
        ws.import_media_paths(
            vec![PathBuf::from("/samples/blocker.wav")],
            None,
            Tick::ZERO,
            cx,
        );
    });
    backend.wait_until_first_import_blocked();

    // Fill all DEFAULT_COMMAND_QUEUE_CAPACITY slots in `media_tx`.
    let filler_paths: Vec<PathBuf> = (0..DEFAULT_COMMAND_QUEUE_CAPACITY)
        .map(|i| PathBuf::from(format!("/samples/queued_{i}.wav")))
        .collect();
    view.update(vcx, |ws, cx| {
        ws.import_media_paths(filler_paths, None, Tick::ZERO, cx);
    });
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.in_flight_media_dispatches()),
        DEFAULT_COMMAND_QUEUE_CAPACITY + 1
    );

    // Attempting start_export while `media_tx` is full must fail cleanly without locking dialog.
    let started = view.update(vcx, |ws, cx| ws.start_export(cx));
    assert_eq!(started, None);
    view.read_with(vcx, |ws, _| {
        assert_eq!(ws.export_dialog_state().active_job_id, None);
        assert!(!ws.export_dialog_state().is_job_running());
        assert!(
            ws.last_error()
                .is_some_and(|e| e.contains("media command queue unavailable"))
        );
        assert_eq!(
            ws.in_flight_media_dispatches(),
            DEFAULT_COMMAND_QUEUE_CAPACITY + 1,
            "failed media_tx.try_send must immediately roll back in_flight_media_jobs"
        );
    });

    backend.release_all();
    wait_for_media_idle(&view, vcx);
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.in_flight_media_dispatches()),
        0
    );
}
