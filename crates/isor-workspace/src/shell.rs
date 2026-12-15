use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Bounds, ClickEvent, CursorStyle, Entity, ExternalPaths, FocusHandle,
    Focusable, KeyDownEvent, KeyUpEvent, MouseButton, MouseDownEvent, SharedString, Subscription,
    Task, TitlebarOptions, Window, WindowBounds, WindowHandle, WindowOptions, div, point, px, size,
};
use isor_chat_ui::{ChatFeedState, ChatInputKeyOutcome, CrewChatDock, QuickChoiceSelection};
use isor_core::{BarBeat, ClipId, SamplePos, Scale, TempoMap, Tick, TrackId};
use isor_mixer_ui::{MacroRackView, MixerConsoleView, MixerMeterPaintProbe, arm_mixer_wake_frames};
use isor_protocol::{
    AbSlot, AcpHarnessKind, ActionPill, BackendEvent, CoreInstrumentKind, CrewChatRequest,
    CrewRole, DEFAULT_AUDITION_GAIN_DB, DRUM_PAD_COUNT, ExportBarRange, ExportFormat, ImportJob,
    ImportMediaKind, JobId, JobKind, JobProgress, LiveMidiMessage, LiveMidiSource, LoopRange,
    MusicalDiffBarState, ProjectCommand, RackInstrumentKind, RealtimeTelemetryReader,
    SampleCategory, SampleMatch, SessionViewSnapshot, StudioBackendHandle, TrackKind,
    TrackSnapshot, TurnId, async_channel,
};
use isor_timeline_ui::{
    ChordTrackStrip, MidiClipLane, PianoRoll, PianoRollState, PlayheadPaintProbe, SongBlockRuler,
    TimelineDropEvent, WaveformPaintProbe, build_transport_tempo_map, filter_supported_media_paths,
    format_dual_playhead_clock, toggle_or_init_loop_range,
};
use isor_ui_kit::{PeakMeter, StudioButton, StudioButtonSize, StudioTheme, format_gain_db};

use crate::actions::{
    AcceptPreviewAction, BlurChat, CloseExportDialog, CloseSampleBrowser, FocusChat,
    KEY_CONTEXT_CHAT_INPUT, KEY_CONTEXT_COMPUTER_KEYBOARD, KEY_CONTEXT_EXPORT_DIALOG,
    KEY_CONTEXT_PENDING_PREVIEW, KEY_CONTEXT_SAMPLE_BROWSER, KEY_CONTEXT_SAMPLE_BROWSER_INPUT,
    KEY_CONTEXT_WORKSPACE, OpenExportDialog, Redo, ReturnToStart, RevertPreviewAction,
    ToggleAbPreview, ToggleBottomDrawer, ToggleComputerKeyboard, ToggleCrewDock, ToggleLoop,
    TogglePlay, ToggleSampleBrowser, Undo, register_workspace_keybindings,
};
use crate::backend_bridge::{
    BackendDispatchError, BackendDispatchJob, DEFAULT_COMMAND_QUEUE_CAPACITY, ErasedStudioBackend,
};
use crate::computer_midi::{ComputerMidiController, ComputerMidiKeyOutcome};
use crate::export_dialog::{ExportDialogState, render_export_dialog_overlay};
use crate::sample_browser::{
    SampleBrowserState, SampleTextInputOutcome, handle_text_input_key_down,
    render_sample_browser_panel,
};
use crate::state::{
    ChatEntry, InspectorTab, MAX_PIXELS_PER_BAR, MIN_PIXELS_PER_BAR, TRACK_HEADER_WIDTH_PX,
    WorkspaceLayoutConfig, compute_timeline_bar_span, format_playhead_clocks,
};
use crate::transport_bar::{
    DEFAULT_MIDI_WAKE_FRAMES, Zone1TelemetryPaintState, clamp_transport_bpm, cycle_scale_mode,
    cycle_scale_root, cycle_time_signature, render_zone1_transport_bar, step_transport_bpm,
};

/// Default native macOS desktop window width in logical pixels (`1440px`).
pub const DEFAULT_WORKSPACE_WINDOW_WIDTH_PX: f32 = 1440.0;

/// Default native macOS desktop window height in logical pixels (`900px`).
pub const DEFAULT_WORKSPACE_WINDOW_HEIGHT_PX: f32 = 900.0;

/// Opens the native Dark Metal 4-zone `ISOR Studio` desktop window (`1440x900` centered)
/// wired to `backend` and `initial_snapshot`.
///
/// Exported so `crates/isor-app/src/main.rs` remains a thin `<= 150`-line binary launcher
/// with zero custom UI layout trees (`AGENTS.md` §1).
pub fn open_workspace_window<B: StudioBackendHandle>(
    cx: &mut App,
    backend: B,
    initial_snapshot: SessionViewSnapshot,
) -> gpui::Result<WindowHandle<IsorWorkspace>> {
    if !cx.has_global::<StudioTheme>() {
        cx.set_global(StudioTheme::dark_metal());
    }
    register_workspace_keybindings(cx);

    let bounds = Bounds::centered(
        None,
        size(
            px(DEFAULT_WORKSPACE_WINDOW_WIDTH_PX),
            px(DEFAULT_WORKSPACE_WINDOW_HEIGHT_PX),
        ),
        cx,
    );
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(TitlebarOptions {
            title: Some(SharedString::from("ISOR Studio")),
            appears_transparent: true,
            traffic_light_position: Some(point(px(12.0), px(12.0))),
        }),
        ..WindowOptions::default()
    };

    cx.open_window(options, |window, cx| {
        cx.new(|cx| IsorWorkspace::new(backend, initial_snapshot, window, cx))
    })
}

/// RAII guard decrementing `in_flight_media_jobs` after a media command completes and any
/// dispatch error notification has been sent.
struct InFlightMediaGuard {
    counter: Arc<AtomicUsize>,
}

impl InFlightMediaGuard {
    fn new(counter: Arc<AtomicUsize>) -> Self {
        Self { counter }
    }
}

impl Drop for InFlightMediaGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Single-Window 4-Zone Linear GPUI Shell for `isor-studio`.
pub struct IsorWorkspace {
    pub(crate) telemetry: Arc<dyn RealtimeTelemetryReader>,
    dispatch_tx: async_channel::Sender<BackendDispatchJob>,
    cancel_tx: async_channel::Sender<ProjectCommand>,
    catalog_tx: async_channel::Sender<ProjectCommand>,
    media_tx: async_channel::Sender<ProjectCommand>,
    in_flight_media_jobs: Arc<AtomicUsize>,
    pub(crate) snapshot: SessionViewSnapshot,
    tempo_map: Arc<TempoMap>,
    pub(crate) layout: WorkspaceLayoutConfig,
    pub(crate) computer_midi: ComputerMidiController,
    zone1_paint_state: Arc<Zone1TelemetryPaintState>,
    timeline_playhead_probe: Arc<PlayheadPaintProbe>,
    waveform_paint_probe: Arc<WaveformPaintProbe>,
    mixer_meter_probe: Arc<MixerMeterPaintProbe>,
    mixer_wake_frames: Arc<AtomicU32>,
    next_job_id: JobId,
    pub(crate) export_dialog: ExportDialogState,
    pub(crate) sample_browser: SampleBrowserState,
    last_import_progress: Option<JobProgress>,
    render_count: usize,
    selected_track_id: Option<TrackId>,
    selected_clip_id: Option<ClipId>,
    pending_audition_seek_bar: Option<u32>,
    piano_roll: Entity<PianoRollState>,
    chat_feed: ChatFeedState,
    last_error: Option<String>,
    workspace_focus: FocusHandle,
    chat_input_focus: FocusHandle,
    pub(crate) sample_search_focus: FocusHandle,
    pub(crate) sample_folder_focus: FocusHandle,
    _focus_subscriptions: [Subscription; 6],
    _piano_roll_subscription: Subscription,
    _dispatch_task: Task<()>,
    _event_task: Task<()>,
}

impl IsorWorkspace {
    /// Builds a new 4-zone workspace shell bound to any [`StudioBackendHandle`] (`MockStudioBackend`, `isor-session`, etc.).
    pub fn new<B: StudioBackendHandle>(
        backend: B,
        initial_snapshot: SessionViewSnapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::from_erased(Arc::new(backend), initial_snapshot, window, cx)
    }

    /// Builds a new 4-zone workspace shell from an `Arc<B>` where `B: StudioBackendHandle`.
    pub fn from_arc<B: StudioBackendHandle>(
        backend: Arc<B>,
        initial_snapshot: SessionViewSnapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let erased: Arc<dyn ErasedStudioBackend> = backend;
        Self::from_erased(erased, initial_snapshot, window, cx)
    }

