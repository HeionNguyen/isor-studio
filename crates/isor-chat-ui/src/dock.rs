use std::sync::Arc;

use gpui::prelude::*;
use gpui::{
    AnyElement, App, ClickEvent, Context, CursorStyle, FocusHandle, Focusable, KeyDownEvent,
    MouseButton, MouseDownEvent, Render, SharedString, Subscription, Task, Window, div, px,
};
use isor_core::{BarBeat, ClipId, DEFAULT_SAMPLE_RATE, SamplePos, TempoMap, TrackId};
use isor_protocol::{
    AbSlot, ActionPill, BackendEvent, CrewChatRequest, CrewRole, DEFAULT_EVENT_CHANNEL_CAPACITY,
    LoopRange, MusicalDiffBarState, ProjectCommand, SessionViewSnapshot, StudioBackendHandle,
};
use isor_ui_kit::{StudioButton, StudioButtonSize, StudioButtonVariant, StudioTheme};
use serde::{Deserialize, Serialize};

use crate::action_pill::ActionPillCard;
use crate::diff_bar::MusicalDiffBar;
use crate::quick_choice::QuickChoiceCard;
use crate::selectors::{
    CREW_CHAT_INPUT_SELECTOR, CREW_CHAT_SEND_SELECTOR, CREW_MENTION_AUTOCOMPLETE_SELECTOR,
    KEY_CONTEXT_CHAT_INPUT, ZONE_4_CREW_DOCK_SELECTOR, crew_role_chip_selector,
    mention_autocomplete_item_selector,
};
use crate::state::{
    ChatEntry, ChatFeedState, ChatInputKeyOutcome, ChatUiError, QuickChoiceSelection,
    crew_role_accent_color, crew_role_domain_hint, crew_role_tag, crew_role_title,
};

/// Default logical width of Zone 4 Right Studio Crew Dock (`360px`).
pub const DEFAULT_CREW_DOCK_WIDTH_PX: f32 = 360.0;
/// Minimum allowed logical width of Zone 4 Right Studio Crew Dock (`260px`).
pub const MIN_CREW_DOCK_WIDTH_PX: f32 = 260.0;
/// Maximum allowed logical width of Zone 4 Right Studio Crew Dock (`560px`).
pub const MAX_CREW_DOCK_WIDTH_PX: f32 = 560.0;

#[derive(Copy, Clone, Debug, Deserialize)]
struct RawCrewChatDockConfig {
    width_px: f32,
}

/// Validated width configuration for Zone 4 [`CrewChatDock`].
#[derive(Copy, Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawCrewChatDockConfig")]
pub struct CrewChatDockConfig {
    pub width_px: f32,
}

impl CrewChatDockConfig {
    pub fn new(width_px: f32) -> Result<Self, ChatUiError> {
        if !width_px.is_finite() {
            return Err(ChatUiError::NonFinite {
                field: "crew_dock.width_px",
                value: f64::from(width_px),
            });
        }
        if !(MIN_CREW_DOCK_WIDTH_PX..=MAX_CREW_DOCK_WIDTH_PX).contains(&width_px) {
            return Err(ChatUiError::OutOfRange {
                field: "crew_dock.width_px",
                value: f64::from(width_px),
                min: f64::from(MIN_CREW_DOCK_WIDTH_PX),
                max: f64::from(MAX_CREW_DOCK_WIDTH_PX),
            });
        }
        Ok(Self { width_px })
    }
}

impl Default for CrewChatDockConfig {
    fn default() -> Self {
        Self {
            width_px: DEFAULT_CREW_DOCK_WIDTH_PX,
        }
    }
}

impl TryFrom<RawCrewChatDockConfig> for CrewChatDockConfig {
    type Error = ChatUiError;

    fn try_from(raw: RawCrewChatDockConfig) -> Result<Self, Self::Error> {
        Self::new(raw.width_px)
    }
}

