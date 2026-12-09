use std::sync::Arc;

use gpui::prelude::*;
use gpui::{App, ClickEvent, Empty, SharedString, Window, div, px};
use isor_protocol::{AbSlot, MusicalDiffBarState};
use isor_ui_kit::{StudioButton, StudioButtonSize, StudioButtonVariant, StudioTheme};

use crate::selectors::{
    AB_ACCEPT_BTN_SELECTOR, AB_ACOUSTIC_METRICS_SELECTOR, AB_PEAK_WARNING_BADGE_SELECTOR,
    AB_REVERT_BTN_SELECTOR, AB_SLOT_A_BTN_SELECTOR, AB_SLOT_B_BTN_SELECTOR,
    AB_UNDO_LOCK_BADGE_SELECTOR, STICKY_AB_BAR_SELECTOR,
};

type SlotSelectCallback = Box<dyn Fn(&AbSlot, &mut Window, &mut App) + 'static>;
type DiffActionCallback = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

/// Formats the `LUFS / True-Peak dBTP / Clipped Samples` readout for [`MusicalDiffBar`].
#[must_use]
pub fn format_diff_acoustic_metrics(state: &MusicalDiffBarState) -> String {
    let lufs = state
        .integrated_lufs
        .map_or_else(|| "-- LUFS".to_owned(), |v| format!("{v:.1} LUFS"));
    let peak = state
        .true_peak_dbtp
        .map_or_else(|| "-- dBTP".to_owned(), |v| format!("{v:.1} dBTP"));
    format!("{lufs} · Peak {peak} · {} Clips", state.clipped_samples)
}

/// Returns a warning badge label when `state.has_peak_warning` is `true`
/// (`clipped_samples > 0` or `true_peak_dbtp > 0.0 dBTP`).
#[must_use]
pub fn format_peak_warning_badge(state: &MusicalDiffBarState) -> Option<String> {
    if !state.has_peak_warning {
        return None;
    }
    match (state.true_peak_dbtp, state.clipped_samples) {
        (Some(tp), clips) if clips > 0 => {
            Some(format!("CLIPPING WARN: {tp:+.1} dBTP · {clips} clipped"))
        }
        (Some(tp), _) => Some(format!("PEAK OVER 0 dBTP: {tp:+.1} dBTP")),
        (None, clips) => Some(format!("CLIPPING WARN: {clips} clipped samples")),
    }
}

/// Sticky Musical Diff A/B Comparison Bar rendered at the bottom of Zone 4 when a preview
/// branch is active (`snapshot.has_pending_preview == true`).
#[derive(IntoElement)]
pub struct MusicalDiffBar {
    state: MusicalDiffBarState,
    on_select_slot: Option<SlotSelectCallback>,
    on_accept: Option<DiffActionCallback>,
    on_revert: Option<DiffActionCallback>,
}

impl MusicalDiffBar {
    #[must_use]
    pub fn new(state: MusicalDiffBarState) -> Self {
        Self {
            state,
            on_select_slot: None,
            on_accept: None,
            on_revert: None,
        }
    }

