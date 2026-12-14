use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use gpui::{
    Bounds, Entity, Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels,
    Point, TestAppContext, VisualTestContext, px, size,
};
use isor_core::TrackId;
use isor_mixer_ui::{
    DRUM_PAD_GRID_SELECTOR, drum_pad_cell_selector, drum_pad_clear_selector, drum_pad_display_label,
};
use isor_protocol::{
    BackendEvent, CatalogIndexStatus, CrewChatRequest, DEFAULT_DRUM_PAD_LABELS, DRUM_PAD_COUNT,
    JobId, MockStudioBackend, ProjectCommand, ProtocolError, RealtimeTelemetryReader,
    SampleCatalogState, SampleCategory, SessionViewSnapshot, SpectralBrightness,
    StudioBackendHandle, TrackKind, TrackSnapshot, TurnId, async_channel,
};
use isor_workspace::{
    DEFAULT_WORKSPACE_WINDOW_HEIGHT_PX, DEFAULT_WORKSPACE_WINDOW_WIDTH_PX, InspectorTab,
    IsorWorkspace, MAX_SELECTOR_SAMPLE_FOLDERS, MAX_SELECTOR_SAMPLE_RESULTS,
    SAMPLE_BROWSER_ADD_FOLDER_BTN_SELECTOR, SAMPLE_BROWSER_CATEGORY_ALL_SELECTOR,
    SAMPLE_BROWSER_FOLDER_INPUT_SELECTOR, SAMPLE_BROWSER_PROGRESS_BAR_SELECTOR,
    SAMPLE_BROWSER_RESCAN_BTN_SELECTOR, SAMPLE_BROWSER_ROOT_SELECTOR,
    SAMPLE_BROWSER_SEARCH_INPUT_SELECTOR, SAMPLE_BROWSER_STATUS_SELECTOR,
    SAMPLE_BROWSER_STOP_AUDITION_BTN_SELECTOR, SAMPLE_BROWSER_TARGET_PAD_NEXT_SELECTOR,
    SAMPLE_BROWSER_TARGET_PAD_PREV_SELECTOR, SAMPLE_BROWSER_TARGET_PAD_READOUT_SELECTOR,
    TOP_SAMPLES_BTN_SELECTOR, ToggleSampleBrowser, format_sample_bpm,
    format_sample_brightness_badge, format_sample_lufs, format_target_pad_label,
    register_workspace_keybindings, sample_browser_assign_btn_selector,
    sample_browser_audition_btn_selector, sample_browser_brightness_badge_selector,
    sample_browser_category_selector, sample_browser_drag_handle_selector,
    sample_browser_folder_row_selector, sample_browser_remove_folder_selector,
    sample_browser_result_row_selector,
};

fn build_sample_browser_snapshot() -> SessionViewSnapshot {
    let mut snap = SessionViewSnapshot::default();
    snap.transport.title = Arc::from("Sample Catalog Session");
    snap.transport.bpm = 120.0;

    let mut drums = TrackSnapshot::new(
        TrackId::new("trk_drums").expect("valid drum track id"),
        "BoomBap Drums",
        TrackKind::Midi,
    )
    .expect("valid drums track");
    drums.register_hint = Some(Arc::from("percussion"));
    let rhodes = TrackSnapshot::new(
        TrackId::new("trk_rhodes").expect("valid rhodes track id"),
        "Warm Rhodes",
        TrackKind::Midi,
    )
    .expect("valid rhodes track");

    snap.tracks = Arc::from([Arc::new(drums), Arc::new(rhodes)]);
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

fn center_of(bounds: Bounds<Pixels>) -> Point<Pixels> {
    bounds.center()
}

fn click_selector(vcx: &mut VisualTestContext, selector: &'static str) {
    let bounds = vcx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("expected selector '{selector}' to be painted"));
    vcx.simulate_click(center_of(bounds), Modifiers::default());
    vcx.run_until_parked();
}