    /// Builds a new 4-zone workspace shell from an object-safe [`ErasedStudioBackend`].
    pub fn from_erased(
        backend: Arc<dyn ErasedStudioBackend>,
        initial_snapshot: SessionViewSnapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        register_workspace_keybindings(cx);

        let telemetry = backend.telemetry();
        let event_rx = backend.subscribe_events();
        let (dispatch_tx, dispatch_rx) =
            async_channel::bounded::<BackendDispatchJob>(DEFAULT_COMMAND_QUEUE_CAPACITY);
        let (cancel_tx, cancel_rx) =
            async_channel::bounded::<ProjectCommand>(DEFAULT_COMMAND_QUEUE_CAPACITY);
        let (catalog_tx, catalog_rx) =
            async_channel::bounded::<ProjectCommand>(DEFAULT_COMMAND_QUEUE_CAPACITY);
        let (media_tx, media_rx) =
            async_channel::bounded::<ProjectCommand>(DEFAULT_COMMAND_QUEUE_CAPACITY);
        let (error_tx, error_rx) =
            async_channel::bounded::<BackendDispatchError>(DEFAULT_COMMAND_QUEUE_CAPACITY);
        let in_flight_media_jobs = Arc::new(AtomicUsize::new(0));

        // Lane 1: Ordered control-plane commands & crew chat turns on `cx.background_executor()`.
        let bg_backend = Arc::clone(&backend);
        let control_error_tx = error_tx.clone();
        let dispatch_worker = cx.background_executor().spawn(async move {
            while let Ok(job) = dispatch_rx.recv().await {
                let outcome = match job {
                    BackendDispatchJob::Command(cmd) => bg_backend.send_command(cmd),
                    BackendDispatchJob::ChatTurn(req) => {
                        bg_backend.submit_chat_turn(req).map(|_| ())
                    }
                };
                if let Err(err) = outcome {
                    let _ =
                        control_error_tx.force_send(BackendDispatchError::general(err.to_string()));
                }
            }
        });

        // Lane 2: Out-of-band cancellation lane on `cx.background_executor()` so `[Cancel]`
        // never queues behind long-running media import/export/rescan jobs.
        let cancel_backend = Arc::clone(&backend);
        let cancel_error_tx = error_tx.clone();
        let cancel_worker = cx.background_executor().spawn(async move {
            while let Ok(cmd) = cancel_rx.recv().await {
                if let Err(err) = cancel_backend.send_command(cmd) {
                    let _ =
                        cancel_error_tx.force_send(BackendDispatchError::general(err.to_string()));
                }
            }
        });

        // Catalog / audition sub-lane on `cx.background_executor()` so interactive FTS5 search,
        // folder mutations, and one-shot audition stay ordered with respect to each other while
        // never starving transport/control-plane commands or blocking behind `media_tx`.
        let catalog_backend = Arc::clone(&backend);
        let catalog_error_tx = error_tx.clone();
        let catalog_worker = cx.background_executor().spawn(async move {
            while let Ok(cmd) = catalog_rx.recv().await {
                if let Err(err) = catalog_backend.send_command(cmd) {
                    let _ =
                        catalog_error_tx.force_send(BackendDispatchError::general(err.to_string()));
                }
            }
        });

        // Lane 3: Dedicated OS worker thread for synchronous audio/MIDI import, offline export,
        // and background catalog rescanning so neither GPUI foreground nor cooperative
        // `TestDispatcher` workers are blocked.
        let media_backend = Arc::clone(&backend);
        let media_error_tx = error_tx;
        let media_in_flight = Arc::clone(&in_flight_media_jobs);
        let mut initial_last_error = None;
        if let Err(spawn_err) = std::thread::Builder::new()
            .name("isor-workspace-media".to_owned())
            .spawn(move || {
                while let Ok(cmd) = media_rx.recv_blocking() {
                    let _in_flight_guard = InFlightMediaGuard::new(Arc::clone(&media_in_flight));
                    let export_job_id = match &cmd {
                        ProjectCommand::ExportMedia(job) => Some(job.job_id),
                        _ => None,
                    };
                    let rescan_job_id = match &cmd {
                        ProjectCommand::RescanSampleCatalog { job_id } => *job_id,
                        _ => None,
                    };
                    if let Err(err) = media_backend.send_command(cmd) {
                        let dispatch_err = if let Some(job_id) = export_job_id {
                            BackendDispatchError::export_failed(job_id, err.to_string())
                        } else if let Some(job_id) = rescan_job_id {
                            BackendDispatchError::rescan_failed(job_id, err.to_string())
                        } else {
                            BackendDispatchError::general(err.to_string())
                        };
                        let _ = media_error_tx.force_send(dispatch_err);
                    }
                }
            })
        {
            initial_last_error = Some(format!("media worker thread unavailable: {spawn_err}"));
        }

        let dispatch_task = cx.spawn(async move |this, cx| {
            let _bg_control = dispatch_worker;
            let _bg_cancel = cancel_worker;
            let _bg_catalog = catalog_worker;
            while let Ok(dispatch_err) = error_rx.recv().await {
                if this
                    .update(cx, |ws, cx| {
                        ws.handle_dispatch_error(dispatch_err, cx);
                    })
                    .is_err()
                {
                    break;
                }
            }
        });

        let event_task = cx.spawn(async move |this, cx| {
            while let Ok(event) = event_rx.recv().await {
                if this
                    .update(cx, |ws, cx| {
                        ws.apply_backend_event(event, cx);
                    })
                    .is_err()
                {
                    break;
                }
            }
        });

        let workspace_focus = cx.focus_handle();
        let chat_input_focus = cx.focus_handle();
        let sample_search_focus = cx.focus_handle();
        let sample_folder_focus = cx.focus_handle();
        let on_chat_focus = cx.on_focus(&chat_input_focus, window, |ws, window, cx| {
            if ws.flush_computer_midi_notes(cx) {
                ws.zone1_paint_state.schedule_next_frame_wake(window);
            }
            cx.notify();
        });
        let on_chat_blur = cx.on_blur(&chat_input_focus, window, |_, _, cx| {
            cx.notify();
        });
        let on_sample_search_focus = cx.on_focus(&sample_search_focus, window, |ws, window, cx| {
            if ws.flush_computer_midi_notes(cx) {
                ws.zone1_paint_state.schedule_next_frame_wake(window);
            }
            cx.notify();
        });
        let on_sample_search_blur = cx.on_blur(&sample_search_focus, window, |_, _, cx| {
            cx.notify();
        });
        let on_sample_folder_focus = cx.on_focus(&sample_folder_focus, window, |ws, window, cx| {
            if ws.flush_computer_midi_notes(cx) {
                ws.zone1_paint_state.schedule_next_frame_wake(window);
            }
            cx.notify();
        });
        let on_sample_folder_blur = cx.on_blur(&sample_folder_focus, window, |_, _, cx| {
            cx.notify();
        });
        workspace_focus.focus(window);

        let tempo_map = Arc::new(build_transport_tempo_map(
            initial_snapshot.transport.bpm,
            initial_snapshot.transport.time_signature,
            initial_snapshot.transport.ppq,
            telemetry.sample_rate(),
        ));

        let selected_track_id = initial_snapshot.tracks.first().map(|t| t.id.clone());
        let initial_track_ref = selected_track_id
            .as_ref()
            .and_then(|tid| initial_snapshot.tracks.iter().find(|t| &t.id == tid))
            .map(Arc::as_ref);
        let piano_roll = cx.new(|_| {
            let mut state = PianoRollState::default();
            state.sync_with_track(initial_track_ref);
            state
        });
        let selected_clip_id = piano_roll.read(cx).selected_clip_id().cloned();
        let piano_roll_sub = cx.observe(&piano_roll, |_, _, cx| {
            cx.notify();
        });

        let export_dialog = ExportDialogState::for_session_title(
            &initial_snapshot.transport.title,
            telemetry.sample_rate(),
        );

        Self {
            telemetry,
            dispatch_tx,
            cancel_tx,
            catalog_tx,
            media_tx,
            in_flight_media_jobs,
            snapshot: initial_snapshot,
            tempo_map,
            layout: WorkspaceLayoutConfig::default(),
            computer_midi: ComputerMidiController::new(),
            zone1_paint_state: Arc::new(Zone1TelemetryPaintState::new()),
            timeline_playhead_probe: Arc::new(PlayheadPaintProbe::new()),
            waveform_paint_probe: Arc::new(WaveformPaintProbe::new()),
            mixer_meter_probe: Arc::new(MixerMeterPaintProbe::new()),
            mixer_wake_frames: Arc::new(AtomicU32::new(0)),
            next_job_id: JobId::FIRST,
            export_dialog,
            sample_browser: SampleBrowserState::new(),
            last_import_progress: None,
            render_count: 0,
            selected_track_id,
            selected_clip_id,
            pending_audition_seek_bar: None,
            piano_roll,
            chat_feed: ChatFeedState::new(),
            last_error: initial_last_error,
            workspace_focus,
            chat_input_focus,
            sample_search_focus,
            sample_folder_focus,
            _focus_subscriptions: [
                on_chat_focus,
                on_chat_blur,
                on_sample_search_focus,
                on_sample_search_blur,
                on_sample_folder_focus,
                on_sample_folder_blur,
            ],
            _piano_roll_subscription: piano_roll_sub,
            _dispatch_task: dispatch_task,
            _event_task: event_task,
        }
    }

    // --- State Inspection & Programmatic Control ---

    #[must_use]
    pub fn snapshot(&self) -> &SessionViewSnapshot {
        &self.snapshot
    }

    #[must_use]
    pub fn is_playing(&self) -> bool {
        self.snapshot.transport.is_playing
    }

    #[must_use]
    pub fn is_bottom_drawer_open(&self) -> bool {
        self.layout.bottom_drawer_open
    }

    #[must_use]
    pub fn is_crew_dock_open(&self) -> bool {
        self.layout.crew_dock_open
    }

    #[must_use]
    pub fn is_chat_input_focused(&self, window: &Window) -> bool {
        self.chat_input_focus.is_focused(window)
    }

    #[must_use]
    pub fn active_inspector_tab(&self) -> InspectorTab {
        self.layout.active_inspector_tab
    }

    pub fn set_inspector_tab(&mut self, tab: InspectorTab, cx: &mut Context<Self>) {
        if self.layout.active_inspector_tab != tab {
            self.layout.active_inspector_tab = tab;
            cx.notify();
        }
    }

    #[must_use]
    pub fn selected_track_id(&self) -> Option<&TrackId> {
        self.selected_track_id.as_ref()
    }

    fn select_track_with_flush(
        &mut self,
        track_id: Option<TrackId>,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.selected_track_id != track_id {
            let flushed = self.flush_computer_midi_notes(cx);
            self.selected_track_id = track_id;
            let active_track = self
                .selected_track_id
                .as_ref()
                .and_then(|tid| self.snapshot.tracks.iter().find(|t| &t.id == tid))
                .map(Arc::as_ref);
            self.piano_roll.update(cx, |st, _| {
                st.select_clip(None);
                st.sync_with_track(active_track);
            });
            self.selected_clip_id = self.piano_roll.read(cx).selected_clip_id().cloned();
            cx.notify();
            flushed
        } else {
            false
        }
    }

    pub fn select_track(&mut self, track_id: Option<TrackId>, cx: &mut Context<Self>) {
        let _ = self.select_track_with_flush(track_id, cx);
    }

    #[must_use]
    pub fn selected_clip_id(&self) -> Option<&ClipId> {
        self.selected_clip_id.as_ref()
    }

    #[must_use]
    pub fn piano_roll_state(&self) -> &Entity<PianoRollState> {
        &self.piano_roll
    }

    fn select_clip_with_flush(
        &mut self,
        track_id: TrackId,
        clip_id: ClipId,
        open_piano_roll: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let flushed = if self.selected_track_id.as_ref() == Some(&track_id) {
            false
        } else {
            self.flush_computer_midi_notes(cx)
        };
        self.selected_track_id = Some(track_id.clone());
        self.selected_clip_id = Some(clip_id.clone());
        let active_track = self
            .snapshot
            .tracks
            .iter()
            .find(|t| t.id == track_id)
            .map(Arc::as_ref);
        self.piano_roll.update(cx, |st, _| {
            st.select_clip(Some(clip_id));
            st.sync_with_track(active_track);
        });
        if open_piano_roll {
            self.layout.bottom_drawer_open = true;
            self.layout.active_inspector_tab = InspectorTab::PianoRoll;
        }
        cx.notify();
        flushed
    }

    /// Selects `(track_id, clip_id)` and optionally opens Zone 3 Tab 1 (`PianoRoll`).
    pub fn select_clip(
        &mut self,
        track_id: TrackId,
        clip_id: ClipId,
        open_piano_roll: bool,
        cx: &mut Context<Self>,
    ) {
        let _ = self.select_clip_with_flush(track_id, clip_id, open_piano_roll, cx);
    }

    #[must_use]
    pub fn has_sticky_ab_bar(&self) -> bool {
        self.snapshot.has_pending_preview
    }

    #[must_use]
    pub fn active_ab_slot(&self) -> AbSlot {
        self.snapshot.active_ab_slot
    }

    #[must_use]
    pub fn diff_bar_state(&self) -> MusicalDiffBarState {
        MusicalDiffBarState::from_snapshot(&self.snapshot)
    }

    #[must_use]
    pub fn chat_feed(&self) -> &ChatFeedState {
        &self.chat_feed
    }

