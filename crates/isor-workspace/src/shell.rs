use std::sync::Arc;

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Bounds, ClickEvent, CursorStyle, Element, ElementId, FocusHandle, Focusable,
    GlobalElementId, InspectorElementId, KeyDownEvent, LayoutId, MouseButton, MouseDownEvent,
    Pixels, SharedString, Style, StyleRefinement, Styled, Subscription, Task, Window, div, fill,
    point, px, size,
};
use isor_core::{PitchClass, SamplePos, Scale, TrackId};
use isor_protocol::{
    AbSlot, BackendEvent, CrewChatRequest, CrewRole, ProjectCommand, RealtimeTelemetryReader,
    SessionViewSnapshot, StudioBackendHandle, TrackKind, TrackSnapshot, async_channel,
};
use isor_ui_kit::{
    Fader, FaderChangeEvent, NormalizedValue, PeakMeter, RotaryKnob, StudioButton,
    StudioButtonSize, StudioButtonVariant, StudioTheme, format_gain_db, parse_hex_color,
};

use crate::actions::{
    AcceptPreviewAction, BlurChat, FocusChat, KEY_CONTEXT_CHAT_INPUT, KEY_CONTEXT_PENDING_PREVIEW,
    KEY_CONTEXT_WORKSPACE, Redo, RevertPreviewAction, ToggleAbPreview, ToggleBottomDrawer,
    ToggleCrewDock, TogglePlay, Undo, register_workspace_keybindings,
};
use crate::backend_bridge::{
    BackendDispatchJob, DEFAULT_COMMAND_QUEUE_CAPACITY, ErasedStudioBackend,
};
use crate::state::{
    ChatEntry, DEFAULT_MACRO_LABELS, InspectorTab, TOP_BAR_HEIGHT_PX, TRACK_HEADER_WIDTH_PX,
    WorkspaceLayoutConfig, compute_timeline_bar_span, crew_role_tag, format_playhead_clocks,
    parse_crew_chat_request, scale_mode_label,
};

/// Lock-free custom [`Element`] painting the vertical playhead line over Zone 2 arrangement lanes.
///
/// Reads `playhead_samples()` and `sample_rate()` directly during [`Element::paint`] without
/// emitting GPUI `cx.notify()` notifications.
struct TimelinePlayheadOverlay {
    telemetry: Arc<dyn RealtimeTelemetryReader>,
    bpm: f64,
    ticks_per_bar: u64,
    ppq: u32,
    pixels_per_bar: f32,
    style: StyleRefinement,
}

impl TimelinePlayheadOverlay {
    fn new(
        telemetry: Arc<dyn RealtimeTelemetryReader>,
        bpm: f64,
        ticks_per_bar: u64,
        ppq: u32,
        pixels_per_bar: f32,
    ) -> Self {
        Self {
            telemetry,
            bpm,
            ticks_per_bar: ticks_per_bar.max(1),
            ppq: ppq.max(8),
            pixels_per_bar,
            style: StyleRefinement::default(),
        }
        .absolute()
        .top_0()
        .bottom_0()
        .left_0()
        .right_0()
    }
}

impl Styled for TimelinePlayheadOverlay {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}

