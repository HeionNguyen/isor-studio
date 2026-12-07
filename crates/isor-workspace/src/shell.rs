use std::sync::Arc;

use gpui::prelude::*;
use gpui::{
    AnyElement, App, ClickEvent, CursorStyle, Entity, FocusHandle, Focusable, KeyDownEvent,
    KeyUpEvent, MouseButton, MouseDownEvent, SharedString, Subscription, Task, Window, div, px,
};
use isor_core::{ClipId, SamplePos, Scale, TempoMap, TrackId};
use isor_protocol::{
    AbSlot, BackendEvent, CrewChatRequest, CrewRole, LiveMidiMessage, LiveMidiSource, LoopRange,
    ProjectCommand, RealtimeTelemetryReader, SessionViewSnapshot, StudioBackendHandle, TrackKind,
    TrackSnapshot, async_channel,
};
use isor_timeline_ui::{
    ChordTrackStrip, MidiClipLane, PianoRoll, PianoRollState, PlayheadPaintProbe, SongBlockRuler,
    build_transport_tempo_map, format_dual_playhead_clock, toggle_or_init_loop_range,
};
use isor_ui_kit::{
    Fader, FaderChangeEvent, NormalizedValue, PeakMeter, RotaryKnob, StudioButton,
    StudioButtonSize, StudioButtonVariant, StudioTheme, format_gain_db,
};

use crate::actions::{
    AcceptPreviewAction, BlurChat, FocusChat, KEY_CONTEXT_CHAT_INPUT,
    KEY_CONTEXT_COMPUTER_KEYBOARD, KEY_CONTEXT_PENDING_PREVIEW, KEY_CONTEXT_WORKSPACE, Redo,
    ReturnToStart, RevertPreviewAction, ToggleAbPreview, ToggleBottomDrawer,
    ToggleComputerKeyboard, ToggleCrewDock, ToggleLoop, TogglePlay, Undo,
    register_workspace_keybindings,
};
use crate::backend_bridge::{
    BackendDispatchJob, DEFAULT_COMMAND_QUEUE_CAPACITY, ErasedStudioBackend,
};
use crate::computer_midi::{ComputerMidiController, ComputerMidiKeyOutcome};
use crate::state::{
    ChatEntry, DEFAULT_MACRO_LABELS, InspectorTab, TRACK_HEADER_WIDTH_PX, WorkspaceLayoutConfig,
    compute_timeline_bar_span, crew_role_tag, format_playhead_clocks, parse_crew_chat_request,
};
use crate::transport_bar::{
    DEFAULT_MIDI_WAKE_FRAMES, Zone1TelemetryPaintState, clamp_transport_bpm, cycle_scale_mode,
    cycle_scale_root, cycle_time_signature, render_zone1_transport_bar, step_transport_bpm,
};

/// Single-Window 4-Zone Linear GPUI Shell for `isor-studio`.
pub struct IsorWorkspace {
    pub(crate) telemetry: Arc<dyn RealtimeTelemetryReader>,
    dispatch_tx: async_channel::Sender<BackendDispatchJob>,
    pub(crate) snapshot: SessionViewSnapshot,
    tempo_map: Arc<TempoMap>,
    pub(crate) layout: WorkspaceLayoutConfig,
    pub(crate) computer_midi: ComputerMidiController,
    zone1_paint_state: Arc<Zone1TelemetryPaintState>,
    timeline_playhead_probe: Arc<PlayheadPaintProbe>,
    render_count: usize,
    selected_track_id: Option<TrackId>,
    selected_clip_id: Option<ClipId>,
    piano_roll: Entity<PianoRollState>,
    macro_values: [NormalizedValue; 8],
    explicit_crew_target: Option<CrewRole>,
    chat_draft: String,
    chat_log: Vec<ChatEntry>,
    last_error: Option<String>,
    workspace_focus: FocusHandle,
    chat_input_focus: FocusHandle,
    _focus_subscriptions: [Subscription; 2],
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
        let (error_tx, error_rx) = async_channel::bounded::<String>(DEFAULT_COMMAND_QUEUE_CAPACITY);

        let bg_backend = Arc::clone(&backend);
        let dispatch_worker = cx.background_executor().spawn(async move {
            while let Ok(job) = dispatch_rx.recv().await {
                let outcome = match job {
                    BackendDispatchJob::Command(cmd) => bg_backend.send_command(cmd),
                    BackendDispatchJob::ChatTurn(req) => {
                        bg_backend.submit_chat_turn(req).map(|_| ())
                    }
                };
                if let Err(err) = outcome {
                    let _ = error_tx.try_send(err.to_string());
                }
            }
        });