    #[must_use]
    pub const fn selected_harness(&self) -> AcpHarnessKind {
        self.chat_feed.selected_harness()
    }

    #[must_use]
    pub const fn is_harness_menu_open(&self) -> bool {
        self.chat_feed.is_harness_menu_open()
    }

    #[must_use]
    pub const fn active_crew_turn_id(&self) -> Option<TurnId> {
        self.chat_feed.active_turn_id()
    }

    /// Toggles the Zone 4 ACP CLI Harness dropdown menu open or closed.
    pub fn toggle_harness_menu(&mut self, cx: &mut Context<Self>) -> bool {
        let is_open = self.chat_feed.toggle_harness_menu();
        cx.notify();
        is_open
    }

    /// Selects the active [`AcpHarnessKind`], closes the dropdown menu, and dispatches
    /// [`ProjectCommand::SetAcpHarness`] on the ordered control-plane lane.
    pub fn set_acp_harness(&mut self, kind: AcpHarnessKind, cx: &mut Context<Self>) {
        self.chat_feed.set_selected_harness(kind);
        self.dispatch_project_command(ProjectCommand::SetAcpHarness(kind), cx);
        cx.notify();
    }

    /// Cancels the active Studio Crew turn (if any), immediately settling the Zone 4 stream state
    /// and dispatching [`ProjectCommand::CancelCrewTurn`] on the out-of-band cancellation lane.
    pub fn cancel_active_crew_turn(&mut self, cx: &mut Context<Self>) {
        let turn_id = self.chat_feed.active_turn_id();
        self.chat_feed.record_turn_cancelled(turn_id);
        self.dispatch_project_command(ProjectCommand::CancelCrewTurn { turn_id }, cx);
        cx.notify();
    }

    #[must_use]
    pub const fn explicit_crew_target(&self) -> Option<CrewRole> {
        self.chat_feed.explicit_target()
    }

    pub fn set_explicit_crew_target(&mut self, target: Option<CrewRole>, cx: &mut Context<Self>) {
        self.chat_feed.set_explicit_target(target);
        cx.notify();
    }

    #[must_use]
    pub fn chat_draft(&self) -> &str {
        self.chat_feed.draft()
    }

    pub fn set_chat_draft(&mut self, draft: impl Into<String>, cx: &mut Context<Self>) {
        self.chat_feed.set_draft(draft);
        cx.notify();
    }

    #[must_use]
    pub fn chat_log(&self) -> &[ChatEntry] {
        self.chat_feed.entries()
    }

    #[must_use]
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    #[must_use]
    pub fn workspace_focus_handle(&self) -> &FocusHandle {
        &self.workspace_focus
    }

    #[must_use]
    pub fn chat_input_focus_handle(&self) -> &FocusHandle {
        &self.chat_input_focus
    }