type RoleTargetCallback = Box<dyn Fn(&Option<CrewRole>, &mut Window, &mut App) + 'static>;
type AuditionCallback = Box<dyn Fn(&ActionPill, &mut Window, &mut App) + 'static>;
type QuickChoiceCallback = Box<dyn Fn(&QuickChoiceSelection, &mut Window, &mut App) + 'static>;
type SlotSelectCallback = Box<dyn Fn(&AbSlot, &mut Window, &mut App) + 'static>;
type ClickCallback = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;
type AutocompleteSelectCallback = Box<dyn Fn(&CrewRole, &mut Window, &mut App) + 'static>;
type InputMouseDownCallback = Box<dyn Fn(&MouseDownEvent, &mut Window, &mut App) + 'static>;
type InputKeyDownCallback = Box<dyn Fn(&KeyDownEvent, &mut Window, &mut App) + 'static>;

/// Stateless, reusable Zone 4 Right Studio Crew & Musical Diff Dock (`RenderOnce`).
///
/// Used both by [`CrewChatDockView`] in `isor-chat-ui` and directly inside `IsorWorkspace` in
/// `isor-workspace`, preserving all Zone 4 debug selectors and focus handles.
#[derive(IntoElement)]
pub struct CrewChatDock {
    width_px: f32,
    feed: ChatFeedState,
    diff_state: MusicalDiffBarState,
    input_focus: FocusHandle,
    chat_focused: bool,
    on_select_role_target: Option<RoleTargetCallback>,
    on_audition_pill: Option<AuditionCallback>,
    on_select_quick_choice: Option<QuickChoiceCallback>,
    on_select_ab_slot: Option<SlotSelectCallback>,
    on_accept_preview: Option<ClickCallback>,
    on_revert_preview: Option<ClickCallback>,
    on_select_autocomplete: Option<AutocompleteSelectCallback>,
    on_input_mouse_down: Option<InputMouseDownCallback>,
    on_input_key_down: Option<InputKeyDownCallback>,
    on_send_click: Option<ClickCallback>,
}

impl CrewChatDock {
    #[must_use]
    pub fn new(
        width_px: f32,
        feed: ChatFeedState,
        diff_state: MusicalDiffBarState,
        input_focus: FocusHandle,
        chat_focused: bool,
    ) -> Self {
        let clamped_width = if width_px.is_finite() {
            width_px.clamp(MIN_CREW_DOCK_WIDTH_PX, MAX_CREW_DOCK_WIDTH_PX)
        } else {
            DEFAULT_CREW_DOCK_WIDTH_PX
        };
        Self {
            width_px: clamped_width,
            feed,
            diff_state,
            input_focus,
            chat_focused,
            on_select_role_target: None,
            on_audition_pill: None,
            on_select_quick_choice: None,
            on_select_ab_slot: None,
            on_accept_preview: None,
            on_revert_preview: None,
            on_select_autocomplete: None,
            on_input_mouse_down: None,
            on_input_key_down: None,
            on_send_click: None,
        }
    }