fn simulate_drag_drop(
    vcx: &mut VisualTestContext,
    source_selector: &'static str,
    target_selector: &'static str,
) {
    let source_bounds = vcx
        .debug_bounds(source_selector)
        .unwrap_or_else(|| panic!("expected drag source selector '{source_selector}'"));
    let target_bounds = vcx
        .debug_bounds(target_selector)
        .unwrap_or_else(|| panic!("expected drop target selector '{target_selector}'"));
    let from = center_of(source_bounds);
    let to = center_of(target_bounds);

    vcx.simulate_event(MouseDownEvent {
        position: from,
        button: MouseButton::Left,
        modifiers: Modifiers::none(),
        click_count: 1,
        first_mouse: false,
    });
    vcx.simulate_event(MouseMoveEvent {
        position: to,
        pressed_button: Some(MouseButton::Left),
        modifiers: Modifiers::none(),
    });
    vcx.simulate_event(MouseUpEvent {
        position: to,
        button: MouseButton::Left,
        modifiers: Modifiers::none(),
        click_count: 1,
    });
    vcx.run_until_parked();
}

fn wait_for_media_idle(view: &Entity<IsorWorkspace>, vcx: &mut VisualTestContext) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while view.read_with(vcx, |ws, _| ws.in_flight_media_dispatches() > 0) {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for in-flight media/rescan dispatches to finish"
        );
        std::thread::yield_now();
        std::thread::sleep(Duration::from_millis(1));
    }
    vcx.run_until_parked();
}