        let dispatch_task = cx.spawn(async move |this, cx| {
            let _bg = dispatch_worker;
            while let Ok(err_msg) = error_rx.recv().await {
                if this
                    .update(cx, |ws, cx| {
                        ws.last_error = Some(err_msg);
                        cx.notify();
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
        let on_chat_focus = cx.on_focus(&chat_input_focus, window, |ws, window, cx| {
            if ws.flush_computer_midi_notes(cx) {
                ws.zone1_paint_state.schedule_next_frame_wake(window);
            }
            cx.notify();
        });
        let on_chat_blur = cx.on_blur(&chat_input_focus, window, |_, _, cx| {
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

        Self {
            telemetry,
            dispatch_tx,
            snapshot: initial_snapshot,
            tempo_map,
            layout: WorkspaceLayoutConfig::default(),
            computer_midi: ComputerMidiController::new(),
            zone1_paint_state: Arc::new(Zone1TelemetryPaintState::new()),
            timeline_playhead_probe: Arc::new(PlayheadPaintProbe::new()),
            render_count: 0,
            selected_track_id,
            selected_clip_id,
            piano_roll,
            macro_values: [NormalizedValue::HALF; 8],
            explicit_crew_target: None,
            chat_draft: String::new(),
            chat_log: Vec::new(),
            last_error: None,
            workspace_focus,
            chat_input_focus,
            _focus_subscriptions: [on_chat_focus, on_chat_blur],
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
    pub fn chat_draft(&self) -> &str {
        &self.chat_draft
    }

    pub fn set_chat_draft(&mut self, draft: impl Into<String>, cx: &mut Context<Self>) {
        self.chat_draft = draft.into();
        cx.notify();
    }

    #[must_use]
    pub fn chat_log(&self) -> &[ChatEntry] {
        &self.chat_log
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

    /// Enqueues a [`ProjectCommand`] for non-blocking execution on `cx.background_executor()`.
    pub fn dispatch_project_command(&mut self, cmd: ProjectCommand, cx: &mut Context<Self>) {
        if let Err(err) = self.dispatch_tx.try_send(BackendDispatchJob::Command(cmd)) {
            self.last_error = Some(format!("command queue unavailable: {err}"));
            cx.notify();
        }
    }

    /// Submits a [`CrewChatRequest`] asynchronously via `cx.background_executor()`.
    pub fn submit_chat_request(&mut self, req: CrewChatRequest, cx: &mut Context<Self>) {
        self.chat_log.push(ChatEntry::UserPrompt {
            prompt: req.prompt.clone(),
            target: req.explicit_target,
        });
        if let Err(err) = self.dispatch_tx.try_send(BackendDispatchJob::ChatTurn(req)) {
            self.last_error = Some(format!("chat queue unavailable: {err}"));
        }
        cx.notify();
    }

    /// Parses and submits `self.chat_draft` if non-empty, clearing the draft buffer.
    pub fn submit_current_chat(&mut self, cx: &mut Context<Self>) {
        if let Some(req) = parse_crew_chat_request(&self.chat_draft, self.explicit_crew_target) {
            self.chat_draft.clear();
            self.submit_chat_request(req, cx);
        }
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
                        st.select_clip(desired_clip);
                    }
                    st.sync_with_track(active_track);
                });
                self.selected_clip_id = self.piano_roll.read(cx).selected_clip_id().cloned();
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
            }
            BackendEvent::TurnStarted { turn_id, role } => {
                self.chat_log.push(ChatEntry::CrewTurn {
                    turn_id,
                    role,
                    completed: false,
                });
            }
            BackendEvent::TurnCompleted { turn_id } => {
                if let Some(ChatEntry::CrewTurn { completed, .. }) = self
                    .chat_log
                    .iter_mut()
                    .rev()
                    .find(|entry| matches!(entry, ChatEntry::CrewTurn { turn_id: id, .. } if *id == turn_id))
                {
                    *completed = true;
                }
            }
            BackendEvent::Diagnostic { message } => {
                self.chat_log.push(ChatEntry::Diagnostic { message });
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
        if self.chat_input_focus.is_focused(window) {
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
        if self.chat_input_focus.is_focused(window) {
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
        if self.chat_input_focus.is_focused(window) || self.computer_midi.is_armed() {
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

    pub(crate) fn on_undo_action(&mut self, _: &Undo, _window: &mut Window, cx: &mut Context<Self>) {
        if self.snapshot.can_undo && !self.snapshot.has_pending_preview {
            self.dispatch_project_command(ProjectCommand::Undo, cx);
        }
    }

    pub(crate) fn on_redo_action(&mut self, _: &Redo, _window: &mut Window, cx: &mut Context<Self>) {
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

    fn on_chat_key_down(
        &mut self,
        event: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mods = event.keystroke.modifiers;
        if mods.platform || mods.control || mods.alt {
            return;
        }

        let key = event.keystroke.key.as_str();
        if key == "backspace" {
            let _ = self.chat_draft.pop();
            cx.notify();
            return;
        }
        if key == "enter" {
            self.submit_current_chat(cx);
            return;
        }
        if key == "space" {
            self.chat_draft.push(' ');
            cx.notify();
            return;
        }
        if let Some(ref ch) = event.keystroke.key_char {
            if !ch.chars().any(char::is_control) {
                self.chat_draft.push_str(ch);
                cx.notify();
            }
        } else if key.len() == 1 {
            let ch = if mods.shift {
                key.to_ascii_uppercase()
            } else {
                key.to_owned()
            };
            self.chat_draft.push_str(&ch);
            cx.notify();
        }
    }

    fn on_workspace_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.chat_input_focus.is_focused(window) {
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
        if let Some(msg) = self.computer_midi.handle_key_up(event.keystroke.key.as_str()) {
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
                    if ws.chat_input_focus.is_focused(window) {
                        ws.workspace_focus.focus(window);
                        cx.notify();
                    }
                }),
            )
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
        .on_select_clip(cx.listener(|ws, (tid, cid): &(TrackId, ClipId), window, cx| {
            if ws.select_clip_with_flush(tid.clone(), cid.clone(), true, cx) {
                ws.zone1_paint_state.schedule_next_frame_wake(window);
            }
        }))
        .on_select_track(cx.listener(|ws, tid: &TrackId, window, cx| {
            if ws.select_track_with_flush(Some(tid.clone()), cx) {
                ws.zone1_paint_state.schedule_next_frame_wake(window);
            }
        }));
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
            InspectorTab::MacroRackAndDevices => {
                self.render_macro_rack_tab(selected_track, theme, cx)
            }
            InspectorTab::Mixer => self.render_mixer_tab(theme, cx),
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
                    .p(px(10.0))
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
        theme: &StudioTheme,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let rack_title = match selected_track.and_then(|t| t.rack_file.as_ref()) {
            Some(rack) => format!("8-Knob Smart Macro Rack — {rack}"),
            None => "8-Knob Smart Macro Rack — Default Core Chain".to_owned(),
        };

        let knobs: Vec<_> = DEFAULT_MACRO_LABELS
            .into_iter()
            .enumerate()
            .map(|(slot_idx, label)| {
                let current = self.macro_values[slot_idx].get();
                RotaryKnob::new(
                    SharedString::from(format!("macro-knob-{slot_idx}")),
                    label,
                    current,
                )
                .default_value(0.5)
                .on_change(cx.listener(
                    move |ws, next_val: &NormalizedValue, _, cx| {
                        ws.macro_values[slot_idx] = *next_val;
                        cx.notify();
                    },
                ))
            })
            .collect();

        div()
            .size_full()
            .flex()
            .flex_col()
            .justify_between()
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(theme.text_primary)
                    .child(SharedString::from(rack_title)),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(16.0))
                    .children(knobs),
            )
            .into_any_element()
    }

    fn render_mixer_tab(&self, theme: &StudioTheme, cx: &mut Context<Self>) -> gpui::AnyElement {
        let strips: Vec<_> = self
            .snapshot
            .tracks
            .iter()
            .enumerate()
            .map(|(idx, track)| {
                let track_id_gain = track.id.clone();
                let track_id_pan = track.id.clone();
                let pan_norm = RotaryKnob::pan_to_normalized(track.pan).get();
                div()
                    .w(px(76.0))
                    .h_full()
                    .p(px(6.0))
                    .rounded(px(4.0))
                    .bg(theme.panel_secondary)
                    .border_1()
                    .border_color(theme.border_subtle)
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(theme.text_primary)
                            .child(SharedString::from(track.name.to_string())),
                    )
                    .child(
                        RotaryKnob::new(
                            SharedString::from(format!("mixer-pan-{}", track.id)),
                            "Pan",
                            pan_norm,
                        )
                        .diameter(px(26.0))
                        .bipolar(true)
                        .default_value(0.5)
                        .on_change(cx.listener(
                            move |ws, norm_val: &NormalizedValue, _, cx| {
                                let pan = RotaryKnob::normalized_to_pan(*norm_val);
                                ws.dispatch_project_command(
                                    ProjectCommand::SetTrackPan {
                                        track_id: track_id_pan.clone(),
                                        pan,
                                    },
                                    cx,
                                );
                            },
                        )),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(4.0))
                            .child(
                                Fader::from_db(
                                    SharedString::from(format!("mixer-fader-{}", track.id)),
                                    track.gain_db,
                                )
                                .length(px(86.0))
                                .on_change(cx.listener(
                                    move |ws, evt: &FaderChangeEvent, _, cx| {
                                        ws.dispatch_project_command(
                                            ProjectCommand::SetTrackGainDb {
                                                track_id: track_id_gain.clone(),
                                                gain_db: evt.gain_db,
                                            },
                                            cx,
                                        );
                                    },
                                )),
                            )
                            .child(
                                PeakMeter::from_telemetry(
                                    SharedString::from(format!("mixer-meter-{}", track.id)),
                                    Arc::clone(&self.telemetry),
                                    idx,
                                )
                                .w(px(8.0))
                                .h(px(86.0)),
                            ),
                    )
                    .into_any_element()
            })
            .collect();

        let master_gain = self.snapshot.master.gain_db;
        let master_ceiling = self.snapshot.master.limiter_ceiling_dbtp;

        div()
            .size_full()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .overflow_hidden()
            .children(strips)
            .child(
                div()
                    .w(px(92.0))
                    .h_full()
                    .p(px(6.0))
                    .rounded(px(4.0))
                    .bg(theme.surface_elevated)
                    .border_1()
                    .border_color(theme.border_strong)
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(theme.accent_primary)
                            .child("Master"),
                    )
                    .child(
                        Fader::from_db("mixer-master-fader", master_gain)
                            .length(px(96.0))
                            .on_change(cx.listener(|ws, evt: &FaderChangeEvent, _, cx| {
                                ws.dispatch_project_command(
                                    ProjectCommand::SetMasterGainDb(evt.gain_db),
                                    cx,
                                );
                            })),
                    )
                    .child(
                        div()
                            .text_size(px(10.0))
                            .text_color(theme.text_muted)
                            .child(SharedString::from(format!("Ceil {master_ceiling:.1} dBTP"))),
                    ),
            )
            .into_any_element()
    }

    #[allow(clippy::too_many_lines)]
    fn render_zone4_crew_dock(
        &self,
        theme: &StudioTheme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let chat_focused = self.chat_input_focus.is_focused(window);
        let role_options: [(Option<CrewRole>, &str); 5] = [
            (None, "Auto"),
            (Some(CrewRole::Producer), "@producer"),
            (Some(CrewRole::Composer), "@composer"),
            (Some(CrewRole::Sound), "@sound"),
            (Some(CrewRole::Mixer), "@mixer"),
        ];

        let role_buttons: Vec<_> = role_options
            .into_iter()
            .map(|(target, label)| {
                StudioButton::new(SharedString::from(format!("crew-role-{label}")), label)
                    .size(StudioButtonSize::Compact)
                    .active(self.explicit_crew_target == target)
                    .on_click(cx.listener(move |ws, _: &ClickEvent, _, cx| {
                        ws.explicit_crew_target = target;
                        cx.notify();
                    }))
            })
            .collect();

        let feed_items: Vec<_> = if self.chat_log.is_empty() {
            vec![
                div()
                    .p(px(10.0))
                    .rounded(px(4.0))
                    .bg(theme.panel_secondary)
                    .border_1()
                    .border_color(theme.border_subtle)
                    .text_size(px(11.0))
                    .text_color(theme.text_secondary)
                    .child(
                        "Studio Crew ready. Describe a musical idea or address @producer, @composer, @sound, or @mixer.",
                    )
                    .into_any_element(),
            ]
        } else {
            self.chat_log
                .iter()
                .map(|entry| match entry {
                    ChatEntry::UserPrompt { prompt, target } => {
                        let prefix = target.map_or("You", crew_role_tag);
                        div()
                            .p(px(8.0))
                            .rounded(px(4.0))
                            .bg(theme.panel_secondary)
                            .border_1()
                            .border_color(theme.border_subtle)
                            .text_size(px(11.0))
                            .text_color(theme.text_primary)
                            .child(SharedString::from(format!("[{prefix}] {prompt}")))
                            .into_any_element()
                    }
                    ChatEntry::CrewTurn {
                        turn_id,
                        role,
                        completed,
                    } => div()
                        .p(px(8.0))
                        .rounded(px(4.0))
                        .bg(theme.surface_elevated)
                        .border_1()
                        .border_color(theme.accent_primary)
                        .text_size(px(11.0))
                        .text_color(theme.accent_primary)
                        .child(SharedString::from(format!(
                            "[{} · Turn #{}] {}",
                            crew_role_tag(*role),
                            turn_id.0,
                            if *completed {
                                "Completed"
                            } else {
                                "Working..."
                            }
                        )))
                        .into_any_element(),
                    ChatEntry::Diagnostic { message } => div()
                        .p(px(8.0))
                        .rounded(px(4.0))
                        .bg(theme.surface_input)
                        .border_1()
                        .border_color(theme.accent_danger)
                        .text_size(px(11.0))
                        .text_color(theme.accent_danger)
                        .child(SharedString::from(message.clone()))
                        .into_any_element(),
                })
                .collect()
        };

        let mut dock = div()
            .id("zone-4-crew-dock")
            .debug_selector(|| "zone-4-crew-dock".to_owned())
            .w(px(self.layout.crew_dock_width_px))
            .h_full()
            .flex_shrink_0()
            .bg(theme.panel_primary)
            .border_l_1()
            .border_color(theme.border_strong)
            .flex()
            .flex_col()
            .overflow_hidden()
            // Crew Header
            .child(
                div()
                    .p(px(10.0))
                    .bg(theme.surface_chrome)
                    .border_b_1()
                    .border_color(theme.border_subtle)
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(theme.text_primary)
                            .child("Studio Crew (1 Room · 2 Modes)"),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .gap(px(4.0))
                            .children(role_buttons),
                    ),
            )
            // Conversation Feed
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .p(px(10.0))
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .overflow_hidden()
                    .children(feed_items),
            );

        // Conditional Sticky Musical Diff A/B Bar
        if self.snapshot.has_pending_preview {
            dock = dock.child(self.render_sticky_ab_bar(theme, cx));
        }

        // Chat Input Bar
        let input_border = if chat_focused {
            theme.border_focus
        } else {
            theme.border_strong
        };
        let input_display = if self.chat_draft.is_empty() {
            (
                SharedString::from("Describe idea or @bot..."),
                theme.text_muted,
            )
        } else {
            (
                SharedString::from(self.chat_draft.clone()),
                theme.text_primary,
            )
        };

        dock.child(
            div()
                .p(px(10.0))
                .bg(theme.surface_chrome)
                .border_t_1()
                .border_color(theme.border_subtle)
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(
                    div()
                        .id("crew-chat-input")
                        .debug_selector(|| "crew-chat-input".to_owned())
                        .key_context(KEY_CONTEXT_CHAT_INPUT)
                        .track_focus(&self.chat_input_focus)
                        .flex_1()
                        .h(px(32.0))
                        .px(px(8.0))
                        .rounded(px(4.0))
                        .bg(theme.surface_input)
                        .border_1()
                        .border_color(input_border)
                        .cursor(CursorStyle::IBeam)
                        .flex()
                        .items_center()
                        .overflow_hidden()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|ws, _: &MouseDownEvent, window, cx| {
                                if ws.flush_computer_midi_notes(cx) {
                                    ws.zone1_paint_state.schedule_next_frame_wake(window);
                                }
                                ws.chat_input_focus.focus(window);
                                cx.notify();
                            }),
                        )
                        .on_key_down(cx.listener(Self::on_chat_key_down))
                        .child(
                            div()
                                .text_size(px(12.0))
                                .text_color(input_display.1)
                                .child(input_display.0),
                        ),
                )
                .child(
                    StudioButton::new("crew-chat-send", "Send")
                        .variant(StudioButtonVariant::Primary)
                        .disabled(self.chat_draft.trim().is_empty())
                        .debug_selector("crew-chat-send")
                        .on_click(cx.listener(|ws, _: &ClickEvent, _, cx| {
                            ws.submit_current_chat(cx);
                        })),
                ),
        )
        .into_any_element()
    }