    #[must_use]
    pub fn on_select_slot(
        mut self,
        handler: impl Fn(&AbSlot, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_select_slot = Some(Box::new(handler));
        self
    }

    #[must_use]
    pub fn on_accept(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_accept = Some(Box::new(handler));
        self
    }

    #[must_use]
    pub fn on_revert(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_revert = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for MusicalDiffBar {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        if !self.state.visible {
            return Empty.into_any_element();
        }

        let theme = StudioTheme::global_or_default(cx);
        let active_slot = self.state.active_ab_slot;
        let summary_text = if self.state.summary.trim().is_empty() {
            "Pending Studio Crew Preview".to_owned()
        } else {
            self.state.summary.to_string()
        };
        let border_color = if self.state.has_peak_warning {
            theme.accent_danger
        } else {
            theme.accent_preview_b
        };

        let mut header_row = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(6.0))
            .child(
                div()
                    .flex_1()
                    .text_size(px(11.0))
                    .text_color(theme.text_primary)
                    .child(SharedString::from(format!("Musical Diff: {summary_text}"))),
            );

        if self.state.undo_redo_locked {
            header_row = header_row.child(
                div()
                    .id(AB_UNDO_LOCK_BADGE_SELECTOR)
                    .debug_selector(|| AB_UNDO_LOCK_BADGE_SELECTOR.to_owned())
                    .px(px(5.0))
                    .py(px(1.0))
                    .rounded(px(3.0))
                    .bg(theme.surface_input)
                    .border_1()
                    .border_color(theme.border_strong)
                    .text_size(px(9.5))
                    .text_color(theme.text_muted)
                    .child("Undo Locked"),
            );
        }

        let metrics_line = format_diff_acoustic_metrics(&self.state);

        let mut card = div()
            .id(STICKY_AB_BAR_SELECTOR)
            .debug_selector(|| STICKY_AB_BAR_SELECTOR.to_owned())
            .mx(px(10.0))
            .mb(px(8.0))
            .p(px(10.0))
            .rounded(px(6.0))
            .bg(theme.surface_elevated)
            .border_1()
            .border_color(border_color)
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(header_row)
            .child(
                div()
                    .id(AB_ACOUSTIC_METRICS_SELECTOR)
                    .debug_selector(|| AB_ACOUSTIC_METRICS_SELECTOR.to_owned())
                    .text_size(px(10.0))
                    .text_color(theme.text_secondary)
                    .child(SharedString::from(metrics_line)),
            );

        if let Some(warning_label) = format_peak_warning_badge(&self.state) {
            card = card.child(
                div()
                    .id(AB_PEAK_WARNING_BADGE_SELECTOR)
                    .debug_selector(|| AB_PEAK_WARNING_BADGE_SELECTOR.to_owned())
                    .px(px(6.0))
                    .py(px(3.0))
                    .rounded(px(4.0))
                    .bg(theme.surface_input)
                    .border_1()
                    .border_color(theme.accent_danger)
                    .text_size(px(10.0))
                    .text_color(theme.accent_danger)
                    .child(SharedString::from(warning_label)),
            );
        }

        let shared_slot_cb = self.on_select_slot.map(Arc::new);
        let mut btn_a = StudioButton::new(AB_SLOT_A_BTN_SELECTOR, "A: Original")
            .size(StudioButtonSize::Compact)
            .active(active_slot == AbSlot::OriginalA)
            .debug_selector(AB_SLOT_A_BTN_SELECTOR);
        if let Some(ref cb) = shared_slot_cb {
            let cb = Arc::clone(cb);
            btn_a = btn_a.on_click(move |_, window, cx| {
                cb(&AbSlot::OriginalA, window, cx);
            });
        }

        let mut btn_b = StudioButton::new(AB_SLOT_B_BTN_SELECTOR, "B: Preview *")
            .size(StudioButtonSize::Compact)
            .variant(StudioButtonVariant::PreviewB)
            .active(active_slot == AbSlot::PreviewB)
            .debug_selector(AB_SLOT_B_BTN_SELECTOR);
        if let Some(ref cb) = shared_slot_cb {
            let cb = Arc::clone(cb);
            btn_b = btn_b.on_click(move |_, window, cx| {
                cb(&AbSlot::PreviewB, window, cx);
            });
        }

        let mut btn_revert = StudioButton::new(AB_REVERT_BTN_SELECTOR, "Revert")
            .size(StudioButtonSize::Compact)
            .variant(StudioButtonVariant::Danger)
            .debug_selector(AB_REVERT_BTN_SELECTOR);
        if let Some(cb) = self.on_revert {
            btn_revert = btn_revert.on_click(move |evt, window, cx| {
                cb(evt, window, cx);
            });
        }

        let mut btn_accept = StudioButton::new(AB_ACCEPT_BTN_SELECTOR, "Accept")
            .size(StudioButtonSize::Compact)
            .variant(StudioButtonVariant::Play)
            .active(true)
            .debug_selector(AB_ACCEPT_BTN_SELECTOR);
        if let Some(cb) = self.on_accept {
            btn_accept = btn_accept.on_click(move |evt, window, cx| {
                cb(evt, window, cx);
            });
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
                        .child(btn_a)
                        .child(btn_b),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.0))
                        .child(btn_revert)
                        .child(btn_accept),
                ),
        )
        .into_any_element()
    }
}