impl IntoElement for TimelinePlayheadOverlay {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for TimelinePlayheadOverlay {
    type RequestLayoutState = Style;
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        Some(ElementId::Name(SharedString::from(
            "timeline-playhead-overlay",
        )))
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.refine(&self.style);
        let layout_id = window.request_layout(style.clone(), [], cx);
        (layout_id, style)
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Self::PrepaintState {
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let samples = self.telemetry.playhead_samples();
        let sr = self.telemetry.sample_rate().max(1);
        let safe_bpm = if self.bpm.is_finite() && self.bpm > 0.0 {
            self.bpm
        } else {
            120.0
        };
        let seconds = (samples as f64) / f64::from(sr);
        let ticks = (seconds * (safe_bpm / 60.0) * f64::from(self.ppq)).max(0.0);
        let bars_elapsed = (ticks / (self.ticks_per_bar as f64)) as f32;
        let offset_px = bars_elapsed * self.pixels_per_bar;

        let w = f32::from(bounds.size.width);
        let h = f32::from(bounds.size.height);
        if offset_px < 0.0 || offset_px > w || h <= 0.0 {
            return;
        }

        let theme = StudioTheme::global_or_default(cx);
        let line_x = f32::from(bounds.origin.x) + offset_px;
        let top_y = f32::from(bounds.origin.y);
        window.paint_quad(fill(
            Bounds::new(point(px(line_x), px(top_y)), size(px(1.5), px(h))),
            theme.accent_play,
        ));
    }
}

/// Single-Window 4-Zone Linear GPUI Shell for `isor-studio`.
pub struct IsorWorkspace {
    telemetry: Arc<dyn RealtimeTelemetryReader>,
    dispatch_tx: async_channel::Sender<BackendDispatchJob>,
    snapshot: SessionViewSnapshot,
    layout: WorkspaceLayoutConfig,
    selected_track_id: Option<TrackId>,
    macro_values: [NormalizedValue; 8],
    explicit_crew_target: Option<CrewRole>,
    chat_draft: String,
    chat_log: Vec<ChatEntry>,
    last_error: Option<String>,
    workspace_focus: FocusHandle,
    chat_input_focus: FocusHandle,
    _focus_subscriptions: [Subscription; 2],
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
        let (error_tx, error_rx) =
            async_channel::bounded::<String>(DEFAULT_COMMAND_QUEUE_CAPACITY);

