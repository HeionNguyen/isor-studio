use std::sync::Arc;

use gpui::prelude::*;
use gpui::{App, Bounds, ElementId, SharedString, Window, canvas, div, fill, point, px, size};
use isor_core::{BarBeat, TimeSignature};
use isor_protocol::ChordEvent;
use isor_ui_kit::StudioTheme;

/// Computes the horizontal pixel offset for a [`ChordEvent`] from bar `1.1.0`:
/// `(bar - 1 + (beat - 1 + tick / ticks_per_beat) / numerator) * pixels_per_bar`.
#[must_use]
pub fn chord_horizontal_offset_px(
    chord: &ChordEvent,
    time_signature: TimeSignature,
    ppq: u32,
    pixels_per_bar: f32,
) -> f32 {
    let ppb = if pixels_per_bar.is_finite() && pixels_per_bar > 0.0 {
        f64::from(pixels_per_bar)
    } else {
        48.0
    };
    let numerator = f64::from(time_signature.numerator().max(1));
    let safe_ppq = if ppq >= 8 && ppq.is_multiple_of(8) {
        ppq
    } else {
        960
    };
    let ticks_per_beat = f64::from(time_signature.ticks_per_beat(safe_ppq).max(1));
    let bar_zero = f64::from(chord.position.bar.saturating_sub(1));
    let beat_zero = f64::from(chord.position.beat.saturating_sub(1))
        + (f64::from(chord.position.tick) / ticks_per_beat);
    let bars_offset = bar_zero + (beat_zero / numerator);
    (bars_offset * ppb) as f32
}

/// Formats the deterministic `debug_selector` for a [`ChordEvent`] pill.
#[must_use]
pub fn chord_pill_selector(position: BarBeat) -> String {
    if position.tick == 0 {
        format!("chord-pill-{}.{}", position.bar, position.beat)
    } else {
        format!(
            "chord-pill-{}.{}.{}",
            position.bar, position.beat, position.tick
        )
    }
}

/// Zone 2 Global Chord Track rendering bar/beat-aligned chord symbol pills (`1.1: Fm9`, `3.1: DbMaj7`, ...).
#[derive(IntoElement)]
pub struct ChordTrackStrip {
    id: ElementId,
    chords: Arc<[ChordEvent]>,
    time_signature: TimeSignature,
    ppq: u32,
    total_bars: u64,
    pixels_per_bar: f32,
    header_width_px: f32,
}

impl ChordTrackStrip {
    #[must_use]
    pub fn new(
        id: impl Into<ElementId>,
        chords: Arc<[ChordEvent]>,
        time_signature: TimeSignature,
        ppq: u32,
        total_bars: u64,
        pixels_per_bar: f32,
    ) -> Self {
        Self {
            id: id.into(),
            chords,
            time_signature,
            ppq: ppq.max(8),
            total_bars: total_bars.max(1),
            pixels_per_bar: if pixels_per_bar.is_finite() && pixels_per_bar > 0.0 {
                pixels_per_bar
            } else {
                48.0
            },
            header_width_px: 200.0,
        }
    }

    #[must_use]
    pub fn header_width_px(mut self, width_px: f32) -> Self {
        if width_px.is_finite() && width_px >= 0.0 {
            self.header_width_px = width_px;
        }
        self
    }
}

impl RenderOnce for ChordTrackStrip {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = StudioTheme::global_or_default(cx);
        let ppb = self.pixels_per_bar;
        let total_bars = self.total_bars;

        let grid_bg = canvas(
            move |bounds, _, _| bounds,
            move |bounds, _, window, cx| {
                let theme = StudioTheme::global_or_default(cx);
                let origin_x = f32::from(bounds.origin.x);
                let origin_y = f32::from(bounds.origin.y);
                let width = f32::from(bounds.size.width);
                let height = f32::from(bounds.size.height);
                if width <= 0.0 || height <= 0.0 {
                    return;
                }
                let max_visible_bars = ((width / ppb.max(1.0)).ceil() as u64)
                    .min(total_bars)
                    .min(2_048);
                for bar_idx in 0..=max_visible_bars {
                    let line_x = origin_x + (bar_idx as f32) * ppb;
                    if line_x > origin_x + width {
                        break;
                    }
                    window.paint_quad(fill(
                        Bounds::new(point(px(line_x), px(origin_y)), size(px(1.0), px(height))),
                        theme.border_subtle,
                    ));
                }
            },
        )
        .absolute()
        .top_0()
        .bottom_0()
        .left_0()
        .right_0();

        let mut lane = div()
            .id("timeline-chord-lane")
            .debug_selector(|| "timeline-chord-lane".to_owned())
            .flex_1()
            .h_full()
            .relative()
            .overflow_hidden()
            .child(grid_bg);

        if self.chords.is_empty() {
            lane = lane.child(
                div()
                    .h_full()
                    .px(px(8.0))
                    .flex()
                    .items_center()
                    .text_size(px(11.0))
                    .text_color(theme.text_muted)
                    .child("No global chords"),
            );
        } else {
            for chord in self.chords.iter() {
                let left_px = chord_horizontal_offset_px(
                    chord,
                    self.time_signature,
                    self.ppq,
                    ppb,
                );
                let selector = chord_pill_selector(chord.position);
                lane = lane.child(
                    div()
                        .id(SharedString::from(selector.clone()))
                        .debug_selector(move || selector.clone())
                        .absolute()
                        .top(px(2.0))
                        .left(px(left_px))
                        .h(px(19.0))
                        .px(px(6.0))
                        .rounded(px(3.0))
                        .bg(theme.surface_elevated)
                        .border_1()
                        .border_color(theme.border_subtle)
                        .flex()
                        .items_center()
                        .text_size(px(11.0))
                        .text_color(theme.accent_loop)
                        .child(SharedString::from(chord.to_wire_string())),
                );
            }
        }

        div()
            .id(self.id)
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
                    .w(px(self.header_width_px))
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
            .child(lane)
    }
}