    /// Ensures Zone 4 Crew Dock is open and moves keyboard focus into the chat prompt input.
    pub fn focus_chat_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.flush_computer_midi_notes(cx) {
            self.zone1_paint_state.schedule_next_frame_wake(window);
        }
        if !self.layout.crew_dock_open {
            self.layout.crew_dock_open = true;
        }
        self.chat_input_focus.focus(window);
        cx.notify();
    }

    /// Moves keyboard focus back to the global timeline workspace shell.
    pub fn focus_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.workspace_focus.focus(window);
        cx.notify();
    }

    /// Monotonic count of [`Render::render`] invocations on [`IsorWorkspace`].
    #[must_use]
    pub const fn render_count(&self) -> usize {
        self.render_count
    }

    /// Whether `Cmd+K` Mac musical typing is currently armed.
    #[must_use]
    pub const fn is_computer_keyboard_armed(&self) -> bool {
        self.computer_midi.is_armed()
    }

    /// Current base MIDI pitch for `Cmd+K` musical typing (`60 = C4`).
    #[must_use]
    pub const fn computer_keyboard_base_midi(&self) -> u8 {
        self.computer_midi.base_midi()
    }

    /// Current Note-On velocity (`1..=127`) for `Cmd+K` musical typing.
    #[must_use]
    pub const fn computer_keyboard_velocity(&self) -> u8 {
        self.computer_midi.velocity()
    }

    /// Lock-free atomic state recording the latest Zone 1 custom `Element::paint` telemetry reads.
    #[must_use]
    pub fn telemetry_paint_state(&self) -> &Arc<Zone1TelemetryPaintState> {
        &self.zone1_paint_state
    }

    /// Lock-free atomic probe recording Zone 2 `TimelinePlayheadOverlay` paint passes.
    #[must_use]
    pub fn timeline_playhead_probe(&self) -> &Arc<PlayheadPaintProbe> {
        &self.timeline_playhead_probe
    }

    /// Lock-free atomic probe recording Zone 2 `WaveformMipmapElement` paint passes.
    #[must_use]
    pub fn waveform_paint_probe(&self) -> &Arc<WaveformPaintProbe> {
        &self.waveform_paint_probe
    }

    /// Current horizontal timeline zoom scale (`pixels_per_bar`).
    #[must_use]
    pub const fn pixels_per_bar(&self) -> f32 {
        self.layout.pixels_per_bar
    }

    /// Updates horizontal timeline zoom scale (`MIN_PIXELS_PER_BAR..=MAX_PIXELS_PER_BAR`).
    pub fn set_pixels_per_bar(&mut self, pixels_per_bar: f32, cx: &mut Context<Self>) {
        if !pixels_per_bar.is_finite() {
            return;
        }
        let clamped = pixels_per_bar.clamp(MIN_PIXELS_PER_BAR, MAX_PIXELS_PER_BAR);
        if (self.layout.pixels_per_bar - clamped).abs() > f32::EPSILON {
            self.layout.pixels_per_bar = clamped;
            cx.notify();
        }
    }

    /// Allocates the next monotonic [`JobId`] for asynchronous media import/export jobs.
    fn allocate_job_id(&mut self) -> JobId {
        let id = self.next_job_id;
        self.next_job_id = self.next_job_id.next();
        id
    }

    /// Imports supported audio (`.wav`, `.flac`, `.mp3`) and MIDI (`.mid`, `.midi`) files onto the
    /// timeline by dispatching [`ProjectCommand::ImportMedia`] strictly on `cx.background_executor()`.
    pub fn import_media_paths(
        &mut self,
        paths: Vec<PathBuf>,
        target_track_id: Option<TrackId>,
        place_at_tick: Tick,
        cx: &mut Context<Self>,
    ) {
        let supported = filter_supported_media_paths(&paths);
        if supported.is_empty() {
            return;
        }

        let target_kind = target_track_id.as_ref().and_then(|tid| {
            self.snapshot
                .tracks
                .iter()
                .find(|t| &t.id == tid)
                .map(|t| t.kind)
        });

        for path in supported {
            let Ok(kind) = ImportMediaKind::detect_from_path(&path) else {
                continue;
            };
            let resolved_target = match (&target_track_id, target_kind) {
                (Some(tid), Some(TrackKind::Audio)) if kind.is_audio() => Some(tid.clone()),
                (Some(tid), Some(TrackKind::Midi)) if kind.is_midi() => Some(tid.clone()),
                (Some(_), Some(_)) => None,
                (Some(tid), None) => Some(tid.clone()),
                (None, _) => None,
            };

            let job_id = self.allocate_job_id();
            match ImportJob::new(job_id, path, resolved_target, place_at_tick) {
                Ok(job) => {
                    self.dispatch_project_command(ProjectCommand::ImportMedia(job), cx);
                }
                Err(err) => {
                    self.last_error = Some(err.to_string());
                    cx.notify();
                }
            }
        }
    }

    /// Latest [`JobProgress`] emitted for a background media import job.
    #[must_use]
    pub fn last_import_progress(&self) -> Option<&JobProgress> {
        self.last_import_progress.as_ref()
    }

    /// Number of media import/export commands currently queued or executing on the dedicated
    /// `"isor-workspace-media"` worker thread.
    #[must_use]
    pub fn in_flight_media_dispatches(&self) -> usize {
        self.in_flight_media_jobs.load(Ordering::Acquire)
    }

    /// Whether at least one media import/export command is currently queued or executing on the
    /// dedicated `"isor-workspace-media"` worker thread.
    #[must_use]
    pub fn has_in_flight_media_dispatch(&self) -> bool {
        self.in_flight_media_dispatches() > 0
    }

    /// Whether the modal offline `ExportDialog` overlay is currently open.
    #[must_use]
    pub const fn is_export_dialog_open(&self) -> bool {
        self.export_dialog.is_open
    }

    /// Opens the modal offline `ExportDialog` overlay (`Cmd+Shift+E` / Zone 1 `[Export]`).
    pub fn open_export_dialog(&mut self, cx: &mut Context<Self>) {
        if !self.export_dialog.is_open {
            self.export_dialog.is_open = true;
            cx.notify();
        }
    }

    /// Closes the modal offline `ExportDialog` overlay (`Escape`).
    pub fn close_export_dialog(&mut self, cx: &mut Context<Self>) {
        if self.export_dialog.is_open {
            self.export_dialog.is_open = false;
            cx.notify();
        }
    }

    /// Toggles visibility of the modal offline `ExportDialog` overlay.
    pub fn toggle_export_dialog(&mut self, cx: &mut Context<Self>) {
        self.export_dialog.is_open = !self.export_dialog.is_open;
        cx.notify();
    }

    /// Returns the immutable [`ExportDialogState`] backing the modal Export overlay.
    #[must_use]
    pub const fn export_dialog_state(&self) -> &ExportDialogState {
        &self.export_dialog
    }

    /// Selects the target [`ExportFormat`] in the Export dialog.
    pub fn set_export_format(&mut self, format: ExportFormat, cx: &mut Context<Self>) {
        if self.export_dialog.is_job_running() {
            return;
        }
        let title = self.snapshot.transport.title.to_string();
        self.export_dialog.set_format(format, &title);
        cx.notify();
    }

    /// Selects the target sample rate in Hz for audio export formats.
    pub fn set_export_sample_rate(&mut self, sample_rate: u32, cx: &mut Context<Self>) {
        if self.export_dialog.is_job_running() {
            return;
        }
        self.export_dialog.set_sample_rate(sample_rate);
        cx.notify();
    }

    /// Sets an explicit destination path for offline export output.
    pub fn set_export_output_path(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if self.export_dialog.is_job_running() {
            return;
        }
        self.export_dialog.set_output_path(path);
        cx.notify();
    }

    /// Sets an optional bar range (`None` = full arrangement) for offline export.
    pub fn set_export_bar_range(
        &mut self,
        bar_range: Option<ExportBarRange>,
        cx: &mut Context<Self>,
    ) {
        if self.export_dialog.is_job_running() {
            return;
        }
        self.export_dialog.bar_range = bar_range;
        cx.notify();
    }

    /// Toggles `include_master_bus` when exporting Multitrack Stems WAV.
    pub fn toggle_export_include_master_bus(&mut self, cx: &mut Context<Self>) {
        if self.export_dialog.is_job_running() {
            return;
        }
        self.export_dialog.toggle_include_master_bus();
        cx.notify();
    }

    /// Toggles WAV bit depth (`24-bit PCM` / `32-bit Float`) for Multitrack Stems WAV.
    pub fn toggle_export_stems_bit_depth(&mut self, cx: &mut Context<Self>) {
        if self.export_dialog.is_job_running() {
            return;
        }
        self.export_dialog.toggle_stems_bit_depth();
        cx.notify();
    }

    /// Dispatches [`ProjectCommand::ExportMedia`] onto the dedicated media worker thread using
    /// the active `ExportDialogState` settings, returning the allocated [`JobId`] if enqueued.
    pub fn start_export(&mut self, cx: &mut Context<Self>) -> Option<JobId> {
        if self.export_dialog.is_job_running() {
            return self.export_dialog.active_job_id;
        }
        let job_id = self.allocate_job_id();
        match self.export_dialog.build_export_job(job_id) {
            Ok(job) => {
                if self.try_dispatch_project_command(ProjectCommand::ExportMedia(job), cx) {
                    self.export_dialog.mark_job_started(job_id);
                    cx.notify();
                    Some(job_id)
                } else {
                    None
                }
            }
            Err(err) => {
                self.last_error = Some(err.to_string());
                cx.notify();
                None
            }
        }
    }

    /// Dispatches [`ProjectCommand::CancelJob`] on the out-of-band cancellation lane for an
    /// in-flight export.
    pub fn cancel_active_export(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.export_dialog.is_job_running() {
            return false;
        }
        let Some(job_id) = self.export_dialog.active_job_id else {
            return false;
        };
        if self.try_dispatch_project_command(ProjectCommand::CancelJob { job_id }, cx) {
            cx.notify();
            true
        } else {
            false
        }
    }

    /// Lock-free atomic probe recording Zone 3 Tab 3 `MixerConsoleView` 120Hz meter paint passes.
    #[must_use]
    pub fn mixer_meter_probe(&self) -> &Arc<MixerMeterPaintProbe> {
        &self.mixer_meter_probe
    }

    // --- Sample Browser & Local Sample Folder Manager ---

    /// Returns `true` if the Local Sample Browser & Folder Manager drawer is open.
    #[must_use]
    pub const fn is_sample_browser_open(&self) -> bool {
        self.sample_browser.is_open
    }

    /// Inspects the current [`SampleBrowserState`] for rendering and deterministic headless tests.
    #[must_use]
    pub const fn sample_browser_state(&self) -> &SampleBrowserState {
        &self.sample_browser
    }

    /// Returns `true` if the Sample Browser is open and either its search or folder path text input is focused.
    #[must_use]
    pub fn is_sample_browser_input_focused(&self, window: &Window) -> bool {
        self.sample_browser.is_open
            && (self.sample_search_focus.is_focused(window)
                || self.sample_folder_focus.is_focused(window))
    }

    /// Opens the Local Sample Browser panel and triggers an initial catalog query if none ran yet.
    pub fn open_sample_browser(&mut self, cx: &mut Context<Self>) {
        if !self.sample_browser.is_open {
            self.sample_browser.is_open = true;
            if !self.sample_browser.has_queried_once {
                let query = self.sample_browser.build_query();
                self.dispatch_project_command(ProjectCommand::QuerySampleCatalog(query), cx);
            }
            cx.notify();
        }
    }

    /// Closes the Local Sample Browser panel.
    pub fn close_sample_browser(&mut self, cx: &mut Context<Self>) {
        if self.sample_browser.is_open {
            self.sample_browser.is_open = false;
            cx.notify();
        }
    }

    pub(crate) fn close_sample_browser_with_window(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.sample_browser.is_open {
            let return_focus = self.sample_search_focus.is_focused(window)
                || self.sample_folder_focus.is_focused(window);
            self.sample_browser.is_open = false;
            if return_focus {
                self.workspace_focus.focus(window);
            }
            cx.notify();
        }
    }

    /// Toggles the Local Sample Browser panel open or closed.
    pub fn toggle_sample_browser(&mut self, cx: &mut Context<Self>) {
        if self.sample_browser.is_open {
            self.close_sample_browser(cx);
        } else {
            self.open_sample_browser(cx);
        }
    }

    /// Updates the FTS5 search input text and dispatches [`ProjectCommand::QuerySampleCatalog`]
    /// off the foreground thread.
    pub fn set_sample_search_query(&mut self, query: impl Into<String>, cx: &mut Context<Self>) {
        self.sample_browser.search_query = query.into();
        self.query_sample_catalog(cx);
        cx.notify();
    }

    /// Selects a [`SampleCategory`] filter (or `None` for All) and dispatches
    /// [`ProjectCommand::QuerySampleCatalog`].
    pub fn select_sample_category(
        &mut self,
        category: Option<SampleCategory>,
        cx: &mut Context<Self>,
    ) {
        self.sample_browser.selected_category = category;
        self.query_sample_catalog(cx);
        cx.notify();
    }

    /// Dispatches [`ProjectCommand::QuerySampleCatalog`] for the active search query & category.
    pub fn query_sample_catalog(&mut self, cx: &mut Context<Self>) {
        let query = self.sample_browser.build_query();
        self.dispatch_project_command(ProjectCommand::QuerySampleCatalog(query), cx);
    }

    /// Sets the add-folder path text draft in the Folder Manager input field.
    pub fn set_sample_folder_draft(&mut self, draft: impl Into<String>, cx: &mut Context<Self>) {
        self.sample_browser.folder_input_draft = draft.into();
        cx.notify();
    }

    /// Dispatches [`ProjectCommand::AddSampleFolder`] for `path` if non-empty.
    pub fn add_sample_folder_path(&mut self, path: PathBuf, cx: &mut Context<Self>) -> bool {
        if path.as_os_str().is_empty() || path.to_str().is_some_and(|s| s.trim().is_empty()) {
            return false;
        }
        let dispatched =
            self.try_dispatch_project_command(ProjectCommand::AddSampleFolder { path }, cx);
        if dispatched {
            cx.notify();
        }
        dispatched
    }

    /// Submits the current add-folder input draft as [`ProjectCommand::AddSampleFolder`] and clears it.
    pub fn submit_sample_folder_draft(&mut self, cx: &mut Context<Self>) -> bool {
        let trimmed = self.sample_browser.folder_input_draft.trim().to_owned();
        if trimmed.is_empty() {
            return false;
        }
        let dispatched = self.add_sample_folder_path(PathBuf::from(trimmed), cx);
        if dispatched {
            self.sample_browser.folder_input_draft.clear();
            cx.notify();
        }
        dispatched
    }

    /// Dispatches [`ProjectCommand::RemoveSampleFolder`] for `folder_id`.
    pub fn remove_sample_folder(
        &mut self,
        folder_id: impl Into<String>,
        cx: &mut Context<Self>,
    ) -> bool {
        let trimmed = folder_id.into().trim().to_owned();
        if trimmed.is_empty() {
            return false;
        }
        let dispatched = self.try_dispatch_project_command(
            ProjectCommand::RemoveSampleFolder { folder_id: trimmed },
            cx,
        );
        if dispatched {
            cx.notify();
        }
        dispatched
    }

    /// Dispatches [`ProjectCommand::RescanSampleCatalog`] on the dedicated media/indexing worker
    /// thread so control-plane commands and `CancelJob` remain unblocked.
    pub fn rescan_sample_catalog(&mut self, cx: &mut Context<Self>) -> Option<JobId> {
        if self.sample_browser.is_scanning() {
            return self.sample_browser.active_rescan_job_id;
        }
        let job_id = self.allocate_job_id();
        if self.try_dispatch_project_command(
            ProjectCommand::RescanSampleCatalog {
                job_id: Some(job_id),
            },
            cx,
        ) {
            self.sample_browser.mark_rescan_started(job_id);
            cx.notify();
            Some(job_id)
        } else {
            None
        }
    }

    /// Dispatches [`ProjectCommand::CancelJob`] on the out-of-band cancellation lane for an
    /// active background sample catalog rescan.
    pub fn cancel_sample_rescan(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(job_id) = self.sample_browser.active_rescan_job_id else {
            return false;
        };
        if self.try_dispatch_project_command(ProjectCommand::CancelJob { job_id }, cx) {
            cx.notify();
            true
        } else {
            false
        }
    }

    /// Dispatches [`ProjectCommand::AuditionSample`] for `sample` at default gain (`0.0 dB`).
    pub fn audition_sample(&mut self, sample: &SampleMatch, cx: &mut Context<Self>) -> bool {
        let path = PathBuf::from(sample.path.trim());
        if path.as_os_str().is_empty() {
            return false;
        }
        self.try_dispatch_project_command(
            ProjectCommand::AuditionSample {
                sample_id: Some(sample.sample_id.clone()),
                path,
                gain_db: DEFAULT_AUDITION_GAIN_DB,
            },
            cx,
        )
    }

    /// Toggles audition playback for `sample`: stops if already auditioning this sample, else starts.
    pub fn toggle_audition_sample(&mut self, sample: &SampleMatch, cx: &mut Context<Self>) {
        if self.sample_browser.is_sample_auditioning(sample) {
            self.stop_sample_audition(cx);
        } else {
            let _ = self.audition_sample(sample, cx);
        }
    }

    /// Dispatches [`ProjectCommand::StopSampleAudition`].
    pub fn stop_sample_audition(&mut self, cx: &mut Context<Self>) {
        self.dispatch_project_command(ProjectCommand::StopSampleAudition, cx);
    }

    /// Sets the active quick-assign target `IsorDrum` pad index (`0..16`).
    pub fn set_sample_target_drum_pad(&mut self, pad_index: u8, cx: &mut Context<Self>) {
        if self.sample_browser.set_target_drum_pad(pad_index) {
            cx.notify();
        }
    }

    /// Steps the active quick-assign target `IsorDrum` pad index cyclically across `0..16`.
    pub fn step_sample_target_drum_pad(&mut self, delta: i8, cx: &mut Context<Self>) {
        self.sample_browser.step_target_drum_pad(delta);
        cx.notify();
    }

    /// Returns the currently selected track's [`TrackId`] if and only if its active instrument is `IsorDrum`.
    #[must_use]
    pub fn selected_drum_track_id(&self) -> Option<TrackId> {
        let selected_track = self
            .selected_track_id
            .as_ref()
            .and_then(|sel| self.snapshot.tracks.iter().find(|t| &t.id == sel))
            .or_else(|| self.snapshot.tracks.first())?;
        let rack = selected_track.resolved_rack();
        if rack.instrument.kind == RackInstrumentKind::Core(CoreInstrumentKind::Drum) {
            Some(selected_track.id.clone())
        } else {
            None
        }
    }

    /// Quick-assigns `sample` onto `pad_index` (`0..16`) of the currently selected `IsorDrum` track
    /// by dispatching [`ProjectCommand::SetDrumPadSample`].
    pub fn assign_sample_to_drum_pad(
        &mut self,
        sample: &SampleMatch,
        pad_index: u8,
        cx: &mut Context<Self>,
    ) -> bool {
        if usize::from(pad_index) >= DRUM_PAD_COUNT {
            return false;
        }
        let Some(track_id) = self.selected_drum_track_id() else {
            return false;
        };
        let path_trimmed = sample.path.trim();
        if path_trimmed.is_empty() {
            return false;
        }
        let sample_name = {
            let trimmed = sample.name.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        };
        let sample_sha256 = sample
            .sha256
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        self.try_dispatch_project_command(
            ProjectCommand::SetDrumPadSample {
                track_id,
                pad_index,
                sample_path: PathBuf::from(path_trimmed),
                sample_name,
                sample_sha256,
            },
            cx,
        )
    }

    /// Returns the cached [`TempoMap`] synchronized with `self.snapshot.transport`.
    #[must_use]
    pub fn current_tempo_map(&self) -> Arc<TempoMap> {
        Arc::clone(&self.tempo_map)
    }

    /// Formats `(Bar.Beat.Tick, mm:ss.ms)` from lock-free telemetry and the active [`TempoMap`].
    #[must_use]
    pub fn formatted_dual_playhead_clock(&self) -> (String, String) {
        format_dual_playhead_clock(
            self.telemetry.playhead_samples(),
            self.telemetry.sample_rate(),
            &self.tempo_map,
        )
    }

    /// Formats the current `Bar.Beat.Tick` transport display from lock-free telemetry.
    #[must_use]
    pub fn formatted_transport_bar_beat(&self) -> String {
        let (_, bbt, _) = format_playhead_clocks(
            self.telemetry.playhead_samples(),
            self.telemetry.sample_rate(),
            self.snapshot.transport.bpm,
            self.snapshot.transport.time_signature,
            self.snapshot.transport.ppq,
        );
        bbt
    }

    /// Enqueues a [`ProjectCommand`] onto the appropriate non-blocking execution lane:
    /// - [`ProjectCommand::ImportMedia`] / [`ProjectCommand::ExportMedia`] /
    ///   [`ProjectCommand::RescanSampleCatalog`] -> dedicated `"isor-workspace-media"` OS worker
    ///   thread (`media_tx`)
    /// - [`ProjectCommand::CancelJob`] / [`ProjectCommand::CancelCrewTurn`] -> out-of-band
    ///   cancellation worker (`cancel_tx`)
    /// - Sample catalog & audition commands (`AddSampleFolder`, `RemoveSampleFolder`,
    ///   `QuerySampleCatalog`, `AuditionSample`, `StopSampleAudition`) -> ordered catalog/audition
    ///   worker (`catalog_tx`)
    /// - All other commands -> ordered control-plane worker (`dispatch_tx`)
    ///
    /// Returns `true` if enqueue succeeded, or `false` after recording `self.last_error`.
    pub fn try_dispatch_project_command(
        &mut self,
        cmd: ProjectCommand,
        cx: &mut Context<Self>,
    ) -> bool {
        match cmd {
            ProjectCommand::ImportMedia(_)
            | ProjectCommand::ExportMedia(_)
            | ProjectCommand::RescanSampleCatalog { .. } => {
                self.in_flight_media_jobs.fetch_add(1, Ordering::AcqRel);
                if let Err(err) = self.media_tx.try_send(cmd) {
                    self.in_flight_media_jobs.fetch_sub(1, Ordering::AcqRel);
                    self.last_error = Some(format!("media command queue unavailable: {err}"));
                    cx.notify();
                    return false;
                }
                true
            }
            ProjectCommand::CancelJob { .. } | ProjectCommand::CancelCrewTurn { .. } => {
                if let Err(err) = self.cancel_tx.try_send(cmd) {
                    self.last_error = Some(format!("cancel command queue unavailable: {err}"));
                    cx.notify();
                    return false;
                }
                true
            }
            ProjectCommand::AddSampleFolder { .. }
            | ProjectCommand::RemoveSampleFolder { .. }
            | ProjectCommand::QuerySampleCatalog(_)
            | ProjectCommand::AuditionSample { .. }
            | ProjectCommand::StopSampleAudition => {
                if let Err(err) = self.catalog_tx.try_send(cmd) {
                    self.last_error = Some(format!("catalog command queue unavailable: {err}"));
                    cx.notify();
                    return false;
                }
                true
            }
            other => {
                if let Err(err) = self
                    .dispatch_tx
                    .try_send(BackendDispatchJob::Command(other))
                {
                    self.last_error = Some(format!("command queue unavailable: {err}"));
                    cx.notify();
                    return false;
                }
                true
            }
        }
    }

    /// Enqueues a [`ProjectCommand`] for non-blocking execution on its designated background lane.
    pub fn dispatch_project_command(&mut self, cmd: ProjectCommand, cx: &mut Context<Self>) {
        let _ = self.try_dispatch_project_command(cmd, cx);
    }

    fn handle_dispatch_error(&mut self, err: BackendDispatchError, cx: &mut Context<Self>) {
        if let Some(job_id) = err.export_job_id {
            let _ = self.export_dialog.mark_job_failed(job_id, &err.message);
        }
        if let Some(job_id) = err.rescan_job_id {
            let _ = self.sample_browser.mark_rescan_failed(job_id, &err.message);
        }
        self.last_error = Some(err.message);
        cx.notify();
    }

    /// Submits a [`CrewChatRequest`] asynchronously via `cx.background_executor()`.
    pub fn submit_chat_request(&mut self, req: CrewChatRequest, cx: &mut Context<Self>) {
        self.chat_feed.record_user_prompt(&req);
        if let Err(err) = self.dispatch_tx.try_send(BackendDispatchJob::ChatTurn(req)) {
            self.last_error = Some(format!("chat queue unavailable: {err}"));
        }
        cx.notify();
    }

    /// Parses and submits the current chat draft if non-empty, clearing the draft buffer.
    pub fn submit_current_chat(&mut self, cx: &mut Context<Self>) {
        if let Some(req) = self.chat_feed.take_draft_request() {
            self.submit_chat_request(req, cx);
        }
    }

    /// Auditions an [`ActionPill`]: switches to `AbSlot::PreviewB` when a preview branch is active,
    /// selects the target track/clip, enables looping across `target.bar_range`, and seeks the playhead.
    pub fn audition_action_pill(&mut self, pill: &ActionPill, cx: &mut Context<Self>) {
        self.audition_action_pill_with_window(pill, None, cx);
    }

    fn audition_action_pill_with_window(
        &mut self,
        pill: &ActionPill,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        self.chat_feed.set_active_audition_pill_id(Some(pill.id));

        let switching_to_preview_b =
            self.snapshot.has_pending_preview && self.snapshot.active_ab_slot != AbSlot::PreviewB;
        if switching_to_preview_b {
            self.dispatch_project_command(ProjectCommand::SetAbSlot(AbSlot::PreviewB), cx);
        } else {
            self.pending_audition_seek_bar = None;
        }

        let mut flushed = false;
        if let Some(ref track_id) = pill.target.track_id {
            if let Some(ref clip_id) = pill.target.clip_id {
                flushed = self.select_clip_with_flush(track_id.clone(), clip_id.clone(), false, cx);
            } else {
                flushed = self.select_track_with_flush(Some(track_id.clone()), cx);
            }
        }
        if flushed && let Some(win) = window {
            self.zone1_paint_state.schedule_next_frame_wake(win);
        }

        if let Some(range) = pill.target.bar_range {
            let enabled_range =
                LoopRange::new(range.start_bar, range.end_bar, true).unwrap_or(range);
            self.dispatch_project_command(ProjectCommand::SetLoopRange(Some(enabled_range)), cx);
            if switching_to_preview_b {
                self.pending_audition_seek_bar = Some(range.start_bar);
            } else if let Ok(seek_pos) =
                self.tempo_map
                    .bar_beat_to_sample(BarBeat::new(range.start_bar, 1, 0))
            {
                self.dispatch_project_command(ProjectCommand::Seek(seek_pos), cx);
            }
        } else if switching_to_preview_b {
            self.pending_audition_seek_bar = None;
        }

        cx.notify();
    }

    /// Marks the clicked [`QuickChoiceSelection`] active in the chat feed and dispatches a
    /// non-blocking [`ProjectCommand::SelectQuickChoice`] reply on the ordered control-plane lane.
    pub fn select_quick_choice(
        &mut self,
        selection: &QuickChoiceSelection,
        cx: &mut Context<Self>,
    ) {
        let _ = self
            .chat_feed
            .mark_quick_choice_selected(selection.card_index, selection.option.id.as_ref());
        self.dispatch_project_command(ProjectCommand::SelectQuickChoice(selection.to_reply()), cx);
        cx.notify();
    }

    /// Compatibility alias for [`Self::select_quick_choice`].
    pub fn submit_quick_choice_selection(
        &mut self,
        selection: &QuickChoiceSelection,
        cx: &mut Context<Self>,
    ) {
        self.select_quick_choice(selection, cx);
    }

    fn apply_backend_event(&mut self, event: BackendEvent, cx: &mut Context<Self>) {
        match event {
            BackendEvent::SnapshotUpdated(next) => {
                if next.revision_id < self.snapshot.revision_id {
                    return;
                }
                let selected_exists = self
                    .selected_track_id
                    .as_ref()
                    .is_some_and(|sel| next.tracks.iter().any(|t| &t.id == sel));
                if !selected_exists {
                    self.selected_track_id = next.tracks.first().map(|t| t.id.clone());
                    self.selected_clip_id = None;
                }
                let active_track = self
                    .selected_track_id
                    .as_ref()
                    .and_then(|sel| next.tracks.iter().find(|t| &t.id == sel))
                    .map(Arc::as_ref);
                let desired_clip = self.selected_clip_id.clone();
                self.piano_roll.update(cx, |st, _| {
                    if desired_clip.is_some() {
                        st.select_clip(desired_clip.clone());
                    }
                    st.sync_with_track(active_track);
                });
                self.selected_clip_id = match active_track {
                    Some(trk) if trk.kind == TrackKind::Audio => desired_clip
                        .filter(|cid| trk.audio_clips.iter().any(|c| &c.id == cid))
                        .or_else(|| trk.audio_clips.first().map(|c| c.id.clone())),
                    _ => self.piano_roll.read(cx).selected_clip_id().cloned(),
                };
                self.export_dialog
                    .sync_default_path_if_unmodified(&next.transport.title);
                if (next.transport.bpm - self.snapshot.transport.bpm).abs() > f64::EPSILON
                    || next.transport.time_signature != self.snapshot.transport.time_signature
                    || next.transport.ppq != self.snapshot.transport.ppq
                {
                    self.tempo_map = Arc::new(build_transport_tempo_map(
                        next.transport.bpm,
                        next.transport.time_signature,
                        next.transport.ppq,
                        self.telemetry.sample_rate(),
                    ));
                }
                self.snapshot = next;
                if !self.snapshot.has_pending_preview {
                    self.pending_audition_seek_bar = None;
                } else if self.snapshot.active_ab_slot == AbSlot::PreviewB
                    && let Some(start_bar) = self.pending_audition_seek_bar.take()
                    && let Ok(seek_pos) = self
                        .tempo_map
                        .bar_beat_to_sample(BarBeat::new(start_bar, 1, 0))
                {
                    self.dispatch_project_command(ProjectCommand::Seek(seek_pos), cx);
                }
            }
            BackendEvent::JobProgressUpdated(progress) => match progress.kind {
                JobKind::Export => {
                    self.export_dialog.apply_job_progress(progress);
                }
                JobKind::Import => {
                    self.last_import_progress = Some(progress);
                }
            },
            BackendEvent::TurnStarted { turn_id, role } => {
                self.chat_feed.record_turn_started(turn_id, role);
            }
            BackendEvent::TurnCompleted { turn_id } => {
                self.chat_feed.record_turn_completed(turn_id);
            }
            BackendEvent::Diagnostic { message } => {
                self.chat_feed.record_diagnostic(message);
            }
            BackendEvent::ActionPillAdded(pill) => {
                self.chat_feed.record_action_pill(pill);
            }
            BackendEvent::QuickChoicesReported(prompt) => {
                self.chat_feed.record_quick_choices(prompt);
            }
            BackendEvent::CrewTurn(turn_event) => {
                self.chat_feed.apply_crew_turn_event(turn_event);
            }
            BackendEvent::HarnessSelected(kind) => {
                self.chat_feed.set_selected_harness(kind);
            }
            BackendEvent::SampleCatalogUpdated(state) => {
                let was_scanning = self.sample_browser.is_scanning();
                let catalog_changed = self.sample_browser.catalog.folders != state.folders
                    || self.sample_browser.catalog.status.indexed_samples
                        != state.status.indexed_samples;
                self.sample_browser.apply_catalog_state(state);
                if !self.sample_browser.catalog.status.is_scanning
                    && (was_scanning || catalog_changed)
                {
                    if self.sample_browser.is_open {
                        self.query_sample_catalog(cx);
                    } else {
                        self.sample_browser.has_queried_once = false;
                    }
                }
            }
            BackendEvent::SampleSearchResults(response) => {
                if !self.sample_browser.apply_search_results(response) {
                    return;
                }
            }
            BackendEvent::SampleAuditionStateChanged(state) => {
                self.sample_browser.apply_audition_state(state);
            }
        }
        cx.notify();
    }

    // --- Transport, Computer MIDI & GPUI Action Listeners ---

    pub(crate) fn toggle_play_command(&mut self, cx: &mut Context<Self>) {
        let next_playing = !self.snapshot.transport.is_playing;
        self.dispatch_project_command(ProjectCommand::SetPlaying(next_playing), cx);
    }

    pub(crate) fn return_to_start_command(&mut self, cx: &mut Context<Self>) {
        self.dispatch_project_command(ProjectCommand::Seek(SamplePos::ZERO), cx);
    }

    pub(crate) fn toggle_loop_command(&mut self, cx: &mut Context<Self>) {
        let next_loop =
            toggle_or_init_loop_range(self.snapshot.transport.loop_range, &self.snapshot.sections);
        self.dispatch_project_command(ProjectCommand::SetLoopRange(next_loop), cx);
    }

    /// Clamps `raw_bpm` strictly into `1.0..=999.0` and dispatches [`ProjectCommand::SetBpm`].
    pub fn set_bpm_clamped(&mut self, raw_bpm: f64, cx: &mut Context<Self>) {
        let clamped = clamp_transport_bpm(raw_bpm);
        self.dispatch_project_command(ProjectCommand::SetBpm(clamped), cx);
    }

    pub(crate) fn step_bpm_command(&mut self, delta_bpm: f64, cx: &mut Context<Self>) {
        let next_bpm = step_transport_bpm(self.snapshot.transport.bpm, delta_bpm);
        self.dispatch_project_command(ProjectCommand::SetBpm(next_bpm), cx);
    }

    pub(crate) fn cycle_time_signature_command(&mut self, cx: &mut Context<Self>) {
        let next_ts = cycle_time_signature(self.snapshot.transport.time_signature);
        self.dispatch_project_command(ProjectCommand::SetTimeSignature(next_ts), cx);
    }

    pub(crate) fn cycle_scale_root_command(&mut self, cx: &mut Context<Self>) {
        let scale = self.snapshot.transport.scale;
        let next = Scale::new(cycle_scale_root(scale.root), scale.mode, scale.scale_lock);
        self.dispatch_project_command(ProjectCommand::SetScale(next), cx);
    }

    pub(crate) fn cycle_scale_mode_command(&mut self, cx: &mut Context<Self>) {
        let scale = self.snapshot.transport.scale;
        let next = Scale::new(scale.root, cycle_scale_mode(scale.mode), scale.scale_lock);
        self.dispatch_project_command(ProjectCommand::SetScale(next), cx);
    }

    pub(crate) fn toggle_scale_lock_command(&mut self, cx: &mut Context<Self>) {
        let scale = self.snapshot.transport.scale;
        let next = Scale::new(scale.root, scale.mode, !scale.scale_lock);
        self.dispatch_project_command(ProjectCommand::SetScale(next), cx);
    }

    pub(crate) fn dispatch_live_midi(&mut self, message: LiveMidiMessage, cx: &mut Context<Self>) {
        self.zone1_paint_state
            .kick_midi_wake(DEFAULT_MIDI_WAKE_FRAMES);
        arm_mixer_wake_frames(&self.mixer_wake_frames, DEFAULT_MIDI_WAKE_FRAMES);
        let target_track_id = self
            .selected_track_id
            .as_ref()
            .filter(|tid| self.snapshot.tracks.iter().any(|t| &t.id == *tid))
            .cloned();
        self.dispatch_project_command(
            ProjectCommand::SendLiveMidi {
                target_track_id,
                message,
                source: LiveMidiSource::ComputerKeyboard,
            },
            cx,
        );
    }

    pub(crate) fn flush_computer_midi_notes(&mut self, cx: &mut Context<Self>) -> bool {
        if let Some(all_off) = self.computer_midi.release_all_held_notes() {
            self.dispatch_live_midi(all_off, cx);
            true
        } else {
            false
        }
    }

    pub(crate) fn toggle_computer_keyboard_command(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(all_off) = self.computer_midi.toggle_armed() {
            self.dispatch_live_midi(all_off, cx);
            self.zone1_paint_state.schedule_next_frame_wake(window);
        }
        cx.notify();
    }

    fn on_toggle_play_action(
        &mut self,
        _: &TogglePlay,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.chat_input_focus.is_focused(window) || self.is_sample_browser_input_focused(window)
        {
            return;
        }
        self.toggle_play_command(cx);
    }

    fn on_return_to_start_action(
        &mut self,
        _: &ReturnToStart,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.chat_input_focus.is_focused(window) || self.is_sample_browser_input_focused(window)
        {
            return;
        }
        self.return_to_start_command(cx);
    }

    fn on_toggle_loop_action(
        &mut self,
        _: &ToggleLoop,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.chat_input_focus.is_focused(window)
            || self.is_sample_browser_input_focused(window)
            || self.computer_midi.is_armed()
        {
            return;
        }
        self.toggle_loop_command(cx);
    }

    fn on_toggle_computer_keyboard_action(
        &mut self,
        _: &ToggleComputerKeyboard,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_computer_keyboard_command(window, cx);
    }

    pub(crate) fn on_undo_action(
        &mut self,
        _: &Undo,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.snapshot.can_undo && !self.snapshot.has_pending_preview {
            self.dispatch_project_command(ProjectCommand::Undo, cx);
        }
    }

    pub(crate) fn on_redo_action(
        &mut self,
        _: &Redo,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.snapshot.can_redo && !self.snapshot.has_pending_preview {
            self.dispatch_project_command(ProjectCommand::Redo, cx);
        }
    }

    fn on_toggle_bottom_drawer_action(
        &mut self,
        _: &ToggleBottomDrawer,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.layout.bottom_drawer_open = !self.layout.bottom_drawer_open;
        cx.notify();
    }

    pub(crate) fn on_toggle_crew_dock_action(
        &mut self,
        _: &ToggleCrewDock,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.layout.crew_dock_open = !self.layout.crew_dock_open;
        if self.layout.crew_dock_open {
            if self.flush_computer_midi_notes(cx) {
                self.zone1_paint_state.schedule_next_frame_wake(window);
            }
            self.chat_input_focus.focus(window);
        } else {
            self.workspace_focus.focus(window);
        }
        cx.notify();
    }

    fn on_focus_chat_action(&mut self, _: &FocusChat, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_chat_input(window, cx);
    }

    fn on_blur_chat_action(&mut self, _: &BlurChat, window: &mut Window, cx: &mut Context<Self>) {
        if self.chat_feed.dismiss_autocomplete() {
            cx.notify();
            return;
        }
        if self.export_dialog.is_open {
            self.close_export_dialog(cx);
            return;
        }
        if self.sample_browser.is_open {
            self.close_sample_browser_with_window(window, cx);
            return;
        }
        self.focus_workspace(window, cx);
    }

    fn on_toggle_ab_action(
        &mut self,
        _: &ToggleAbPreview,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.snapshot.has_pending_preview {
            self.dispatch_project_command(ProjectCommand::ToggleAbSlot, cx);
        }
    }

    fn on_accept_preview_action(
        &mut self,
        _: &AcceptPreviewAction,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.snapshot.has_pending_preview {
            self.dispatch_project_command(ProjectCommand::AcceptPreview, cx);
        }
    }

    fn on_revert_preview_action(
        &mut self,
        _: &RevertPreviewAction,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.snapshot.has_pending_preview {
            self.dispatch_project_command(ProjectCommand::RevertPreview, cx);
        }
    }

    fn on_open_export_dialog_action(
        &mut self,
        _: &OpenExportDialog,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.flush_computer_midi_notes(cx) {
            self.zone1_paint_state.schedule_next_frame_wake(window);
        }
        self.toggle_export_dialog(cx);
    }

    fn on_close_export_dialog_action(
        &mut self,
        _: &CloseExportDialog,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_export_dialog(cx);
    }

    pub(crate) fn on_toggle_sample_browser_action(
        &mut self,
        _: &ToggleSampleBrowser,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.sample_browser.is_open {
            self.close_sample_browser_with_window(window, cx);
        } else {
            self.open_sample_browser(cx);
        }
    }

    fn on_close_sample_browser_action(
        &mut self,
        _: &CloseSampleBrowser,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_sample_browser_with_window(window, cx);
    }

    pub(crate) fn on_sample_search_mouse_down(
        &mut self,
        _: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.flush_computer_midi_notes(cx) {
            self.zone1_paint_state.schedule_next_frame_wake(window);
        }
        self.sample_search_focus.focus(window);
        cx.stop_propagation();
        cx.notify();
    }

    pub(crate) fn on_sample_search_key_down(
        &mut self,
        event: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match handle_text_input_key_down(&mut self.sample_browser.search_query, event) {
            SampleTextInputOutcome::Ignored => {}
            SampleTextInputOutcome::Changed | SampleTextInputOutcome::Submitted => {
                cx.stop_propagation();
                self.query_sample_catalog(cx);
                cx.notify();
            }
        }
    }

    pub(crate) fn on_sample_folder_mouse_down(
        &mut self,
        _: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.flush_computer_midi_notes(cx) {
            self.zone1_paint_state.schedule_next_frame_wake(window);
        }
        self.sample_folder_focus.focus(window);
        cx.stop_propagation();
        cx.notify();
    }

    pub(crate) fn on_sample_folder_key_down(
        &mut self,
        event: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match handle_text_input_key_down(&mut self.sample_browser.folder_input_draft, event) {
            SampleTextInputOutcome::Ignored => {}
            SampleTextInputOutcome::Changed => {
                cx.stop_propagation();
                cx.notify();
            }
            SampleTextInputOutcome::Submitted => {
                cx.stop_propagation();
                let _ = self.submit_sample_folder_draft(cx);
            }
        }
    }

    fn on_chat_key_down(
        &mut self,
        event: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.chat_feed.handle_key_down(event) {
            ChatInputKeyOutcome::Ignored => {}
            ChatInputKeyOutcome::DraftChanged
            | ChatInputKeyOutcome::AutocompleteMoved(_)
            | ChatInputKeyOutcome::AutocompleteAccepted(_) => {
                cx.stop_propagation();
                cx.notify();
            }
            ChatInputKeyOutcome::Submitted(req) => {
                cx.stop_propagation();
                self.submit_chat_request(req, cx);
            }
        }
    }

    fn on_toggle_harness_menu_click(
        &mut self,
        _: &ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let _ = self.toggle_harness_menu(cx);
    }

    fn on_select_harness_click(
        &mut self,
        kind: &AcpHarnessKind,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_acp_harness(*kind, cx);
    }

    fn on_cancel_crew_turn_click(
        &mut self,
        _: &ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_active_crew_turn(cx);
    }

    fn on_select_crew_role_target(
        &mut self,
        target: &Option<CrewRole>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_explicit_crew_target(*target, cx);
    }

    fn on_audition_pill_click(
        &mut self,
        pill: &ActionPill,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.audition_action_pill_with_window(pill, Some(window), cx);
    }

    fn on_select_quick_choice_click(
        &mut self,
        selection: &QuickChoiceSelection,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_quick_choice(selection, cx);
    }

    fn on_select_ab_slot_click(
        &mut self,
        slot: &AbSlot,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dispatch_project_command(ProjectCommand::SetAbSlot(*slot), cx);
    }

    fn on_accept_preview_click(
        &mut self,
        _: &ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dispatch_project_command(ProjectCommand::AcceptPreview, cx);
    }

    fn on_revert_preview_click(
        &mut self,
        _: &ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dispatch_project_command(ProjectCommand::RevertPreview, cx);
    }

    fn on_select_mention_autocomplete(
        &mut self,
        role: &CrewRole,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.chat_feed.apply_mention_role(*role);
        self.chat_input_focus.focus(window);
        cx.notify();
    }

    fn on_chat_input_mouse_down(
        &mut self,
        _: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.flush_computer_midi_notes(cx) {
            self.zone1_paint_state.schedule_next_frame_wake(window);
        }
        self.chat_input_focus.focus(window);
        cx.notify();
    }

    fn on_chat_send_click(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        self.submit_current_chat(cx);
    }

    fn on_workspace_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.chat_input_focus.is_focused(window) || self.is_sample_browser_input_focused(window)
        {
            return;
        }
        let mods = event.keystroke.modifiers;
        let has_cmd_mods = mods.platform || mods.control || mods.alt;
        match self.computer_midi.handle_key_down(
            event.keystroke.key.as_str(),
            event.is_held,
            has_cmd_mods,
        ) {
            ComputerMidiKeyOutcome::Unhandled | ComputerMidiKeyOutcome::ConsumedNoMidi => {}
            ComputerMidiKeyOutcome::StateChanged { midi } => {
                if let Some(msg) = midi {
                    self.dispatch_live_midi(msg, cx);
                    self.zone1_paint_state.schedule_next_frame_wake(window);
                }
                cx.notify();
            }
            ComputerMidiKeyOutcome::EmitMidi(msg) => {
                self.dispatch_live_midi(msg, cx);
                self.zone1_paint_state.schedule_next_frame_wake(window);
            }
        }
    }

    fn on_workspace_key_up(
        &mut self,
        event: &KeyUpEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(msg) = self
            .computer_midi
            .handle_key_up(event.keystroke.key.as_str())
        {
            self.dispatch_live_midi(msg, cx);
            self.zone1_paint_state.schedule_next_frame_wake(window);
        }
    }

    // --- Zone Renderers ---

    fn render_zone1_top_bar(&self, theme: &StudioTheme, cx: &mut Context<Self>) -> AnyElement {
        render_zone1_transport_bar(self, theme, cx)
    }

    fn render_zone2_timeline(&self, theme: &StudioTheme, cx: &mut Context<Self>) -> AnyElement {
        let total_bars = compute_timeline_bar_span(&self.snapshot);
        let px_per_bar = self.layout.pixels_per_bar;
        let ts = self.snapshot.transport.time_signature;
        let ppq = self.snapshot.transport.ppq;

        let ruler = SongBlockRuler::new(
            "timeline-section-ruler",
            Arc::clone(&self.snapshot.sections),
            total_bars,
            px_per_bar,
        )
        .header_width_px(TRACK_HEADER_WIDTH_PX)
        .loop_range(self.snapshot.transport.loop_range)
        .on_loop_change(cx.listener(|ws, next_loop: &Option<LoopRange>, _, cx| {
            ws.dispatch_project_command(ProjectCommand::SetLoopRange(*next_loop), cx);
        }));

        let chord_strip = ChordTrackStrip::new(
            "timeline-chord-strip",
            Arc::clone(&self.snapshot.chords),
            ts,
            ppq,
            total_bars,
            px_per_bar,
        )
        .header_width_px(TRACK_HEADER_WIDTH_PX);

        let track_rows: Vec<_> = if self.snapshot.tracks.is_empty() {
            vec![
                div()
                    .p(px(16.0))
                    .text_size(px(12.0))
                    .text_color(theme.text_muted)
                    .child("Session has 0 tracks — Add a track or prompt @producer in Studio Crew.")
                    .into_any_element(),
            ]
        } else {
            self.snapshot
                .tracks
                .iter()
                .enumerate()
                .map(|(idx, track)| self.render_track_row(idx, track, total_bars, theme, cx))
                .collect()
        };

        div()
            .id("zone-2-timeline")
            .debug_selector(|| "zone-2-timeline".to_owned())
            .flex_1()
            .min_w_0()
            .min_h_0()
            .bg(theme.surface_canvas)
            .flex()
            .flex_col()
            .overflow_hidden()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|ws, _: &MouseDownEvent, window, cx| {
                    if ws.chat_input_focus.is_focused(window)
                        || ws.sample_search_focus.is_focused(window)
                        || ws.sample_folder_focus.is_focused(window)
                    {
                        ws.workspace_focus.focus(window);
                        cx.notify();
                    }
                }),
            )
            .on_drop(cx.listener(|ws, external: &ExternalPaths, _, cx| {
                let supported = filter_supported_media_paths(external.paths());
                if !supported.is_empty() {
                    ws.import_media_paths(supported, None, Tick::ZERO, cx);
                }
            }))
            .child(ruler)
            .child(chord_strip)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .children(track_rows),
            )
            .into_any_element()
    }

    fn render_track_row(
        &self,
        idx: usize,
        track: &Arc<TrackSnapshot>,
        total_bars: u64,
        theme: &StudioTheme,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let is_selected = self
            .selected_track_id
            .as_ref()
            .is_some_and(|sel| sel == &track.id);
        let header_bg = if is_selected {
            theme.panel_active
        } else {
            theme.panel_secondary
        };
        let kind_badge = match track.kind {
            TrackKind::Midi => "MIDI",
            TrackKind::Audio => "AUDIO",
            TrackKind::Bus => "BUS",
        };
        let track_id_select = track.id.clone();
        let track_id_mute = track.id.clone();
        let track_id_solo = track.id.clone();
        let current_mute = track.mute;
        let current_solo = track.solo;

        let mut clip_lane = MidiClipLane::new(
            SharedString::from(format!("timeline-lane-{}", track.id)),
            Arc::clone(track),
            self.snapshot.transport.time_signature,
            self.snapshot.transport.ppq,
            total_bars,
            self.layout.pixels_per_bar,
        )
        .bpm(self.snapshot.transport.bpm)
        .is_playing(self.snapshot.transport.is_playing)
        .tempo_map(Arc::clone(&self.tempo_map))
        .track_selected(is_selected)
        .selected_clip_id(if is_selected {
            self.selected_clip_id.clone()
        } else {
            None
        })
        .telemetry(Arc::clone(&self.telemetry))
        .on_select_clip(
            cx.listener(|ws, (tid, cid): &(TrackId, ClipId), window, cx| {
                let is_midi = ws
                    .snapshot
                    .tracks
                    .iter()
                    .any(|t| &t.id == tid && t.kind == TrackKind::Midi);
                if ws.select_clip_with_flush(tid.clone(), cid.clone(), is_midi, cx) {
                    ws.zone1_paint_state.schedule_next_frame_wake(window);
                }
            }),
        )
        .on_select_track(cx.listener(|ws, tid: &TrackId, window, cx| {
            if ws.select_track_with_flush(Some(tid.clone()), cx) {
                ws.zone1_paint_state.schedule_next_frame_wake(window);
            }
        }))
        .on_drop_media(cx.listener(|ws, evt: &TimelineDropEvent, _, cx| {
            ws.import_media_paths(
                evt.paths.clone(),
                evt.target_track_id.clone(),
                evt.place_at_tick,
                cx,
            );
        }));
        if track.kind == TrackKind::Audio {
            clip_lane = clip_lane.waveform_probe(Arc::clone(&self.waveform_paint_probe));
        }
        if idx == 0 {
            clip_lane = clip_lane.playhead_probe(Arc::clone(&self.timeline_playhead_probe));
        }

        div()
            .id(SharedString::from(format!("track-row-{}", track.id)))
            .h(px(56.0))
            .w_full()
            .flex_shrink_0()
            .border_b_1()
            .border_color(theme.border_subtle)
            .flex()
            .flex_row()
            .child(
                div()
                    .id(SharedString::from(format!("track-hdr-{}", track.id)))
                    .w(px(TRACK_HEADER_WIDTH_PX))
                    .h_full()
                    .px(px(8.0))
                    .bg(header_bg)
                    .border_r_1()
                    .border_color(theme.border_strong)
                    .cursor(CursorStyle::PointingHand)
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(6.0))
                    .on_click(cx.listener(move |ws, _: &ClickEvent, window, cx| {
                        if ws.select_track_with_flush(Some(track_id_select.clone()), cx) {
                            ws.zone1_paint_state.schedule_next_frame_wake(window);
                        }
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(theme.text_primary)
                                    .child(SharedString::from(format!(
                                        "{:02} {}",
                                        idx + 1,
                                        track.name
                                    ))),
                            )
                            .child(
                                div()
                                    .text_size(px(10.0))
                                    .text_color(theme.text_muted)
                                    .child(SharedString::from(format!(
                                        "{kind_badge} · {}",
                                        format_gain_db(track.gain_db)
                                    ))),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(4.0))
                            .child(
                                StudioButton::new(
                                    SharedString::from(format!("trk-mute-{}", track.id)),
                                    "M",
                                )
                                .size(StudioButtonSize::Compact)
                                .active(current_mute)
                                .on_click(cx.listener(
                                    move |ws, _: &ClickEvent, _, cx| {
                                        ws.dispatch_project_command(
                                            ProjectCommand::SetTrackMute {
                                                track_id: track_id_mute.clone(),
                                                mute: !current_mute,
                                            },
                                            cx,
                                        );
                                    },
                                )),
                            )
                            .child(
                                StudioButton::new(
                                    SharedString::from(format!("trk-solo-{}", track.id)),
                                    "S",
                                )
                                .size(StudioButtonSize::Compact)
                                .active(current_solo)
                                .on_click(cx.listener(
                                    move |ws, _: &ClickEvent, _, cx| {
                                        ws.dispatch_project_command(
                                            ProjectCommand::SetTrackSolo {
                                                track_id: track_id_solo.clone(),
                                                solo: !current_solo,
                                            },
                                            cx,
                                        );
                                    },
                                )),
                            )
                            .child(
                                PeakMeter::from_telemetry(
                                    SharedString::from(format!("trk-meter-{}", track.id)),
                                    Arc::clone(&self.telemetry),
                                    idx,
                                )
                                .w(px(8.0))
                                .h(px(38.0)),
                            ),
                    ),
            )
            .child(clip_lane)
            .into_any_element()
    }

    fn render_zone3_bottom_drawer(
        &self,
        theme: &StudioTheme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let active_tab = self.layout.active_inspector_tab;
        let selected_track = self
            .selected_track_id
            .as_ref()
            .and_then(|sel| self.snapshot.tracks.iter().find(|t| &t.id == sel))
            .or_else(|| self.snapshot.tracks.first());

        let tabs: Vec<_> = InspectorTab::ALL
            .into_iter()
            .map(|tab| {
                let selector = match tab {
                    InspectorTab::PianoRoll => "tab-piano-roll",
                    InspectorTab::MacroRackAndDevices => "tab-macro-rack",
                    InspectorTab::Mixer => "tab-mixer",
                };
                StudioButton::new(SharedString::from(selector), tab.label())
                    .size(StudioButtonSize::Compact)
                    .active(active_tab == tab)
                    .debug_selector(selector)
                    .on_click(cx.listener(move |ws, _: &ClickEvent, _, cx| {
                        ws.set_inspector_tab(tab, cx);
                    }))
            })
            .collect();

        let tab_body = match active_tab {
            InspectorTab::PianoRoll => self.render_piano_roll_tab(selected_track, cx),
            InspectorTab::MacroRackAndDevices => self.render_macro_rack_tab(selected_track, cx),
            InspectorTab::Mixer => self.render_mixer_tab(selected_track, cx),
        };

        div()
            .id("zone-3-bottom-drawer")
            .debug_selector(|| "zone-3-bottom-drawer".to_owned())
            .h(px(self.layout.bottom_drawer_height_px))
            .w_full()
            .flex_shrink_0()
            .bg(theme.panel_primary)
            .border_t_1()
            .border_color(theme.border_strong)
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(
                div()
                    .h(px(34.0))
                    .w_full()
                    .px(px(10.0))
                    .bg(theme.surface_chrome)
                    .border_b_1()
                    .border_color(theme.border_subtle)
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .children(tabs),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(theme.text_secondary)
                            .child(SharedString::from(match selected_track {
                                Some(trk) => format!("Selected: {}", trk.name),
                                None => "No track selected".to_owned(),
                            })),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .p(px(4.0))
                    .overflow_hidden()
                    .child(tab_body),
            )
            .into_any_element()
    }

    fn render_piano_roll_tab(
        &self,
        selected_track: Option<&Arc<TrackSnapshot>>,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        PianoRoll::new(
            "workspace-piano-roll",
            self.piano_roll.clone(),
            selected_track.cloned(),
            self.snapshot.transport.scale,
            self.snapshot.transport.time_signature,
            self.snapshot.transport.ppq,
        )
        .on_select_clip(cx.listener(|ws, cid: &ClipId, _, cx| {
            ws.selected_clip_id = Some(cid.clone());
            cx.notify();
        }))
        .on_command(cx.listener(|ws, cmd: &ProjectCommand, _, cx| {
            ws.dispatch_project_command(cmd.clone(), cx);
        }))
        .into_any_element()
    }

    fn render_macro_rack_tab(
        &self,
        selected_track: Option<&Arc<TrackSnapshot>>,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        MacroRackView::new("workspace-macro-rack", selected_track.cloned())
            .on_command(cx.listener(|ws, cmd: &ProjectCommand, _, cx| {
                ws.dispatch_project_command(cmd.clone(), cx);
            }))
            .into_any_element()
    }

    fn render_mixer_tab(
        &self,
        selected_track: Option<&Arc<TrackSnapshot>>,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        MixerConsoleView::new(
            "workspace-mixer-console",
            self.snapshot.clone(),
            Arc::clone(&self.telemetry),
        )
        .selected_track_id(selected_track.map(|t| t.id.clone()))
        .wake_frames(Arc::clone(&self.mixer_wake_frames))
        .paint_probe(Arc::clone(&self.mixer_meter_probe))
        .on_command(cx.listener(|ws, cmd: &ProjectCommand, _, cx| {
            ws.dispatch_project_command(cmd.clone(), cx);
        }))
        .on_select_track(cx.listener(|ws, tid: &TrackId, window, cx| {
            if ws.select_track_with_flush(Some(tid.clone()), cx) {
                ws.zone1_paint_state.schedule_next_frame_wake(window);
            }
        }))
        .into_any_element()
    }

    fn render_zone4_crew_dock(
        &self,
        _theme: &StudioTheme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let chat_focused = self.chat_input_focus.is_focused(window);
        let diff_state = MusicalDiffBarState::from_snapshot(&self.snapshot);

        CrewChatDock::new(
            self.layout.crew_dock_width_px,
            self.chat_feed.clone(),
            diff_state,
            self.chat_input_focus.clone(),
            chat_focused,
        )
        .on_toggle_harness_menu(cx.listener(Self::on_toggle_harness_menu_click))
        .on_select_harness(cx.listener(Self::on_select_harness_click))
        .on_cancel_turn(cx.listener(Self::on_cancel_crew_turn_click))
        .on_select_role_target(cx.listener(Self::on_select_crew_role_target))
        .on_audition_pill(cx.listener(Self::on_audition_pill_click))
        .on_select_quick_choice(cx.listener(Self::on_select_quick_choice_click))
        .on_select_ab_slot(cx.listener(Self::on_select_ab_slot_click))
        .on_accept_preview(cx.listener(Self::on_accept_preview_click))
        .on_revert_preview(cx.listener(Self::on_revert_preview_click))
        .on_select_autocomplete(cx.listener(Self::on_select_mention_autocomplete))
        .on_input_mouse_down(cx.listener(Self::on_chat_input_mouse_down))
        .on_input_key_down(cx.listener(Self::on_chat_key_down))
        .on_send_click(cx.listener(Self::on_chat_send_click))
        .into_any_element()
    }
}