    fn render_sticky_ab_bar(&self, theme: &StudioTheme, cx: &mut Context<Self>) -> AnyElement {
        let active_slot = self.snapshot.active_ab_slot;
        let diff_summary = self.snapshot.pending_diff.as_ref().map_or_else(
            || "Pending Studio Crew Preview".to_owned(),
            |d| d.summary.to_string(),
        );

        let metrics_text = self.snapshot.pending_diff.as_ref().map(|diff| {
            let lufs = diff
                .integrated_lufs
                .map_or_else(|| "-- LUFS".to_owned(), |v| format!("{v:.1} LUFS"));
            let peak = diff
                .true_peak_dbtp
                .map_or_else(|| "-- dBTP".to_owned(), |v| format!("{v:.1} dBTP"));
            format!("{lufs} · Peak {peak} · {} Clips", diff.clipped_samples)
        });

        let mut card = div()
            .id("sticky-ab-bar")
            .debug_selector(|| "sticky-ab-bar".to_owned())
            .mx(px(10.0))
            .mb(px(8.0))
            .p(px(10.0))
            .rounded(px(6.0))
            .bg(theme.surface_elevated)
            .border_1()
            .border_color(theme.accent_preview_b)
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(theme.text_primary)
                    .child(SharedString::from(format!("Musical Diff: {diff_summary}"))),
            );