    #[must_use]
    pub fn on_select_role_target(
        mut self,
        handler: impl Fn(&Option<CrewRole>, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_select_role_target = Some(Box::new(handler));
        self
    }

    #[must_use]
    pub fn on_audition_pill(
        mut self,
        handler: impl Fn(&ActionPill, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_audition_pill = Some(Box::new(handler));
        self
    }

    #[must_use]
    pub fn on_select_quick_choice(
        mut self,
        handler: impl Fn(&QuickChoiceSelection, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_select_quick_choice = Some(Box::new(handler));
        self
    }

    #[must_use]
    pub fn on_select_ab_slot(
        mut self,
        handler: impl Fn(&AbSlot, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_select_ab_slot = Some(Box::new(handler));
        self
    }

    #[must_use]
    pub fn on_accept_preview(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_accept_preview = Some(Box::new(handler));
        self
    }

    #[must_use]
    pub fn on_revert_preview(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_revert_preview = Some(Box::new(handler));
        self
    }

    #[must_use]
    pub fn on_select_autocomplete(
        mut self,
        handler: impl Fn(&CrewRole, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_select_autocomplete = Some(Box::new(handler));
        self
    }

    #[must_use]
    pub fn on_input_mouse_down(
        mut self,
        handler: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_input_mouse_down = Some(Box::new(handler));
        self
    }

    #[must_use]
    pub fn on_input_key_down(
        mut self,
        handler: impl Fn(&KeyDownEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_input_key_down = Some(Box::new(handler));
        self
    }

    #[must_use]
    pub fn on_send_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_send_click = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for CrewChatDock {
    #[allow(clippy::too_many_lines)]
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = StudioTheme::global_or_default(cx);

        let role_options: [(Option<CrewRole>, &str); 5] = [
            (None, "Auto"),
            (Some(CrewRole::Producer), "@producer"),
            (Some(CrewRole::Composer), "@composer"),
            (Some(CrewRole::Sound), "@sound"),
            (Some(CrewRole::Mixer), "@mixer"),
        ];

        let shared_role_cb = self.on_select_role_target.map(Arc::new);
        let explicit_target = self.feed.explicit_target();
        let role_buttons: Vec<_> = role_options
            .into_iter()
            .map(|(target, label)| {
                let selector = crew_role_chip_selector(target);
                let mut btn = StudioButton::new(SharedString::from(selector), label)
                    .size(StudioButtonSize::Compact)
                    .active(explicit_target == target)
                    .debug_selector(selector);
                if let Some(ref cb) = shared_role_cb {
                    let cb = Arc::clone(cb);
                    btn = btn.on_click(move |_, window, cx| {
                        cb(&target, window, cx);
                    });
                }
                btn
            })
            .collect();

        let shared_audition_cb = self.on_audition_pill.map(Arc::new);
        let shared_qc_cb = self.on_select_quick_choice.map(Arc::new);
        let active_audition_id = self.feed.active_audition_pill_id();

        let feed_items: Vec<AnyElement> = if self.feed.is_empty() {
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
            self.feed
                .entries()
                .iter()
                .enumerate()
                .map(|(idx, entry)| match entry {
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
                            turn_id.as_u64(),
                            if *completed {
                                "Completed"
                            } else {
                                "Working..."
                            }
                        )))
                        .into_any_element(),
                    ChatEntry::ActionPill(pill) => {
                        let mut card = ActionPillCard::new(pill.clone())
                            .active_audition(active_audition_id == Some(pill.id));
                        if let Some(ref cb) = shared_audition_cb {
                            let cb = Arc::clone(cb);
                            card = card.on_audition(move |clicked_pill, window, cx| {
                                cb(clicked_pill, window, cx);
                            });
                        }
                        card.into_any_element()
                    }
                    ChatEntry::QuickChoice {
                        prompt,
                        selected_option_id,
                    } => {
                        let mut card = QuickChoiceCard::new(idx, prompt.clone())
                            .selected_option_id(selected_option_id.clone());
                        if let Some(ref cb) = shared_qc_cb {
                            let cb = Arc::clone(cb);
                            card = card.on_select(move |selection, window, cx| {
                                cb(selection, window, cx);
                            });
                        }
                        card.into_any_element()
                    }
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
            .id(ZONE_4_CREW_DOCK_SELECTOR)
            .debug_selector(|| ZONE_4_CREW_DOCK_SELECTOR.to_owned())
            .w(px(self.width_px))
            .h_full()
            .flex_shrink_0()
            .bg(theme.panel_primary)
            .border_l_1()
            .border_color(theme.border_strong)
            .flex()
            .flex_col()
            .overflow_hidden()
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

        if self.diff_state.visible {
            let mut diff_bar = MusicalDiffBar::new(self.diff_state);
            if let Some(cb) = self.on_select_ab_slot {
                diff_bar = diff_bar.on_select_slot(move |slot, window, cx| {
                    cb(slot, window, cx);
                });
            }
            if let Some(cb) = self.on_accept_preview {
                diff_bar = diff_bar.on_accept(move |evt, window, cx| {
                    cb(evt, window, cx);
                });
            }
            if let Some(cb) = self.on_revert_preview {
                diff_bar = diff_bar.on_revert(move |evt, window, cx| {
                    cb(evt, window, cx);
                });
            }
            dock = dock.child(diff_bar);
        }

        let candidates = self.feed.mention_candidates();
        if !candidates.is_empty() {
            let highlighted_role = self.feed.selected_autocomplete_role();
            let shared_auto_cb = self.on_select_autocomplete.map(Arc::new);
            let rows: Vec<_> = candidates
                .into_iter()
                .map(|role| {
                    let is_highlighted = highlighted_role == Some(role);
                    let item_sel = mention_autocomplete_item_selector(role);
                    let role_color = crew_role_accent_color(role, &theme);
                    let row_bg = if is_highlighted {
                        theme.panel_active
                    } else {
                        theme.surface_elevated
                    };
                    let row_border = if is_highlighted {
                        role_color
                    } else {
                        theme.border_subtle
                    };
                    let hover_bg = theme.panel_hover;

                    let mut row = div()
                        .id(item_sel)
                        .debug_selector(move || item_sel.to_owned())
                        .px(px(8.0))
                        .py(px(5.0))
                        .rounded(px(4.0))
                        .bg(row_bg)
                        .border_1()
                        .border_color(row_border)
                        .cursor(CursorStyle::PointingHand)
                        .hover(move |style| style.bg(hover_bg))
                        .flex()
                        .flex_col()
                        .gap(px(1.0))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(6.0))
                                .child(
                                    div()
                                        .text_size(px(11.0))
                                        .text_color(role_color)
                                        .child(crew_role_tag(role)),
                                )
                                .child(
                                    div()
                                        .text_size(px(10.0))
                                        .text_color(theme.text_secondary)
                                        .child(crew_role_title(role)),
                                ),
                        )
                        .child(
                            div()
                                .text_size(px(9.5))
                                .text_color(theme.text_muted)
                                .child(crew_role_domain_hint(role)),
                        );

                    if let Some(ref cb) = shared_auto_cb {
                        let cb = Arc::clone(cb);
                        row = row.on_click(move |_, window, cx| {
                            cb(&role, window, cx);
                        });
                    }

                    row.into_any_element()
                })
                .collect();

            dock = dock.child(
                div()
                    .id(CREW_MENTION_AUTOCOMPLETE_SELECTOR)
                    .debug_selector(|| CREW_MENTION_AUTOCOMPLETE_SELECTOR.to_owned())
                    .mx(px(10.0))
                    .mb(px(6.0))
                    .p(px(6.0))
                    .rounded(px(5.0))
                    .bg(theme.surface_chrome)
                    .border_1()
                    .border_color(theme.border_focus)
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .children(rows),
            );
        }

        let input_border = if self.chat_focused {
            theme.border_focus
        } else {
            theme.border_strong
        };
        let input_display = if self.feed.draft().is_empty() {
            (
                SharedString::from("Describe idea or @bot..."),
                theme.text_muted,
            )
        } else {
            (
                SharedString::from(self.feed.draft().to_owned()),
                theme.text_primary,
            )
        };

        let mut input_box = div()
            .id(CREW_CHAT_INPUT_SELECTOR)
            .debug_selector(|| CREW_CHAT_INPUT_SELECTOR.to_owned())
            .key_context(KEY_CONTEXT_CHAT_INPUT)
            .track_focus(&self.input_focus)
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
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(input_display.1)
                    .child(input_display.0),
            );

        if let Some(cb) = self.on_input_mouse_down {
            input_box = input_box.on_mouse_down(MouseButton::Left, move |evt, window, cx| {
                cb(evt, window, cx);
            });
        }
        if let Some(cb) = self.on_input_key_down {
            input_box = input_box.on_key_down(move |evt, window, cx| {
                cb(evt, window, cx);
            });
        }

        let mut send_btn = StudioButton::new(CREW_CHAT_SEND_SELECTOR, "Send")
            .variant(StudioButtonVariant::Primary)
            .disabled(self.feed.draft().trim().is_empty())
            .debug_selector(CREW_CHAT_SEND_SELECTOR);
        if let Some(cb) = self.on_send_click {
            send_btn = send_btn.on_click(move |evt, window, cx| {
                cb(evt, window, cx);
            });
        }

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
                .child(input_box)
                .child(send_btn),
        )
    }
}

enum DockDispatchJob {
    Command(ProjectCommand),
    ChatTurn(CrewChatRequest),
}

/// Audition jump observation recorded when an [`ActionPillCard`] is clicked inside [`CrewChatDockView`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuditionSelection {
    pub pill: ActionPill,
    pub selected_track_id: Option<TrackId>,
    pub selected_clip_id: Option<ClipId>,
    pub loop_range: Option<LoopRange>,
    pub seek_sample: Option<SamplePos>,
}

/// Self-contained stateful GPUI `Entity` view wrapping [`CrewChatDock`] and a [`StudioBackendHandle`]
/// over non-blocking `cx.background_executor()` channels.
pub struct CrewChatDockView {
    dispatch_tx: async_channel::Sender<DockDispatchJob>,
    sample_rate: u32,
    snapshot: SessionViewSnapshot,
    config: CrewChatDockConfig,
    feed: ChatFeedState,
    selected_track_id: Option<TrackId>,
    selected_clip_id: Option<ClipId>,
    last_audition: Option<AuditionSelection>,
    last_error: Option<String>,
    input_focus: FocusHandle,
    _focus_subscriptions: [Subscription; 2],
    _dispatch_task: Task<()>,
    _event_task: Task<()>,
}

impl CrewChatDockView {
    pub fn new<B: StudioBackendHandle>(
        backend: B,
        initial_snapshot: SessionViewSnapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::from_arc(Arc::new(backend), initial_snapshot, window, cx)
    }

