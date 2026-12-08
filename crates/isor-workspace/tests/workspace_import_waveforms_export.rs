use std::path::PathBuf;
use std::sync::Arc;

use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext, px, size};
use isor_core::{Tick, TrackId};
use isor_protocol::{
    ExportFormat, JobKind, JobProgress, JobStage, JobStatus, MockStudioBackend, ProjectCommand,
    SessionViewSnapshot, StudioBackendHandle, TrackKind, TrackSnapshot, WavBitDepth,
};
use isor_timeline_ui::{audio_clip_selector, waveform_element_selector};
use isor_workspace::{
    DEFAULT_WORKSPACE_WINDOW_HEIGHT_PX, DEFAULT_WORKSPACE_WINDOW_WIDTH_PX,
    EXPORT_CANCEL_BTN_SELECTOR, EXPORT_CLOSE_BTN_SELECTOR, EXPORT_DIALOG_SELECTOR,
    EXPORT_FMT_FLAC_24_SELECTOR, EXPORT_FMT_MIDI_1_SELECTOR, EXPORT_FMT_STEMS_WAV_SELECTOR,
    EXPORT_FMT_WAV_24_SELECTOR, EXPORT_FMT_WAV_32_SELECTOR, EXPORT_PROGRESS_BAR_SELECTOR,
    EXPORT_PROGRESS_STAGE_SELECTOR, EXPORT_SR_48000_SELECTOR, EXPORT_SR_96000_SELECTOR,
    EXPORT_START_BTN_SELECTOR, EXPORT_STEMS_BIT_DEPTH_SELECTOR, EXPORT_STEMS_MASTER_BUS_SELECTOR,
    InspectorTab, IsorWorkspace, TOP_EXPORT_BTN_SELECTOR, register_workspace_keybindings,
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
    vcx.run_until_parked();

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