#[gpui::test]
fn sample_browser_folder_manager_fts5_search_audition_escape_and_pad_assign(
    cx: &mut TestAppContext,
) {
    // 1. Pure formatting & selector bounds verification.
    assert_eq!(format_sample_bpm(Some(120.0)), Some("120 BPM".to_owned()));
    assert_eq!(format_sample_bpm(Some(124.5)), Some("124.5 BPM".to_owned()));
    assert_eq!(format_sample_bpm(Some(f64::NAN)), None);
    assert_eq!(format_sample_lufs(Some(-8.4)), Some("-8.4 LUFS".to_owned()));
    assert_eq!(format_sample_lufs(Some(f32::INFINITY)), None);
    assert_eq!(format_target_pad_label(0), "Pad 01 · Kick (C2)");
    assert_eq!(format_target_pad_label(2), "Pad 03 · Snare (D2)");
    assert_eq!(format_target_pad_label(15), "Pad 16 · Ride (D#3)");
    assert!(sample_browser_folder_row_selector(MAX_SELECTOR_SAMPLE_FOLDERS).is_none());
    assert!(sample_browser_remove_folder_selector(MAX_SELECTOR_SAMPLE_FOLDERS).is_none());
    assert!(sample_browser_result_row_selector(MAX_SELECTOR_SAMPLE_RESULTS).is_none());
    assert!(sample_browser_drag_handle_selector(MAX_SELECTOR_SAMPLE_RESULTS).is_none());
    assert!(sample_browser_audition_btn_selector(MAX_SELECTOR_SAMPLE_RESULTS).is_none());
    assert!(sample_browser_assign_btn_selector(MAX_SELECTOR_SAMPLE_RESULTS).is_none());
    assert!(sample_browser_brightness_badge_selector(MAX_SELECTOR_SAMPLE_RESULTS).is_none());

    let initial = build_sample_browser_snapshot();
    let drums_id = TrackId::new("trk_drums").expect("trk_drums");
    let rhodes_id = TrackId::new("trk_rhodes").expect("trk_rhodes");
    let (backend, view, vcx) = mount_workspace(cx, initial);

    // Ensure MacroRackAndDevices tab is active in Zone 3 and Sample Browser starts closed.
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.active_inspector_tab()),
        InspectorTab::MacroRackAndDevices
    );
    assert!(!view.read_with(vcx, |ws, _| ws.is_sample_browser_open()));
    assert!(vcx.debug_bounds(TOP_SAMPLES_BTN_SELECTOR).is_some());
    assert!(vcx.debug_bounds(SAMPLE_BROWSER_ROOT_SELECTOR).is_none());
    assert!(vcx.debug_bounds(DRUM_PAD_GRID_SELECTOR).is_some());

    // 2. Open Sample Browser via `ToggleSampleBrowser` action -> auto-queries initial catalog.
    vcx.dispatch_action(ToggleSampleBrowser);
    vcx.run_until_parked();
    assert!(view.read_with(vcx, |ws, _| ws.is_sample_browser_open()));
    assert!(vcx.debug_bounds(SAMPLE_BROWSER_ROOT_SELECTOR).is_some());
    assert!(
        vcx.debug_bounds(SAMPLE_BROWSER_SEARCH_INPUT_SELECTOR)
            .is_some()
    );
    assert!(
        vcx.debug_bounds(SAMPLE_BROWSER_FOLDER_INPUT_SELECTOR)
            .is_some()
    );
    assert!(
        vcx.debug_bounds(SAMPLE_BROWSER_ADD_FOLDER_BTN_SELECTOR)
            .is_some()
    );
    assert!(
        vcx.debug_bounds(SAMPLE_BROWSER_RESCAN_BTN_SELECTOR)
            .is_some()
    );
    assert!(
        vcx.debug_bounds(SAMPLE_BROWSER_STOP_AUDITION_BTN_SELECTOR)
            .is_some()
    );
    assert!(vcx.debug_bounds(SAMPLE_BROWSER_STATUS_SELECTOR).is_some());
    assert!(
        vcx.debug_bounds(SAMPLE_BROWSER_PROGRESS_BAR_SELECTOR)
            .is_some()
    );
    assert!(
        vcx.debug_bounds(SAMPLE_BROWSER_CATEGORY_ALL_SELECTOR)
            .is_some()
    );

    let initial_results = view.read_with(vcx, |ws, _| ws.sample_browser_state().results.clone());
    assert_eq!(
        initial_results.len(),
        5,
        "initial auto-query should load all 5 mock catalog samples"
    );
    // Verify brightness badges (`Dark`, `Warm`, `Bright`) and result row selectors are painted.
    for idx in 0..initial_results.len() {
        assert!(
            vcx.debug_bounds(sample_browser_result_row_selector(idx).expect("row sel"))
                .is_some()
        );
        assert!(
            vcx.debug_bounds(sample_browser_brightness_badge_selector(idx).expect("bright sel"))
                .is_some()
        );
    }
    let brightness_labels: Vec<Option<&'static str>> = initial_results
        .iter()
        .map(format_sample_brightness_badge)
        .collect();
    assert!(brightness_labels.contains(&Some("Dark")));
    assert!(brightness_labels.contains(&Some("Warm")));
    assert!(brightness_labels.contains(&Some("Bright")));

    // Toggle closed & back open via Zone 1 `[Samples]` button.
    click_selector(vcx, TOP_SAMPLES_BTN_SELECTOR);
    assert!(!view.read_with(vcx, |ws, _| ws.is_sample_browser_open()));
    click_selector(vcx, TOP_SAMPLES_BTN_SELECTOR);
    assert!(view.read_with(vcx, |ws, _| ws.is_sample_browser_open()));

    // 3. Folder Manager: add two folders (via input + button and public helper), rescan, remove.
    click_selector(vcx, SAMPLE_BROWSER_FOLDER_INPUT_SELECTOR);
    assert!(vcx.update(|w, app| view.read(app).is_sample_browser_input_focused(w)));
    view.update(vcx, |ws, cx| {
        ws.set_sample_folder_draft("/Users/studio/drum_kit", cx);
    });
    vcx.run_until_parked();
    click_selector(vcx, SAMPLE_BROWSER_ADD_FOLDER_BTN_SELECTOR);

    assert!(view.update(vcx, |ws, cx| {
        ws.add_sample_folder_path(PathBuf::from("/Users/studio/loops"), cx)
    }));
    vcx.run_until_parked();

    let folders = view.read_with(vcx, |ws, _| {
        ws.sample_browser_state().catalog.folders.clone()
    });
    assert_eq!(folders.len(), 2);
    assert_eq!(folders[0].path, PathBuf::from("/Users/studio/drum_kit"));
    assert_eq!(folders[1].path, PathBuf::from("/Users/studio/loops"));
    assert!(
        vcx.debug_bounds(sample_browser_folder_row_selector(0).expect("folder 0"))
            .is_some()
    );
    assert!(
        vcx.debug_bounds(sample_browser_folder_row_selector(1).expect("folder 1"))
            .is_some()
    );

    // Trigger Rescan via button -> routed on Lane 3 OS media worker -> updates status.
    click_selector(vcx, SAMPLE_BROWSER_RESCAN_BTN_SELECTOR);
    wait_for_media_idle(&view, vcx);
    assert!(
        backend
            .recorded_commands()
            .iter()
            .any(|cmd| matches!(cmd, ProjectCommand::RescanSampleCatalog { job_id: Some(_) }))
    );
    let status_after_rescan = view.read_with(vcx, |ws, _| {
        ws.sample_browser_state().catalog.status.clone()
    });
    assert!(!status_after_rescan.is_scanning);
    assert_eq!(status_after_rescan.indexed_samples, 5);
    assert!(
        (view.read_with(vcx, |ws, _| ws.sample_browser_state().progress_fraction()) - 1.0).abs()
            < f32::EPSILON
    );

    // Remove first folder via per-folder remove button.
    click_selector(
        vcx,
        sample_browser_remove_folder_selector(0).expect("remove folder 0"),
    );
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.sample_browser_state().catalog.folders.len()),
        1
    );
    assert!(backend.recorded_commands().iter().any(|cmd| matches!(
        cmd,
        ProjectCommand::RemoveSampleFolder { folder_id } if folder_id == &folders[0].folder_id
    )));

    // 4. Real-time FTS5 search typing & `SampleCategory` filter pills.
    click_selector(vcx, SAMPLE_BROWSER_SEARCH_INPUT_SELECTOR);
    // Space inside search input must NOT toggle transport playback.
    vcx.simulate_keystrokes("b r i g h t space");
    vcx.run_until_parked();
    assert!(
        !view.read_with(vcx, |ws, _| ws.is_playing()),
        "typing Space inside Sample Browser search input must not trigger TogglePlay"
    );
    let bright_results = view.read_with(vcx, |ws, _| ws.sample_browser_state().results.clone());
    assert_eq!(bright_results.len(), 1);
    assert_eq!(bright_results[0].sample_id, "mock-hihat-bright");
    assert_eq!(
        bright_results[0].spectral_brightness(),
        Some(SpectralBrightness::Bright)
    );

    // Clear query & filter by `SampleCategory::Snare`.
    view.update(vcx, |ws, cx| {
        ws.set_sample_search_query("", cx);
    });
    vcx.run_until_parked();
    click_selector(vcx, sample_browser_category_selector(SampleCategory::Snare));
    let snare_results = view.read_with(vcx, |ws, _| ws.sample_browser_state().results.clone());
    assert_eq!(snare_results.len(), 1);
    assert_eq!(snare_results[0].sample_id, "mock-snare-crisp");
    assert_eq!(snare_results[0].bpm, Some(124.0));
    assert_eq!(snare_results[0].key.as_deref(), Some("D"));
    assert_eq!(snare_results[0].integrated_lufs, Some(-10.2));
    assert_eq!(
        snare_results[0].spectral_brightness(),
        Some(SpectralBrightness::Warm)
    );

    // Reset category filter back to `All`.
    click_selector(vcx, SAMPLE_BROWSER_CATEGORY_ALL_SELECTOR);
    let all_results = view.read_with(vcx, |ws, _| ws.sample_browser_state().results.clone());
    assert_eq!(all_results.len(), 5);

    // 5. Audition & Stop Sample playback (`AuditionSample` / `StopSampleAudition`).
    let first_sample = all_results[0].clone();
    let second_sample = all_results[1].clone();
    click_selector(
        vcx,
        sample_browser_audition_btn_selector(0).expect("audition 0"),
    );
    assert!(view.read_with(vcx, |ws, _| ws.sample_browser_state().audition.is_playing));
    assert_eq!(
        view.read_with(vcx, |ws, _| ws
            .sample_browser_state()
            .audition
            .sample_id
            .clone()),
        Some(first_sample.sample_id.clone())
    );
    assert!(backend.sample_audition_state().is_playing);

    // Stop via header `[Stop]` button.
    click_selector(vcx, SAMPLE_BROWSER_STOP_AUDITION_BTN_SELECTOR);
    assert!(!view.read_with(vcx, |ws, _| ws.sample_browser_state().audition.is_playing));
    assert!(!backend.sample_audition_state().is_playing);

    // Toggle audition start & stop via row button itself.
    click_selector(
        vcx,
        sample_browser_audition_btn_selector(1).expect("audition 1 start"),
    );
    assert!(view.read_with(vcx, |ws, _| {
        ws.sample_browser_state()
            .is_sample_auditioning(&second_sample)
    }));
    click_selector(
        vcx,
        sample_browser_audition_btn_selector(1).expect("audition 1 stop"),
    );
    assert!(!view.read_with(vcx, |ws, _| ws.sample_browser_state().audition.is_playing));

    // 6. Drag-and-Drop from Sample Browser row 0 onto Zone 3 `IsorDrum` Pad 0 (`C2`),
    //    plus Quick-Assign onto Pad 2 (`D2`), plus `ClearDrumPadSample` revert!
    simulate_drag_drop(
        vcx,
        sample_browser_drag_handle_selector(0).expect("drag handle 0"),
        drum_pad_cell_selector(0).expect("drum pad 0"),
    );
    assert!(backend.recorded_commands().iter().any(|cmd| matches!(
        cmd,
        ProjectCommand::SetDrumPadSample {
            track_id,
            pad_index: 0,
            sample_name,
            ..
        } if *track_id == drums_id && sample_name.as_deref() == Some(first_sample.name.as_str())
    )));
    let rack_after_drag = backend.snapshot().tracks[0].resolved_rack();
    assert_eq!(
        drum_pad_display_label(&rack_after_drag, 0),
        first_sample.name
    );
    assert!(
        vcx.debug_bounds(drum_pad_clear_selector(0).expect("pad 0 clear"))
            .is_some(),
        "Zone 3 MacroRackView must mount pad 0 clear button after drag-drop"
    );

    // Step quick-assign target pad from 0 -> 2 (`Pad 03 · Snare (D2)`) via `>` buttons, verify `<` wraps.
    assert!(
        vcx.debug_bounds(SAMPLE_BROWSER_TARGET_PAD_READOUT_SELECTOR)
            .is_some()
    );
    click_selector(vcx, SAMPLE_BROWSER_TARGET_PAD_PREV_SELECTOR);
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.sample_browser_state().target_drum_pad),
        (DRUM_PAD_COUNT - 1) as u8
    );
    click_selector(vcx, SAMPLE_BROWSER_TARGET_PAD_NEXT_SELECTOR);
    click_selector(vcx, SAMPLE_BROWSER_TARGET_PAD_NEXT_SELECTOR);
    click_selector(vcx, SAMPLE_BROWSER_TARGET_PAD_NEXT_SELECTOR);
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.sample_browser_state().target_drum_pad),
        2
    );

    // Quick-assign row 1 (`second_sample`) onto Pad 2 via row quick-assign button.
    click_selector(
        vcx,
        sample_browser_assign_btn_selector(1).expect("assign 1"),
    );
    let rack_after_assign = backend.snapshot().tracks[0].resolved_rack();
    assert_eq!(
        drum_pad_display_label(&rack_after_assign, 2),
        second_sample.name
    );

    // Clear Pad 0 via Zone 3 clear button -> reverts cleanly to default studio label `"Kick"`.
    click_selector(vcx, drum_pad_clear_selector(0).expect("clear pad 0"));
    assert!(backend.recorded_commands().iter().any(|cmd| matches!(
        cmd,
        ProjectCommand::ClearDrumPadSample {
            track_id,
            pad_index: 0,
        } if *track_id == drums_id
    )));
    let rack_after_clear = backend.snapshot().tracks[0].resolved_rack();
    assert_eq!(
        drum_pad_display_label(&rack_after_clear, 0),
        DEFAULT_DRUM_PAD_LABELS[0]
    );

    // Switching to non-drum track (`trk_rhodes`) disables programmatic quick-assign cleanly.
    view.update(vcx, |ws, cx| {
        ws.select_track(Some(rhodes_id.clone()), cx);
    });
    vcx.run_until_parked();
    assert!(view.read_with(vcx, |ws, _| ws.selected_drum_track_id().is_none()));
    assert!(!view.update(vcx, |ws, cx| {
        ws.assign_sample_to_drum_pad(&first_sample, 0, cx)
    }));

    // 7. Layered `Escape` dismissal (`AGENTS.md` §4.12):
    //    autocomplete -> ExportDialog -> SampleBrowser -> BlurChat -> RevertPreview.
    backend
        .send_command(ProjectCommand::BeginPreview {
            summary: "Test preview branch".to_owned(),
        })
        .expect("begin preview");
    vcx.run_until_parked();
    assert!(view.read_with(vcx, |ws, _| ws.snapshot().has_pending_preview));

    view.update(vcx, |ws, cx| {
        ws.open_export_dialog(cx);
    });
    vcx.update(|window, app| {
        view.update(app, |ws, cx| {
            ws.focus_chat_input(window, cx);
            ws.set_chat_draft("@so", cx);
        });
    });
    vcx.run_until_parked();
    assert!(view.read_with(vcx, |ws, _| ws.chat_feed().is_autocomplete_open()));
    assert!(view.read_with(vcx, |ws, _| ws.is_export_dialog_open()));
    assert!(view.read_with(vcx, |ws, _| ws.is_sample_browser_open()));

    // Escape #1: dismisses `@bot` autocomplete only.
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    assert!(!view.read_with(vcx, |ws, _| ws.chat_feed().is_autocomplete_open()));
    assert!(view.read_with(vcx, |ws, _| ws.is_export_dialog_open()));
    assert!(view.read_with(vcx, |ws, _| ws.is_sample_browser_open()));
    assert!(vcx.update(|w, app| view.read(app).is_chat_input_focused(w)));
    assert!(view.read_with(vcx, |ws, _| ws.snapshot().has_pending_preview));

    // Escape #2: closes `ExportDialog` while keeping SampleBrowser open & chat focused.
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    assert!(!view.read_with(vcx, |ws, _| ws.is_export_dialog_open()));
    assert!(view.read_with(vcx, |ws, _| ws.is_sample_browser_open()));
    assert!(vcx.update(|w, app| view.read(app).is_chat_input_focused(w)));
    assert!(view.read_with(vcx, |ws, _| ws.snapshot().has_pending_preview));

    // Escape #3: closes `SampleBrowser` while keeping chat focused & preview intact.
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    assert!(!view.read_with(vcx, |ws, _| ws.is_sample_browser_open()));
    assert!(vcx.update(|w, app| view.read(app).is_chat_input_focused(w)));
    assert!(view.read_with(vcx, |ws, _| ws.snapshot().has_pending_preview));

    // Escape #4: blurs `ChatInput` back to workspace without reverting pending preview.
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    assert!(!vcx.update(|w, app| view.read(app).is_chat_input_focused(w)));
    assert!(view.read_with(vcx, |ws, _| ws.snapshot().has_pending_preview));

    // Re-open SampleBrowser & focus its search input: Escape closes SampleBrowser & restores focus without reverting preview.
    vcx.dispatch_action(ToggleSampleBrowser);
    vcx.run_until_parked();
    click_selector(vcx, SAMPLE_BROWSER_SEARCH_INPUT_SELECTOR);
    assert!(vcx.update(|w, app| view.read(app).is_sample_browser_input_focused(w)));
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    assert!(!view.read_with(vcx, |ws, _| ws.is_sample_browser_open()));
    assert!(!vcx.update(|w, app| view.read(app).is_sample_browser_input_focused(w)));
    assert!(view.read_with(vcx, |ws, _| ws.snapshot().has_pending_preview));

    // Final Escape with all transient overlays & inputs dismissed reverts the pending AI preview.
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    assert!(!view.read_with(vcx, |ws, _| ws.snapshot().has_pending_preview));
}

