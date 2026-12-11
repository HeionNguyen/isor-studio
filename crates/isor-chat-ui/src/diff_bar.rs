use std::sync::Arc;

use gpui::prelude::*;
use gpui::{App, ClickEvent, Empty, Rgba, SharedString, Window, div, px};
use isor_protocol::{
    AbSlot, LOW_END_MASKING_MAX_HZ, LOW_END_MASKING_MIN_HZ, MusicalDiffBarState,
    TRUE_PEAK_WARNING_THRESHOLD_DBTP,
};
use isor_ui_kit::{StudioButton, StudioButtonSize, StudioButtonVariant, StudioTheme};

use crate::selectors::{
    AB_ACCEPT_BTN_SELECTOR, AB_ACOUSTIC_METRICS_SELECTOR, AB_MASKING_WARNING_BADGE_SELECTOR,
    AB_PEAK_WARNING_BADGE_SELECTOR, AB_REVERT_BTN_SELECTOR, AB_SLOT_A_BTN_SELECTOR,
    AB_SLOT_B_BTN_SELECTOR, AB_UNDO_LOCK_BADGE_SELECTOR, STICKY_AB_BAR_SELECTOR,
};

type SlotSelectCallback = Box<dyn Fn(&AbSlot, &mut Window, &mut App) + 'static>;
type DiffActionCallback = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

fn normalize_display_zero(value: f32) -> f32 {
    if (f64::from(value) * 10.0).round() == 0.0 {
        0.0
    } else {
        value
    }
}

fn diff_bar_border_color(state: &MusicalDiffBarState, theme: &StudioTheme) -> Rgba {
    if state.has_peak_warning {
        theme.accent_danger
    } else if state.has_low_end_masking_warning {
        theme.accent_solo
    } else {
        theme.accent_preview_b
    }
}

/// Formats the `LUFS / True-Peak dBTP / Clipped Samples` readout for [`MusicalDiffBar`],
/// including signed A/B delta values (`Δ LUFS / Δ dBTP`) when baseline metrics are available.
#[must_use]
pub fn format_diff_acoustic_metrics(state: &MusicalDiffBarState) -> String {
    let lufs_base = state.integrated_lufs.map_or_else(
        || "-- LUFS".to_owned(),
        |v| format!("{:.1} LUFS", normalize_display_zero(v)),
    );
    let lufs = match state.lufs_delta {
        Some(delta) => format!("{lufs_base} ({:+.1} LU)", normalize_display_zero(delta)),
        None => lufs_base,
    };
    let peak_base = state.true_peak_dbtp.map_or_else(
        || "-- dBTP".to_owned(),
        |v| format!("{:.1} dBTP", normalize_display_zero(v)),
    );
    let peak = match state.true_peak_delta_dbtp {
        Some(delta) => format!("{peak_base} ({:+.1} dB)", normalize_display_zero(delta)),
        None => peak_base,
    };
    format!("{lufs} · Peak {peak} · {} Clips", state.clipped_samples)
}

/// Returns a warning badge label when `state.has_peak_warning` is `true`
/// (`clipped_samples > 0`, `true_peak_dbtp > -0.3 dBTP`, or `!clipping_tracks.is_empty()`).
#[must_use]
pub fn format_peak_warning_badge(state: &MusicalDiffBarState) -> Option<String> {
    if !state.has_peak_warning {
        return None;
    }
    match (state.true_peak_dbtp, state.clipped_samples) {
        (Some(tp), clips) if clips > 0 => {
            Some(format!("CLIPPING WARN: {tp:+.1} dBTP · {clips} clipped"))
        }
        (None, clips) if clips > 0 => Some(format!("CLIPPING WARN: {clips} clipped samples")),
        (Some(tp), _) if tp > TRUE_PEAK_WARNING_THRESHOLD_DBTP => Some(format!(
            "TRUE-PEAK WARN: {tp:+.1} dBTP (> {TRUE_PEAK_WARNING_THRESHOLD_DBTP:.1} dBTP)"
        )),
        _ if !state.clipping_tracks.is_empty() => Some(format!(
            "CLIPPING WARN: {} track(s)",
            state.clipping_tracks.len()
        )),
        (Some(tp), _) => Some(format!(
            "TRUE-PEAK WARN: {tp:+.1} dBTP (> {TRUE_PEAK_WARNING_THRESHOLD_DBTP:.1} dBTP)"
        )),
        (None, clips) => Some(format!("CLIPPING WARN: {clips} clipped samples")),
    }
}

