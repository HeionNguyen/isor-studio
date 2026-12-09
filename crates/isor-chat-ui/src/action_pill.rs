use gpui::prelude::*;
use gpui::{App, CursorStyle, SharedString, Window, div, px};
use isor_protocol::{ActionPill, ActionPillTarget, LoopRange};
use isor_ui_kit::StudioTheme;

use crate::selectors::action_pill_selector;
use crate::state::{crew_role_accent_color, crew_role_tag};

type AuditionCallback = Box<dyn Fn(&ActionPill, &mut Window, &mut App) + 'static>;

/// Formats an inclusive-start / exclusive-end [`LoopRange`] as human-readable 1-indexed bars
/// (e.g. `1..9` -> `"Bars 1-8"`, `5..6` -> `"Bar 5"`).
#[must_use]
pub fn format_action_pill_bar_range(range: LoopRange) -> String {
    let end_inclusive = range.end_bar.saturating_sub(1).max(range.start_bar);
    if end_inclusive == range.start_bar {
        format!("Bar {}", range.start_bar)
    } else {
        format!("Bars {}-{}", range.start_bar, end_inclusive)
    }
}

/// Formats the target metadata (`bar_range`, `track_id`, `clip_id`) of an [`ActionPillTarget`].
#[must_use]
pub fn format_action_pill_target(target: &ActionPillTarget) -> Option<String> {
    let mut parts: Vec<String> = Vec::with_capacity(3);
    if let Some(range) = target.bar_range {
        parts.push(format_action_pill_bar_range(range));
    }
    if let Some(ref track_id) = target.track_id {
        parts.push(format!("Track {}", track_id.as_str()));
    }
    if let Some(ref clip_id) = target.clip_id {
        parts.push(format!("Clip {}", clip_id.as_str()));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" · "))
    }
}

/// Interactive Studio Crew feed card for an [`ActionPill`].
///
/// Clicking the card triggers `on_audition(&pill, window, cx)` so the parent workspace selects
/// the target track/clip, moves the arrangement `LoopRange`, seeks the playhead, and activates
/// `AbSlot::PreviewB`.
#[derive(IntoElement)]
pub struct ActionPillCard {
    pill: ActionPill,
    active_audition: bool,
    on_audition: Option<AuditionCallback>,
}

impl ActionPillCard {
    #[must_use]
    pub fn new(pill: ActionPill) -> Self {
        Self {
            pill,
            active_audition: false,
            on_audition: None,
        }
    }

    #[must_use]
    pub fn active_audition(mut self, active: bool) -> Self {
        self.active_audition = active;
        self
    }

    #[must_use]
    pub fn on_audition(
        mut self,
        handler: impl Fn(&ActionPill, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_audition = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for ActionPillCard {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = StudioTheme::global_or_default(cx);
        let role_color = crew_role_accent_color(self.pill.role, &theme);
        let selector = action_pill_selector(self.pill.id);
        let elem_id = SharedString::from(selector.clone());

        let border_color = if self.active_audition {
            role_color
        } else {
            theme.border_strong
        };
        let bg_color = if self.active_audition {
            theme.panel_active
        } else {
            theme.surface_elevated
        };
        let hover_bg = theme.panel_hover;

        let target_meta = format_action_pill_target(&self.pill.target)
            .unwrap_or_else(|| "Session Preview".to_owned());
        let audition_cue = if self.active_audition {
            "Auditioning"
        } else {
            "Audition"
        };

        let header_row = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(6.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        div()
                            .px(px(5.0))
                            .py(px(1.0))
                            .rounded(px(3.0))
                            .bg(theme.surface_input)
                            .border_1()
                            .border_color(role_color)
                            .text_size(px(10.0))
                            .text_color(role_color)
                            .child(crew_role_tag(self.pill.role)),
                    )
                    .child(
                        div()
                            .text_size(px(10.0))
                            .text_color(theme.text_muted)
                            .child(self.pill.tool.as_str()),
                    ),
            )
            .child(
                div()
                    .text_size(px(10.0))
                    .text_color(role_color)
                    .child(audition_cue),
            );

        let summary_row = div()
            .text_size(px(11.0))
            .text_color(theme.text_primary)
            .child(SharedString::from(self.pill.summary.to_string()));

        let meta_row = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(6.0))
            .child(
                div()
                    .text_size(px(10.0))
                    .text_color(theme.text_secondary)
                    .child(SharedString::from(target_meta)),
            );

        let mut card = div()
            .id(elem_id)
            .debug_selector(move || selector.clone())
            .p(px(8.0))
            .rounded(px(5.0))
            .bg(bg_color)
            .border_1()
            .border_color(border_color)
            .cursor(CursorStyle::PointingHand)
            .hover(move |style| style.bg(hover_bg))
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(header_row)
            .child(summary_row)
            .child(meta_row);

        if let Some(callback) = self.on_audition {
            let pill_for_click = self.pill;
            card = card.on_click(move |_, window, cx| {
                callback(&pill_for_click, window, cx);
            });
        }

        card
    }
}