        if let Some(metrics) = metrics_text {
            card = card.child(
                div()
                    .text_size(px(10.0))
                    .text_color(theme.text_secondary)
                    .child(SharedString::from(metrics)),
            );
        }

        card.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(4.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.0))
                        .child(
                            StudioButton::new("ab-slot-a-btn", "A: Original")
                                .size(StudioButtonSize::Compact)
                                .active(active_slot == AbSlot::OriginalA)
                                .debug_selector("ab-slot-a-btn")
                                .on_click(cx.listener(|ws, _: &ClickEvent, _, cx| {
                                    ws.dispatch_project_command(
                                        ProjectCommand::SetAbSlot(AbSlot::OriginalA),
                                        cx,
                                    );
                                })),
                        )
                        .child(
                            StudioButton::new("ab-slot-b-btn", "B: Preview *")
                                .size(StudioButtonSize::Compact)
                                .variant(StudioButtonVariant::PreviewB)
                                .active(active_slot == AbSlot::PreviewB)
                                .debug_selector("ab-slot-b-btn")
                                .on_click(cx.listener(|ws, _: &ClickEvent, _, cx| {
                                    ws.dispatch_project_command(
                                        ProjectCommand::SetAbSlot(AbSlot::PreviewB),
                                        cx,
                                    );
                                })),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.0))
                        .child(
                            StudioButton::new("ab-revert-btn", "Revert")
                                .size(StudioButtonSize::Compact)
                                .variant(StudioButtonVariant::Danger)
                                .debug_selector("ab-revert-btn")
                                .on_click(cx.listener(|ws, _: &ClickEvent, _, cx| {
                                    ws.dispatch_project_command(ProjectCommand::RevertPreview, cx);
                                })),
                        )
                        .child(
                            StudioButton::new("ab-accept-btn", "Accept")
                                .size(StudioButtonSize::Compact)
                                .variant(StudioButtonVariant::Play)
                                .active(true)
                                .debug_selector("ab-accept-btn")
                                .on_click(cx.listener(|ws, _: &ClickEvent, _, cx| {
                                    ws.dispatch_project_command(ProjectCommand::AcceptPreview, cx);
                                })),
                        ),
                ),
        )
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
        let mut root_context = String::from(KEY_CONTEXT_WORKSPACE);
        if self.snapshot.has_pending_preview {
            root_context.push(' ');
            root_context.push_str(KEY_CONTEXT_PENDING_PREVIEW);
        }
        if chat_focused {
            root_context.push(' ');
            root_context.push_str(KEY_CONTEXT_CHAT_INPUT);
        } else if self.computer_midi.is_armed() {
            root_context.push(' ');
            root_context.push_str(KEY_CONTEXT_COMPUTER_KEYBOARD);
        }

        let top_bar = self.render_zone1_top_bar(&theme, cx);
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
            .overflow_hidden()
            .child(center_column);

        if let Some(dock) = crew_dock {
            body_row = body_row.child(dock);
        }

        div()
            .id("isor-workspace-root")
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
            .on_key_down(cx.listener(Self::on_workspace_key_down))
            .on_key_up(cx.listener(Self::on_workspace_key_up))
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(top_bar)
            .child(body_row)
    }
}