/// Returns a warning badge label when `state.has_low_end_masking_warning` is `true`
/// (`40-160 Hz` low-end spectral masking alerts present).
#[must_use]
pub fn format_masking_warning_badge(state: &MusicalDiffBarState) -> Option<String> {
    if !state.has_low_end_masking_warning {
        return None;
    }
    match state
        .low_end_masking_summary
        .as_deref()
        .map(str::trim)
        .filter(|summary| !summary.is_empty())
    {
        Some(summary) => Some(format!(
            "LOW-END MASKING ({LOW_END_MASKING_MIN_HZ}-{LOW_END_MASKING_MAX_HZ}Hz): {summary}"
        )),
        None => {
            let count = state.low_end_masking_count.max(1);
            Some(format!(
                "LOW-END MASKING ({LOW_END_MASKING_MIN_HZ}-{LOW_END_MASKING_MAX_HZ}Hz): {count} pair(s)"
            ))
        }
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
        let border_color = diff_bar_border_color(&self.state, &theme);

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

        if let Some(masking_label) = format_masking_warning_badge(&self.state) {
            card = card.child(
                div()
                    .id(AB_MASKING_WARNING_BADGE_SELECTOR)
                    .debug_selector(|| AB_MASKING_WARNING_BADGE_SELECTOR.to_owned())
                    .px(px(6.0))
                    .py(px(3.0))
                    .rounded(px(4.0))
                    .bg(theme.surface_input)
                    .border_1()
                    .border_color(theme.accent_solo)
                    .text_size(px(10.0))
                    .text_color(theme.accent_solo)
                    .child(SharedString::from(masking_label)),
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use isor_core::TrackId;
    use isor_protocol::{AbSlot, MusicalDiffBarState};
    use isor_ui_kit::StudioTheme;

    use super::{
        diff_bar_border_color, format_diff_acoustic_metrics, format_masking_warning_badge,
        format_peak_warning_badge,
    };

    fn base_bar_state() -> MusicalDiffBarState {
        MusicalDiffBarState {
            visible: true,
            active_ab_slot: AbSlot::PreviewB,
            undo_redo_locked: true,
            summary: Arc::from("Test preview"),
            base_revision: None,
            preview_revision: None,
            integrated_lufs: Some(-14.1),
            true_peak_dbtp: Some(-1.1),
            clipped_samples: 0,
            has_peak_warning: false,
            base_integrated_lufs: None,
            base_true_peak_dbtp: None,
            lufs_delta: None,
            true_peak_delta_dbtp: None,
            low_end_masking_count: 0,
            low_end_masking_summary: None,
            has_low_end_masking_warning: false,
            clipping_tracks: Vec::new(),
            masking_tracks: Vec::new(),
        }
    }

    #[test]
    fn diff_bar_border_color_prioritizes_peak_over_masking_over_preview() {
        let theme = StudioTheme::dark_metal();
        let mut state = base_bar_state();
        assert_eq!(
            diff_bar_border_color(&state, &theme),
            theme.accent_preview_b
        );

        state.has_low_end_masking_warning = true;
        assert_eq!(diff_bar_border_color(&state, &theme), theme.accent_solo);

        state.has_peak_warning = true;
        assert_eq!(diff_bar_border_color(&state, &theme), theme.accent_danger);

        state.has_low_end_masking_warning = false;
        assert_eq!(diff_bar_border_color(&state, &theme), theme.accent_danger);
    }

    #[test]
    fn acoustic_metrics_and_warning_badge_formatters_cover_ab_deltas_and_edge_cases() {
        let mut state = base_bar_state();
        assert_eq!(
            format_diff_acoustic_metrics(&state),
            "-14.1 LUFS · Peak -1.1 dBTP · 0 Clips"
        );
        assert_eq!(format_peak_warning_badge(&state), None);
        assert_eq!(format_masking_warning_badge(&state), None);

        // Full A/B deltas
        state.base_integrated_lufs = Some(-15.9);
        state.base_true_peak_dbtp = Some(-0.2);
        state.lufs_delta = Some(1.8);
        state.true_peak_delta_dbtp = Some(-0.9);
        assert_eq!(
            format_diff_acoustic_metrics(&state),
            "-14.1 LUFS (+1.8 LU) · Peak -1.1 dBTP (-0.9 dB) · 0 Clips"
        );

        // Negative-zero delta normalization
        state.lufs_delta = Some(-0.0);
        state.true_peak_delta_dbtp = Some(-0.01);
        assert_eq!(
            format_diff_acoustic_metrics(&state),
            "-14.1 LUFS (+0.0 LU) · Peak -1.1 dBTP (+0.0 dB) · 0 Clips"
        );

        // Peak warning: clips > 0 with Some(tp)
        state.has_peak_warning = true;
        state.true_peak_dbtp = Some(0.7);
        state.clipped_samples = 18;
        assert_eq!(
            format_peak_warning_badge(&state).as_deref(),
            Some("CLIPPING WARN: +0.7 dBTP · 18 clipped")
        );

        // Peak warning: clips == 0 and true_peak_dbtp > -0.3 dBTP
        state.clipped_samples = 0;
        state.true_peak_dbtp = Some(-0.2);
        assert_eq!(
            format_peak_warning_badge(&state).as_deref(),
            Some("TRUE-PEAK WARN: -0.2 dBTP (> -0.3 dBTP)")
        );

        // Peak warning: clips == 0, master true peak safe, track-level clipping
        state.true_peak_dbtp = Some(-1.0);
        let trk_kick = TrackId::new("trk_kick").unwrap_or_else(|e| panic!("{e}"));
        let trk_bass = TrackId::new("trk_bass").unwrap_or_else(|e| panic!("{e}"));
        state.clipping_tracks = vec![trk_kick, trk_bass];
        assert_eq!(
            format_peak_warning_badge(&state).as_deref(),
            Some("CLIPPING WARN: 2 track(s)")
        );

        // Masking warning: summary vs fallback pair count
        state.has_low_end_masking_warning = true;
        state.low_end_masking_count = 1;
        state.low_end_masking_summary = Some(Arc::from("trk_kick <-> trk_bass @ 80Hz"));
        assert_eq!(
            format_masking_warning_badge(&state).as_deref(),
            Some("LOW-END MASKING (40-160Hz): trk_kick <-> trk_bass @ 80Hz")
        );

        state.low_end_masking_count = 3;
        state.low_end_masking_summary = None;
        assert_eq!(
            format_masking_warning_badge(&state).as_deref(),
            Some("LOW-END MASKING (40-160Hz): 3 pair(s)")
        );

        // Blank summary falls back to pair count
        state.low_end_masking_summary = Some(Arc::from("   "));
        assert_eq!(
            format_masking_warning_badge(&state).as_deref(),
            Some("LOW-END MASKING (40-160Hz): 3 pair(s)")
        );
    }
}