    pub fn from_arc<B: StudioBackendHandle>(
        backend: Arc<B>,
        initial_snapshot: SessionViewSnapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let sample_rate = backend.telemetry().sample_rate().max(1);
        let event_rx = backend.subscribe_events();
        let (dispatch_tx, dispatch_rx) =
            async_channel::bounded::<DockDispatchJob>(DEFAULT_EVENT_CHANNEL_CAPACITY);
        let (error_tx, error_rx) = async_channel::bounded::<String>(DEFAULT_EVENT_CHANNEL_CAPACITY);

        let bg_backend = Arc::clone(&backend);
        let bg_worker = cx.background_executor().spawn(async move {
            while let Ok(job) = dispatch_rx.recv().await {
                let res = match job {
                    DockDispatchJob::Command(cmd) => bg_backend.send_command(cmd),
                    DockDispatchJob::ChatTurn(req) => bg_backend.submit_chat_turn(req).map(|_| ()),
                };
                if let Err(err) = res {
                    let _ = error_tx.force_send(err.to_string());
                }
            }
        });

        let dispatch_task = cx.spawn(async move |weak_this, cx| {
            let _worker = bg_worker;
            while let Ok(msg) = error_rx.recv().await {
                if weak_this
                    .update(cx, |this, cx| {
                        this.last_error = Some(msg);
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        });

        let event_task = cx.spawn(async move |weak_this, cx| {
            while let Ok(evt) = event_rx.recv().await {
                if weak_this
                    .update(cx, |this, cx| {
                        this.apply_backend_event(evt);
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        });

        let input_focus = cx.focus_handle();
        let on_focus = cx.on_focus(&input_focus, window, |_, _, cx| cx.notify());
        let on_blur = cx.on_blur(&input_focus, window, |_, _, cx| cx.notify());
        let selected_track_id = initial_snapshot.tracks.first().map(|t| t.id.clone());

        Self {
            dispatch_tx,
            sample_rate,
            snapshot: initial_snapshot,
            config: CrewChatDockConfig::default(),
            feed: ChatFeedState::new(),
            selected_track_id,
            selected_clip_id: None,
            last_audition: None,
            last_error: None,
            input_focus,
            _focus_subscriptions: [on_focus, on_blur],
            _dispatch_task: dispatch_task,
            _event_task: event_task,
        }
    }

    #[must_use]
    pub fn snapshot(&self) -> &SessionViewSnapshot {
        &self.snapshot
    }

    #[must_use]
    pub fn feed(&self) -> &ChatFeedState {
        &self.feed
    }

    #[must_use]
    pub fn diff_bar_state(&self) -> MusicalDiffBarState {
        MusicalDiffBarState::from_snapshot(&self.snapshot)
    }

    #[must_use]
    pub fn selected_track_id(&self) -> Option<&TrackId> {
        self.selected_track_id.as_ref()
    }

    #[must_use]
    pub fn selected_clip_id(&self) -> Option<&ClipId> {
        self.selected_clip_id.as_ref()
    }

    #[must_use]
    pub fn last_audition(&self) -> Option<&AuditionSelection> {
        self.last_audition.as_ref()
    }

    #[must_use]
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    #[must_use]
    pub fn input_focus_handle(&self) -> &FocusHandle {
        &self.input_focus
    }

    pub fn focus_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.input_focus.focus(window);
        cx.notify();
    }

    pub fn dispatch_command(&mut self, cmd: ProjectCommand, cx: &mut Context<Self>) {
        if let Err(err) = self.dispatch_tx.try_send(DockDispatchJob::Command(cmd)) {
            self.last_error = Some(format!("command queue unavailable: {err}"));
            cx.notify();
        }
    }

    pub fn submit_chat_request(&mut self, req: CrewChatRequest, cx: &mut Context<Self>) {
        self.feed.record_user_prompt(&req);
        if let Err(err) = self.dispatch_tx.try_send(DockDispatchJob::ChatTurn(req)) {
            self.last_error = Some(format!("chat queue unavailable: {err}"));
        }
        cx.notify();
    }

    pub fn audition_action_pill(&mut self, pill: &ActionPill, cx: &mut Context<Self>) {
        self.feed.set_active_audition_pill_id(Some(pill.id));

        if self.snapshot.has_pending_preview && self.snapshot.active_ab_slot != AbSlot::PreviewB {
            self.dispatch_command(ProjectCommand::SetAbSlot(AbSlot::PreviewB), cx);
        }

        if let Some(ref track_id) = pill.target.track_id {
            self.selected_track_id = Some(track_id.clone());
            self.selected_clip_id = pill.target.clip_id.clone();
        }

        let mut resolved_loop = None;
        let mut resolved_seek = None;
        if let Some(range) = pill.target.bar_range {
            let enabled_range =
                LoopRange::new(range.start_bar, range.end_bar, true).unwrap_or(range);
            resolved_loop = Some(enabled_range);
            self.dispatch_command(ProjectCommand::SetLoopRange(Some(enabled_range)), cx);

            let map = TempoMap::new(
                self.snapshot.transport.bpm,
                self.snapshot.transport.time_signature,
                self.snapshot.transport.ppq,
                self.sample_rate
                    .max(DEFAULT_SAMPLE_RATE.min(self.sample_rate)),
            )
            .unwrap_or_default();
            if let Ok(sample_pos) = map.bar_beat_to_sample(BarBeat::new(range.start_bar, 1, 0)) {
                resolved_seek = Some(sample_pos);
                self.dispatch_command(ProjectCommand::Seek(sample_pos), cx);
            }
        }

        self.last_audition = Some(AuditionSelection {
            pill: pill.clone(),
            selected_track_id: self.selected_track_id.clone(),
            selected_clip_id: self.selected_clip_id.clone(),
            loop_range: resolved_loop,
            seek_sample: resolved_seek,
        });
        cx.notify();
    }

    fn apply_backend_event(&mut self, event: BackendEvent) {
        match event {
            BackendEvent::SnapshotUpdated(next) => {
                if next.revision_id >= self.snapshot.revision_id {
                    self.snapshot = next;
                }
            }
            BackendEvent::JobProgressUpdated(_) => {}
            BackendEvent::TurnStarted { turn_id, role } => {
                self.feed.record_turn_started(turn_id, role);
            }
            BackendEvent::TurnCompleted { turn_id } => {
                self.feed.record_turn_completed(turn_id);
            }
            BackendEvent::Diagnostic { message } => {
                self.feed.record_diagnostic(message);
            }
            BackendEvent::ActionPillAdded(pill) => {
                self.feed.record_action_pill(pill);
            }
            BackendEvent::QuickChoicesReported(prompt) => {
                self.feed.record_quick_choices(prompt);
            }
        }
    }

    fn on_select_role_target(
        &mut self,
        target: &Option<CrewRole>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.feed.set_explicit_target(*target);
        cx.notify();
    }

    fn on_audition_pill_click(
        &mut self,
        pill: &ActionPill,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.audition_action_pill(pill, cx);
    }

    fn on_select_quick_choice(
        &mut self,
        selection: &QuickChoiceSelection,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let _ = self
            .feed
            .mark_quick_choice_selected(selection.card_index, selection.option.id.as_ref());
        self.submit_chat_request(selection.to_chat_request(), cx);
    }

    fn on_select_ab_slot(&mut self, slot: &AbSlot, _window: &mut Window, cx: &mut Context<Self>) {
        self.dispatch_command(ProjectCommand::SetAbSlot(*slot), cx);
    }

    fn on_accept_preview(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        self.dispatch_command(ProjectCommand::AcceptPreview, cx);
    }

    fn on_revert_preview(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        self.dispatch_command(ProjectCommand::RevertPreview, cx);
    }

    fn on_select_autocomplete(
        &mut self,
        role: &CrewRole,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.feed.apply_mention_role(*role);
        self.input_focus.focus(window);
        cx.notify();
    }

    fn on_input_mouse_down(
        &mut self,
        _: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.input_focus.focus(window);
        cx.notify();
    }

    fn on_input_key_down(
        &mut self,
        event: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.feed.handle_key_down(event) {
            ChatInputKeyOutcome::Ignored => {}
            ChatInputKeyOutcome::DraftChanged
            | ChatInputKeyOutcome::AutocompleteMoved(_)
            | ChatInputKeyOutcome::AutocompleteAccepted(_) => {
                cx.notify();
            }
            ChatInputKeyOutcome::Submitted(req) => {
                self.submit_chat_request(req, cx);
            }
        }
    }

    fn on_send_click(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if let Some(req) = self.feed.take_draft_request() {
            self.submit_chat_request(req, cx);
        }
    }
}

impl Focusable for CrewChatDockView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.input_focus.clone()
    }
}

impl Render for CrewChatDockView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let chat_focused = self.input_focus.is_focused(window);
        let diff_state = MusicalDiffBarState::from_snapshot(&self.snapshot);

        CrewChatDock::new(
            self.config.width_px,
            self.feed.clone(),
            diff_state,
            self.input_focus.clone(),
            chat_focused,
        )
        .on_select_role_target(cx.listener(Self::on_select_role_target))
        .on_audition_pill(cx.listener(Self::on_audition_pill_click))
        .on_select_quick_choice(cx.listener(Self::on_select_quick_choice))
        .on_select_ab_slot(cx.listener(Self::on_select_ab_slot))
        .on_accept_preview(cx.listener(Self::on_accept_preview))
        .on_revert_preview(cx.listener(Self::on_revert_preview))
        .on_select_autocomplete(cx.listener(Self::on_select_autocomplete))
        .on_input_mouse_down(cx.listener(Self::on_input_mouse_down))
        .on_input_key_down(cx.listener(Self::on_input_key_down))
        .on_send_click(cx.listener(Self::on_send_click))
    }
}