#[derive(Default)]
struct GatedRescanState {
    rescan_started: Option<JobId>,
    set_playing_seen_while_blocked: bool,
    search_seen_while_blocked: bool,
    cancelled_job_id: Option<JobId>,
    rescan_aborted_cleanly: bool,
}

#[derive(Clone)]
struct GatedRescanBackend {
    inner: MockStudioBackend,
    gate: Arc<(Mutex<GatedRescanState>, Condvar)>,
}

impl GatedRescanBackend {
    fn new(initial: SessionViewSnapshot) -> Self {
        Self {
            inner: MockStudioBackend::new(initial),
            gate: Arc::new((Mutex::new(GatedRescanState::default()), Condvar::new())),
        }
    }

    fn wait_until_rescan_in_flight(&self) -> JobId {
        let (lock, cvar) = &*self.gate;
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut guard = lock.lock().expect("gate lock");
        while guard.rescan_started.is_none() {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .expect("timed out waiting for RescanSampleCatalog to enter media worker");
            let (next, _) = cvar.wait_timeout(guard, remaining).expect("condvar wait");
            guard = next;
        }
        guard.rescan_started.expect("rescan started")
    }
}

impl StudioBackendHandle for GatedRescanBackend {
    fn telemetry(&self) -> Arc<dyn RealtimeTelemetryReader> {
        self.inner.telemetry()
    }