        let bg_backend = Arc::clone(&backend);
        let dispatch_worker = cx.background_executor().spawn(async move {
            while let Ok(job) = dispatch_rx.recv().await {
                let outcome = match job {
                    BackendDispatchJob::Command(cmd) => bg_backend.send_command(cmd),
                    BackendDispatchJob::ChatTurn(req) => bg_backend.submit_chat_turn(req).map(|_| ()),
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
        let on_chat_focus = cx.on_focus(&chat_input_focus, window, |_, _, cx| {
            cx.notify();
        });
        let on_chat_blur = cx.on_blur(&chat_input_focus, window, |_, _, cx| {
            cx.notify();
        });
        workspace_focus.focus(window);

        let selected_track_id = initial_snapshot.tracks.first().map(|t| t.id.clone());

        Self {
            telemetry,
            dispatch_tx,
            snapshot: initial_snapshot,
            layout: WorkspaceLayoutConfig::default(),
            selected_track_id,
            macro_values: [NormalizedValue::HALF; 8],
            explicit_crew_target: None,
            chat_draft: String::new(),
            chat_log: Vec::new(),
            last_error: None,
            workspace_focus,
            chat_input_focus,
            _focus_subscriptions: [on_chat_focus, on_chat_blur],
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

    pub fn select_track(&mut self, track_id: Option<TrackId>, cx: &mut Context<Self>) {
        if self.selected_track_id != track_id {
            self.selected_track_id = track_id;
            cx.notify();
        }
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

    // --- GPUI Action Listeners ---

    fn toggle_play_command(&mut self, cx: &mut Context<Self>) {
        let next_playing = !self.snapshot.transport.is_playing;
        self.dispatch_project_command(ProjectCommand::SetPlaying(next_playing), cx);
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

    fn on_undo_action(&mut self, _: &Undo, _window: &mut Window, cx: &mut Context<Self>) {
        if self.snapshot.can_undo {
            self.dispatch_project_command(ProjectCommand::Undo, cx);
        }
    }

    fn on_redo_action(&mut self, _: &Redo, _window: &mut Window, cx: &mut Context<Self>) {
        if self.snapshot.can_redo {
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

    fn on_toggle_crew_dock_action(
        &mut self,
        _: &ToggleCrewDock,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.layout.crew_dock_open = !self.layout.crew_dock_open;
        if self.layout.crew_dock_open {
            self.chat_input_focus.focus(window);
        } else {
            self.workspace_focus.focus(window);
        }
        cx.notify();
    }

    fn on_focus_chat_action(
        &mut self,
        _: &FocusChat,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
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

    // --- Zone Renderers ---

    #[allow(clippy::too_many_lines)]
    fn render_zone1_top_bar(
        &self,
        theme: &StudioTheme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let transport = &self.snapshot.transport;
        let (_, bbt_clock, wall_clock) = format_playhead_clocks(
            self.telemetry.playhead_samples(),
            self.telemetry.sample_rate(),
            transport.bpm,
            transport.time_signature,
            transport.ppq,
        );
        let cpu_pct = f32::from(self.telemetry.rt_cpu_load_permille()) * 0.1;

        let bpm_label = if (transport.bpm.fract()).abs() < 0.005 {
            format!("{:.0} BPM", transport.bpm)
        } else {
            format!("{:.2} BPM", transport.bpm)
        };
        let ts_label = format!("{}", transport.time_signature);
        let scale = transport.scale;
        let key_label = format!(
            "Key: {} {}{}",
            scale.root,
            scale_mode_label(scale.mode),
            if scale.scale_lock { " [Lock]" } else { "" }
        );

        let loop_label = match transport.loop_range {
            Some(lr) if lr.enabled => format!("Loop {}..{}", lr.start_bar, lr.end_bar),
            Some(lr) => format!("Loop {}..{} (Off)", lr.start_bar, lr.end_bar),
            None => "Loop Off".to_owned(),
        };
        let loop_active = transport.loop_range.is_some_and(|lr| lr.enabled);

        let ab_label = match (
            self.snapshot.has_pending_preview,
            self.snapshot.active_ab_slot,
        ) {
            (false, _) => "A (Main)",
            (true, AbSlot::OriginalA) => "A: Original",
            (true, AbSlot::PreviewB) => "B: Preview *",
        };

        div()
            .id("zone-1-top-bar")
            .debug_selector(|| "zone-1-top-bar".to_owned())
            .h(px(TOP_BAR_HEIGHT_PX))
            .w_full()
            .flex_shrink_0()
            .px(px(12.0))
            .bg(theme.surface_chrome)
            .border_b_1()
            .border_color(theme.border_strong)
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        StudioButton::new(
                            "transport-play-btn",
                            if transport.is_playing { "Stop" } else { "Play" },
                        )
                        .variant(StudioButtonVariant::Play)
                        .active(transport.is_playing)
                        .debug_selector("transport-play-toggle")
                        .on_click(cx.listener(|ws, _: &ClickEvent, _, cx| {
                            ws.toggle_play_command(cx);
                        })),
                    )
                    .child(
                        StudioButton::new("transport-rewind-btn", "|<")
                            .size(StudioButtonSize::Compact)
                            .variant(StudioButtonVariant::Ghost)
                            .on_click(cx.listener(|ws, _: &ClickEvent, _, cx| {
                                ws.dispatch_project_command(
                                    ProjectCommand::Seek(SamplePos::ZERO),
                                    cx,
                                );
                            })),
                    )
                    .child(
                        StudioButton::new("transport-loop-btn", loop_label)
                            .size(StudioButtonSize::Compact)
                            .active(loop_active)
                            .on_click(cx.listener(move |ws, _: &ClickEvent, _, cx| {
                                if let Some(mut lr) = ws.snapshot.transport.loop_range {
                                    lr.enabled = !lr.enabled;
                                    ws.dispatch_project_command(
                                        ProjectCommand::SetLoopRange(Some(lr)),
                                        cx,
                                    );
                                }
                            })),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .px(px(8.0))
                            .py(px(3.0))
                            .rounded(px(4.0))
                            .bg(theme.surface_input)
                            .border_1()
                            .border_color(theme.border_subtle)
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .text_size(px(13.0))
                                    .text_color(theme.accent_primary)
                                    .child(SharedString::from(bbt_clock)),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(theme.text_muted)
                                    .child(SharedString::from(wall_clock)),
                            ),
                    )
                    .child(
                        div()
                            .px(px(8.0))
                            .py(px(3.0))
                            .rounded(px(4.0))
                            .bg(theme.surface_input)
                            .border_1()
                            .border_color(theme.border_subtle)
                            .text_size(px(12.0))
                            .text_color(theme.text_primary)
                            .child(SharedString::from(bpm_label)),
                    )
                    .child(
                        div()
                            .px(px(8.0))
                            .py(px(3.0))
                            .rounded(px(4.0))
                            .bg(theme.surface_input)
                            .border_1()
                            .border_color(theme.border_subtle)
                            .text_size(px(12.0))
                            .text_color(theme.text_primary)
                            .child(SharedString::from(ts_label)),
                    )
                    .child(
                        StudioButton::new("top-scale-lock-btn", key_label)
                            .size(StudioButtonSize::Compact)
                            .active(scale.scale_lock)
                            .on_click(cx.listener(move |ws, _: &ClickEvent, _, cx| {
                                let flipped =
                                    Scale::new(scale.root, scale.mode, !scale.scale_lock);
                                ws.dispatch_project_command(ProjectCommand::SetScale(flipped), cx);
                            })),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(theme.text_secondary)
                            .child(SharedString::from(format!(
                                "{} (r{})",
                                transport.title, self.snapshot.revision_id
                            ))),
                    )
                    .child(
                        StudioButton::new("top-undo-btn", "Undo")
                            .size(StudioButtonSize::Compact)
                            .disabled(!self.snapshot.can_undo)
                            .debug_selector("top-undo-btn")
                            .on_click(cx.listener(|ws, _: &ClickEvent, window, cx| {
                                ws.on_undo_action(&Undo, window, cx);
                            })),
                    )
                    .child(
                        StudioButton::new("top-redo-btn", "Redo")
                            .size(StudioButtonSize::Compact)
                            .disabled(!self.snapshot.can_redo)
                            .debug_selector("top-redo-btn")
                            .on_click(cx.listener(|ws, _: &ClickEvent, window, cx| {
                                ws.on_redo_action(&Redo, window, cx);
                            })),
                    )
                    .child(
                        StudioButton::new("top-ab-indicator", ab_label)
                            .size(StudioButtonSize::Compact)
                            .variant(StudioButtonVariant::PreviewB)
                            .active(
                                self.snapshot.has_pending_preview
                                    && self.snapshot.active_ab_slot == AbSlot::PreviewB,
                            )
                            .disabled(!self.snapshot.has_pending_preview)
                            .debug_selector("top-ab-indicator")
                            .on_click(cx.listener(|ws, _: &ClickEvent, _, cx| {
                                ws.dispatch_project_command(ProjectCommand::ToggleAbSlot, cx);
                            })),
                    )
                    .child(
                        div()
                            .text_size(px(10.0))
                            .text_color(theme.text_muted)
                            .child(SharedString::from(format!("{cpu_pct:.1}% RT"))),
                    )
                    .child(
                        StudioButton::new("top-drawer-toggle", "Inspector")
                            .size(StudioButtonSize::Compact)
                            .variant(StudioButtonVariant::Ghost)
                            .active(self.layout.bottom_drawer_open)
                            .on_click(cx.listener(|ws, _: &ClickEvent, _, cx| {
                                ws.layout.bottom_drawer_open = !ws.layout.bottom_drawer_open;
                                cx.notify();
                            })),
                    )
                    .child(
                        StudioButton::new("top-crew-toggle", "Crew")
                            .size(StudioButtonSize::Compact)
                            .variant(StudioButtonVariant::Ghost)
                            .active(self.layout.crew_dock_open)
                            .on_click(cx.listener(|ws, _: &ClickEvent, window, cx| {
                                ws.on_toggle_crew_dock_action(&ToggleCrewDock, window, cx);
                            })),
                    ),
            )
            .into_any_element()
    }

    #[allow(clippy::too_many_lines)]
    fn render_zone2_timeline(
        &self,
        theme: &StudioTheme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let total_bars = compute_timeline_bar_span(&self.snapshot);
        let px_per_bar = self.layout.pixels_per_bar;
        let ticks_per_bar = self
            .snapshot
            .transport
            .time_signature
            .ticks_per_bar(self.snapshot.transport.ppq);

        let section_blocks: Vec<_> = if self.snapshot.sections.is_empty() {
            vec![
                div()
                    .px(px(8.0))
                    .py(px(2.0))
                    .text_size(px(11.0))
                    .text_color(theme.text_muted)
                    .child(SharedString::from(format!(
                        "1..{total_bars} bars (No arrangement sections)"
                    )))
                    .into_any_element(),
            ]
        } else {
            self.snapshot
                .sections
                .iter()
                .map(|section| {
                    let accent =
                        parse_hex_color(&section.color).unwrap_or(theme.accent_primary);
                    let width_px = (section.length_bars as f32 * px_per_bar).max(56.0);
                    div()
                        .w(px(width_px))
                        .h(px(22.0))
                        .px(px(6.0))
                        .rounded(px(3.0))
                        .bg(theme.panel_secondary)
                        .border_1()
                        .border_color(accent)
                        .flex()
                        .items_center()
                        .justify_between()
                        .overflow_hidden()
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(theme.text_primary)
                                .child(SharedString::from(section.name.to_string())),
                        )
                        .child(
                            div()
                                .text_size(px(10.0))
                                .text_color(theme.text_secondary)
                                .child(SharedString::from(format!("{}b", section.length_bars))),
                        )
                        .into_any_element()
                })
                .collect()
        };

        let chord_pills: Vec<_> = if self.snapshot.chords.is_empty() {
            vec![
                div()
                    .px(px(8.0))
                    .text_size(px(11.0))
                    .text_color(theme.text_muted)
                    .child("No global chords")
                    .into_any_element(),
            ]
        } else {
            self.snapshot
                .chords
                .iter()
                .map(|chord| {
                    div()
                        .px(px(6.0))
                        .py(px(1.0))
                        .rounded(px(3.0))
                        .bg(theme.surface_elevated)
                        .border_1()
                        .border_color(theme.border_subtle)
                        .text_size(px(11.0))
                        .text_color(theme.accent_loop)
                        .child(SharedString::from(chord.to_wire_string()))
                        .into_any_element()
                })
                .collect()
        };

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
                .map(|(idx, track)| self.render_track_row(idx, track, ticks_per_bar, theme, cx))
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
            // Song-Block Section Ruler
            .child(
                div()
                    .id("timeline-section-ruler")
                    .debug_selector(|| "timeline-section-ruler".to_owned())
                    .h(px(28.0))
                    .w_full()
                    .flex_shrink_0()
                    .bg(theme.panel_primary)
                    .border_b_1()
                    .border_color(theme.border_subtle)
                    .flex()
                    .flex_row()
                    .items_center()
                    .child(
                        div()
                            .w(px(TRACK_HEADER_WIDTH_PX))
                            .h_full()
                            .px(px(10.0))
                            .border_r_1()
                            .border_color(theme.border_strong)
                            .flex()
                            .items_center()
                            .text_size(px(10.0))
                            .text_color(theme.text_secondary)
                            .child("SECTIONS"),
                    )
                    .child(
                        div()
                            .flex_1()
                            .px(px(6.0))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(4.0))
                            .overflow_hidden()
                            .children(section_blocks),
                    ),
            )
            // Global Chord Strip
            .child(
                div()
                    .id("timeline-chord-strip")
                    .debug_selector(|| "timeline-chord-strip".to_owned())
                    .h(px(24.0))
                    .w_full()
                    .flex_shrink_0()
                    .bg(theme.panel_primary)
                    .border_b_1()
                    .border_color(theme.border_strong)
                    .flex()
                    .flex_row()
                    .items_center()
                    .child(
                        div()
                            .w(px(TRACK_HEADER_WIDTH_PX))
                            .h_full()
                            .px(px(10.0))
                            .border_r_1()
                            .border_color(theme.border_strong)
                            .flex()
                            .items_center()
                            .text_size(px(10.0))
                            .text_color(theme.text_secondary)
                            .child("CHORDS"),
                    )
                    .child(
                        div()
                            .flex_1()
                            .px(px(6.0))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .overflow_hidden()
                            .children(chord_pills),
                    ),
            )
            // Track Headers & Arrangement Lanes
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
        ticks_per_bar: u64,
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
        let clip_summary = match (&track.score_file, &track.rack_file) {
            (Some(score), Some(rack)) => format!("{score} · {rack}"),
            (Some(score), None) => score.to_string(),
            (None, Some(rack)) => rack.to_string(),
            (None, None) => "Empty lane".to_owned(),
        };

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
                    .on_click(cx.listener(move |ws, _: &ClickEvent, _, cx| {
                        ws.select_track(Some(track_id_select.clone()), cx);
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
                                .on_click(cx.listener(move |ws, _: &ClickEvent, _, cx| {
                                    ws.dispatch_project_command(
                                        ProjectCommand::SetTrackMute {
                                            track_id: track_id_mute.clone(),
                                            mute: !current_mute,
                                        },
                                        cx,
                                    );
                                })),
                            )
                            .child(
                                StudioButton::new(
                                    SharedString::from(format!("trk-solo-{}", track.id)),
                                    "S",
                                )
                                .size(StudioButtonSize::Compact)
                                .active(current_solo)
                                .on_click(cx.listener(move |ws, _: &ClickEvent, _, cx| {
                                    ws.dispatch_project_command(
                                        ProjectCommand::SetTrackSolo {
                                            track_id: track_id_solo.clone(),
                                            solo: !current_solo,
                                        },
                                        cx,
                                    );
                                })),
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
            .child(
                div()
                    .flex_1()
                    .h_full()
                    .relative()
                    .px(px(8.0))
                    .bg(theme.surface_canvas)
                    .flex()
                    .items_center()
                    .overflow_hidden()
                    .child(
                        div()
                            .px(px(8.0))
                            .py(px(4.0))
                            .rounded(px(4.0))
                            .bg(theme.panel_primary)
                            .border_1()
                            .border_color(theme.border_subtle)
                            .text_size(px(11.0))
                            .text_color(theme.text_secondary)
                            .child(SharedString::from(clip_summary)),
                    )
                    .child(TimelinePlayheadOverlay::new(
                        Arc::clone(&self.telemetry),
                        self.snapshot.transport.bpm,
                        ticks_per_bar,
                        self.snapshot.transport.ppq,
                        self.layout.pixels_per_bar,
                    )),
            )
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
            InspectorTab::PianoRoll => self.render_piano_roll_tab(selected_track, theme),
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
        theme: &StudioTheme,
    ) -> gpui::AnyElement {
        let scale = self.snapshot.transport.scale;
        let pitch_badges = PitchClass::ALL.into_iter().rev().map(|pc| {
            let in_scale = scale.contains_class(pc);
            div()
                .px(px(6.0))
                .py(px(2.0))
                .rounded(px(3.0))
                .bg(if in_scale {
                    theme.panel_active
                } else {
                    theme.surface_input
                })
                .border_1()
                .border_color(if in_scale {
                    theme.accent_primary
                } else {
                    theme.border_subtle
                })
                .text_size(px(10.0))
                .text_color(if in_scale {
                    theme.text_primary
                } else {
                    theme.text_muted
                })
                .child(SharedString::from(pc.to_string()))
        });

        let score_info = match selected_track.and_then(|t| t.score_file.as_ref()) {
            Some(score) => format!("Scale-Locked Piano Roll — {score}"),
            None => "Scale-Locked Piano Roll — Select a MIDI track to edit notes".to_owned(),
        };

        div()
            .size_full()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(theme.text_primary)
                    .child(SharedString::from(score_info)),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.0))
                    .children(pitch_badges),
            )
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
                .on_change(cx.listener(move |ws, next_val: &NormalizedValue, _, cx| {
                    ws.macro_values[slot_idx] = *next_val;
                    cx.notify();
                }))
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
                        .on_change(cx.listener(move |ws, norm_val: &NormalizedValue, _, cx| {
                            let pan = RotaryKnob::normalized_to_pan(*norm_val);
                            ws.dispatch_project_command(
                                ProjectCommand::SetTrackPan {
                                    track_id: track_id_pan.clone(),
                                    pan,
                                },
                                cx,
                            );
                        })),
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
                            if *completed { "Completed" } else { "Working..." }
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

    fn render_sticky_ab_bar(
        &self,
        theme: &StudioTheme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let active_slot = self.snapshot.active_ab_slot;
        let diff_summary = self
            .snapshot
            .pending_diff
            .as_ref()
            .map_or_else(|| "Pending Studio Crew Preview".to_owned(), |d| d.summary.to_string());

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
            .on_action(cx.listener(Self::on_undo_action))
            .on_action(cx.listener(Self::on_redo_action))
            .on_action(cx.listener(Self::on_toggle_bottom_drawer_action))
            .on_action(cx.listener(Self::on_toggle_crew_dock_action))
            .on_action(cx.listener(Self::on_focus_chat_action))
            .on_action(cx.listener(Self::on_blur_chat_action))
            .on_action(cx.listener(Self::on_toggle_ab_action))
            .on_action(cx.listener(Self::on_accept_preview_action))
            .on_action(cx.listener(Self::on_revert_preview_action))
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(top_bar)
            .child(body_row)
    }
}