impl Focusable for IsorWorkspace {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.workspace_focus.clone()
    }
}

impl Render for IsorWorkspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_count = self.render_count.saturating_add(1);

        let theme = StudioTheme::global_or_default(cx);
        let chat_focused = self.chat_input_focus.is_focused(window);
        let sample_input_focused = self.is_sample_browser_input_focused(window);
        let mut root_context = String::from(KEY_CONTEXT_WORKSPACE);
        if self.snapshot.has_pending_preview {
            root_context.push(' ');
            root_context.push_str(KEY_CONTEXT_PENDING_PREVIEW);
        }
        if chat_focused {
            root_context.push(' ');
            root_context.push_str(KEY_CONTEXT_CHAT_INPUT);
        } else if sample_input_focused {
            root_context.push(' ');
            root_context.push_str(KEY_CONTEXT_SAMPLE_BROWSER_INPUT);
        } else if self.computer_midi.is_armed() {
            root_context.push(' ');
            root_context.push_str(KEY_CONTEXT_COMPUTER_KEYBOARD);
        }
        if self.export_dialog.is_open {
            root_context.push(' ');
            root_context.push_str(KEY_CONTEXT_EXPORT_DIALOG);
        }
        if self.sample_browser.is_open {
            root_context.push(' ');
            root_context.push_str(KEY_CONTEXT_SAMPLE_BROWSER);
        }

        let top_bar = self.render_zone1_top_bar(&theme, cx);
        let sample_browser_panel = self
            .sample_browser
            .is_open
            .then(|| render_sample_browser_panel(self, &theme, window, cx));
        let timeline = self.render_zone2_timeline(&theme, cx);
        let bottom_drawer = self
            .layout
            .bottom_drawer_open
            .then(|| self.render_zone3_bottom_drawer(&theme, cx));
        let crew_dock = self
            .layout
            .crew_dock_open
            .then(|| self.render_zone4_crew_dock(&theme, window, cx));

        let mut center_column = div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(timeline);

        if let Some(drawer) = bottom_drawer {
            center_column = center_column.child(drawer);
        }

        let mut body_row = div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_row()
            .overflow_hidden();

        if let Some(browser) = sample_browser_panel {
            body_row = body_row.child(browser);
        }

        body_row = body_row.child(center_column);

        if let Some(dock) = crew_dock {
            body_row = body_row.child(dock);
        }

        let mut root = div()
            .id("isor-workspace-root")
            .relative()
            .size_full()
            .bg(theme.surface_canvas)
            .text_color(theme.text_primary)
            .key_context(root_context.as_str())
            .track_focus(&self.workspace_focus)
            .on_action(cx.listener(Self::on_toggle_play_action))
            .on_action(cx.listener(Self::on_return_to_start_action))
            .on_action(cx.listener(Self::on_toggle_loop_action))
            .on_action(cx.listener(Self::on_toggle_computer_keyboard_action))
            .on_action(cx.listener(Self::on_undo_action))
            .on_action(cx.listener(Self::on_redo_action))
            .on_action(cx.listener(Self::on_toggle_bottom_drawer_action))
            .on_action(cx.listener(Self::on_toggle_crew_dock_action))
            .on_action(cx.listener(Self::on_focus_chat_action))
            .on_action(cx.listener(Self::on_blur_chat_action))
            .on_action(cx.listener(Self::on_toggle_ab_action))
            .on_action(cx.listener(Self::on_accept_preview_action))
            .on_action(cx.listener(Self::on_revert_preview_action))
            .on_action(cx.listener(Self::on_open_export_dialog_action))
            .on_action(cx.listener(Self::on_close_export_dialog_action))
            .on_action(cx.listener(Self::on_toggle_sample_browser_action))
            .on_action(cx.listener(Self::on_close_sample_browser_action))
            .on_key_down(cx.listener(Self::on_workspace_key_down))
            .on_key_up(cx.listener(Self::on_workspace_key_up))
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(top_bar)
            .child(body_row);

        if self.export_dialog.is_open {
            root = root.child(render_export_dialog_overlay(self, &theme, cx));
        }

        root
    }
}