    fn send_command(&self, cmd: ProjectCommand) -> Result<(), ProtocolError> {
        match cmd {
            ProjectCommand::RescanSampleCatalog { job_id } => {
                let active_job = job_id.unwrap_or(JobId::FIRST);
                let scanning = SampleCatalogState {
                    folders: self.inner.sample_catalog_state().folders,
                    status: CatalogIndexStatus::new(true, Some(active_job), 2, 10, 2, 0, None)?,
                };
                self.inner.emit_sample_catalog_updated(scanning);

                let (lock, cvar) = &*self.gate;
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut guard = lock.lock().expect("gate lock");
                guard.rescan_started = Some(active_job);
                cvar.notify_all();

                while guard.cancelled_job_id != Some(active_job) {
                    let remaining = deadline.checked_duration_since(Instant::now()).expect(
                        "timed out waiting for CancelJob while RescanSampleCatalog blocked",
                    );
                    let (next, _) = cvar.wait_timeout(guard, remaining).expect("condvar wait");
                    guard = next;
                }
                guard.rescan_aborted_cleanly = true;
                drop(guard);

                let idle = SampleCatalogState {
                    folders: self.inner.sample_catalog_state().folders,
                    status: CatalogIndexStatus::new(false, None, 2, 10, 2, 0, None)?,
                };
                self.inner.emit_sample_catalog_updated(idle);
                Ok(())
            }
            ProjectCommand::CancelJob { job_id } => {
                let (lock, cvar) = &*self.gate;
                let mut guard = lock.lock().expect("gate lock");
                assert_eq!(guard.rescan_started, Some(job_id));
                guard.cancelled_job_id = Some(job_id);
                cvar.notify_all();
                Ok(())
            }
            ProjectCommand::SetPlaying(true) => {
                {
                    let mut guard = self.gate.0.lock().expect("gate lock");
                    if guard.rescan_started.is_some() && !guard.rescan_aborted_cleanly {
                        guard.set_playing_seen_while_blocked = true;
                    }
                }
                self.inner.send_command(ProjectCommand::SetPlaying(true))
            }
            ProjectCommand::QuerySampleCatalog(q) => {
                {
                    let mut guard = self.gate.0.lock().expect("gate lock");
                    if guard.rescan_started.is_some() && !guard.rescan_aborted_cleanly {
                        guard.search_seen_while_blocked = true;
                    }
                }
                self.inner
                    .send_command(ProjectCommand::QuerySampleCatalog(q))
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
fn rescan_sample_catalog_does_not_head_of_line_block_cancel_transport_or_search(
    cx: &mut TestAppContext,
) {
    cx.update(register_workspace_keybindings);
    let initial = build_sample_browser_snapshot();
    let backend = GatedRescanBackend::new(initial.clone());
    let backend_for_view = backend.clone();
    let (view, vcx) = cx.add_window_view(move |window, cx| {
        IsorWorkspace::new(backend_for_view, initial, window, cx)
    });
    vcx.simulate_resize(size(
        px(DEFAULT_WORKSPACE_WINDOW_WIDTH_PX),
        px(DEFAULT_WORKSPACE_WINDOW_HEIGHT_PX),
    ));
    vcx.run_until_parked();

    view.update(vcx, |ws, cx| {
        ws.open_sample_browser(cx);
    });
    vcx.run_until_parked();

    // Start blocking RescanSampleCatalog on Lane 3 OS media worker.
    let job_id = view
        .update(vcx, |ws, cx| ws.rescan_sample_catalog(cx))
        .expect("rescan job id");
    assert_eq!(backend.wait_until_rescan_in_flight(), job_id);
    vcx.run_until_parked();
    assert!(view.read_with(vcx, |ws, _| ws.sample_browser_state().is_scanning()));

    // While RescanSampleCatalog is blocked:
    // 1) Control-plane SetPlaying(true) succeeds immediately on Lane 1.
    // 2) Interactive FTS5 QuerySampleCatalog succeeds immediately on catalog lane.
    view.update(vcx, |ws, cx| {
        ws.dispatch_project_command(ProjectCommand::SetPlaying(true), cx);
        ws.set_sample_search_query("snare", cx);
    });
    vcx.run_until_parked();

    assert!(view.read_with(vcx, |ws, _| ws.is_playing()));
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.sample_browser_state().results.len()),
        1
    );
    {
        let guard = backend.gate.0.lock().expect("gate lock");
        assert!(guard.set_playing_seen_while_blocked);
        assert!(guard.search_seen_while_blocked);
    }

    // 3) Out-of-band CancelJob on Lane 2 cancels the blocked RescanSampleCatalog cleanly.
    assert!(view.update(vcx, |ws, cx| ws.cancel_sample_rescan(cx)));
    vcx.run_until_parked();
    wait_for_media_idle(&view, vcx);

    assert!(
        backend
            .gate
            .0
            .lock()
            .expect("gate lock")
            .rescan_aborted_cleanly
    );
    assert!(!view.read_with(vcx, |ws, _| ws.sample_browser_state().is_scanning()));
}

#[derive(Clone)]
struct FailingRescanBackend {
    inner: MockStudioBackend,
    error_message: String,
}

impl StudioBackendHandle for FailingRescanBackend {
    fn telemetry(&self) -> Arc<dyn RealtimeTelemetryReader> {
        self.inner.telemetry()
    }

    fn send_command(&self, cmd: ProjectCommand) -> Result<(), ProtocolError> {
        match cmd {
            ProjectCommand::RescanSampleCatalog { .. } => {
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
fn rescan_early_backend_error_clears_scanning_state_and_surfaces_error(cx: &mut TestAppContext) {
    cx.update(register_workspace_keybindings);
    let initial = build_sample_browser_snapshot();
    let backend = FailingRescanBackend {
        inner: MockStudioBackend::new(initial.clone()),
        error_message: "SQLite catalog read-only filesystem".to_owned(),
    };
    let (view, vcx) =
        cx.add_window_view(move |window, cx| IsorWorkspace::new(backend, initial, window, cx));
    vcx.simulate_resize(size(
        px(DEFAULT_WORKSPACE_WINDOW_WIDTH_PX),
        px(DEFAULT_WORKSPACE_WINDOW_HEIGHT_PX),
    ));
    vcx.run_until_parked();

    let job_id = view.update(vcx, |ws, cx| ws.rescan_sample_catalog(cx));
    assert!(job_id.is_some());
    wait_for_media_idle(&view, vcx);

    assert!(!view.read_with(vcx, |ws, _| ws.sample_browser_state().is_scanning()));
    assert!(view.read_with(vcx, |ws, _| {
        ws.sample_browser_state().active_rescan_job_id.is_none()
    }));
    assert_eq!(
        view.read_with(vcx, |ws, _| {
            ws.sample_browser_state()
                .catalog
                .status
                .last_error
                .as_deref()
                .map(str::to_owned)
        }),
        Some("persistence I/O error: SQLite catalog read-only filesystem".to_owned())
    );
}
