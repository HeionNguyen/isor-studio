use std::sync::Arc;

use gpui::prelude::*;
use gpui::{
    App, Bounds, ClickEvent, CursorStyle, ElementId, SharedString, Window, canvas, div, fill,
    point, px, size,
};
use isor_core::{SectionId, TempoMap};
use isor_protocol::{LoopRange, RealtimeTelemetryReader, SongSection};
use isor_ui_kit::{StudioTheme, parse_hex_color};

use crate::clip_lane::TimelinePlayheadOverlay;
use crate::transport_clock::PlayheadPaintProbe;

type LoopToggleCallback = Box<dyn Fn(&Option<LoopRange>, &mut Window, &mut App) + 'static>;

/// Computes `(left_px, width_px)` for an arrangement [`SongSection`] from bar `1`.
#[must_use]
pub fn section_horizontal_bounds_px(section: &SongSection, pixels_per_bar: f32) -> (f32, f32) {
    let ppb = if pixels_per_bar.is_finite() && pixels_per_bar > 0.0 {
        f64::from(pixels_per_bar)
    } else {
        48.0
    };
    let start_zero = f64::from(section.bar_start.saturating_sub(1));
    let len = f64::from(section.length_bars.max(1));
    let left_px = (start_zero * ppb) as f32;
    let width_px = ((len * ppb) as f32).max(1.0);
    (left_px, width_px)
}

/// Computes `(left_px, width_px)` for a [`LoopRange`] bracket `[start_bar .. end_bar)` from bar `1`.
#[must_use]
pub fn loop_horizontal_bounds_px(loop_range: LoopRange, pixels_per_bar: f32) -> (f32, f32) {
    let ppb = if pixels_per_bar.is_finite() && pixels_per_bar > 0.0 {
        f64::from(pixels_per_bar)
    } else {
        48.0
    };
    let start_zero = f64::from(loop_range.start_bar.saturating_sub(1));
    let span_bars = f64::from(loop_range.end_bar.saturating_sub(loop_range.start_bar).max(1));
    let left_px = (start_zero * ppb) as f32;
    let width_px = ((span_bars * ppb) as f32).max(1.0);
    (left_px, width_px)
}

/// Computes the next [`LoopRange`] when clicking a [`SongSection`] block (`[bar_start .. bar_start + length_bars)`).
///
/// Clicking an unselected or disabled section loop activates `[bar_start .. end_bar)` (`enabled = true`);
/// clicking an already active identical section loop toggles `enabled` to `false`.
#[must_use]
pub fn toggle_section_loop_range(
    current: Option<LoopRange>,
    section: &SongSection,
) -> Option<LoopRange> {
    let start_bar = section.bar_start.max(1);
    let end_excl_u64 = section.end_bar_exclusive().min(u64::from(u32::MAX));
    let end_bar = u32::try_from(end_excl_u64).unwrap_or(u32::MAX);
    if end_bar <= start_bar {
        return current;
    }

    let next_enabled = match current {
        Some(lr) if lr.start_bar == start_bar && lr.end_bar == end_bar => !lr.enabled,
        _ => true,
    };
    LoopRange::new(start_bar, end_bar, next_enabled).ok()
}

/// Toggles an existing [`LoopRange`]'s `enabled` state, or initializes an enabled [`LoopRange`]
/// from the first [`SongSection`] (falling back to bars `1..5` when `sections` is empty).
#[must_use]
pub fn toggle_or_init_loop_range(
    current: Option<LoopRange>,
    sections: &[SongSection],
) -> Option<LoopRange> {
    if let Some(lr) = current {
        return LoopRange::new(lr.start_bar, lr.end_bar, !lr.enabled).ok();
    }
    if let Some(first) = sections.first()
        && let Some(section_lr) = toggle_section_loop_range(None, first)
    {
        return Some(section_lr);
    }
    LoopRange::new(1, 5, true).ok()
}

/// Formats the deterministic `debug_selector` for a [`SongSection`] block.
#[must_use]
pub fn section_block_selector(section_id: &SectionId) -> String {
    format!("section-block-{section_id}")
}

/// Zone 2 Song-Block Ruler displaying bar grid ticks, active/inactive loop bracket span, and clickable section blocks.
#[derive(IntoElement)]
pub struct SongBlockRuler {
    id: ElementId,
    sections: Arc<[SongSection]>,
    loop_range: Option<LoopRange>,
    total_bars: u64,
    pixels_per_bar: f32,
    header_width_px: f32,
    telemetry: Option<Arc<dyn RealtimeTelemetryReader>>,
    tempo_map: Option<Arc<TempoMap>>,
    is_playing: bool,
    playhead_probe: Option<Arc<PlayheadPaintProbe>>,
    on_loop_change: Option<LoopToggleCallback>,
}

impl SongBlockRuler {
    #[must_use]
    pub fn new(
        id: impl Into<ElementId>,
        sections: Arc<[SongSection]>,
        total_bars: u64,
        pixels_per_bar: f32,
    ) -> Self {
        Self {
            id: id.into(),
            sections,
            loop_range: None,
            total_bars: total_bars.max(1),
            pixels_per_bar: if pixels_per_bar.is_finite() && pixels_per_bar > 0.0 {
                pixels_per_bar
            } else {
                48.0
            },
            header_width_px: 200.0,
            telemetry: None,
            tempo_map: None,
            is_playing: false,
            playhead_probe: None,
            on_loop_change: None,
        }
    }

    #[must_use]
    pub fn loop_range(mut self, loop_range: Option<LoopRange>) -> Self {
        self.loop_range = loop_range;
        self
    }

    #[must_use]
    pub fn header_width_px(mut self, width_px: f32) -> Self {
        if width_px.is_finite() && width_px >= 0.0 {
            self.header_width_px = width_px;
        }
        self
    }

    #[must_use]
    pub fn telemetry(mut self, reader: Arc<dyn RealtimeTelemetryReader>) -> Self {
        self.telemetry = Some(reader);
        self
    }

    #[must_use]
    pub fn tempo_map(mut self, tempo_map: Arc<TempoMap>) -> Self {
        self.tempo_map = Some(tempo_map);
        self
    }

    #[must_use]
    pub fn is_playing(mut self, is_playing: bool) -> Self {
        self.is_playing = is_playing;
        self
    }

    #[must_use]
    pub fn playhead_probe(mut self, probe: Arc<PlayheadPaintProbe>) -> Self {
        self.playhead_probe = Some(probe);
        self
    }

    #[must_use]
    pub fn on_loop_change(
        mut self,
        handler: impl Fn(&Option<LoopRange>, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_loop_change = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for SongBlockRuler {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = StudioTheme::global_or_default(cx);
        let ppb = self.pixels_per_bar;
        let total_bars = self.total_bars;
        let active_loop = self.loop_range;
        let shared_cb: Option<Arc<LoopToggleCallback>> = self.on_loop_change.map(Arc::new);

        let ruler_grid = canvas(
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

                if let Some(lr) = active_loop {
                    let (rel_x, loop_w) = loop_horizontal_bounds_px(lr, ppb);
                    let loop_x = origin_x + rel_x;
                    let clamped_x = loop_x.max(origin_x);
                    let clamped_end = (loop_x + loop_w).min(origin_x + width);
                    if clamped_end > clamped_x {
                        let bracket_color = if lr.enabled {
                            theme.accent_loop
                        } else {
                            theme.border_strong
                        };
                        let mut loop_tint = bracket_color;
                        loop_tint.a = if lr.enabled { 0.16 } else { 0.06 };
                        let bar_h: f32 = if lr.enabled { 2.0 } else { 1.5 };
                        let cap_h: f32 = if lr.enabled { 7.0 } else { 5.0 };

                        window.paint_quad(fill(
                            Bounds::new(
                                point(px(clamped_x), px(origin_y)),
                                size(px(clamped_end - clamped_x), px(height)),
                            ),
                            loop_tint,
                        ));
                        window.paint_quad(fill(
                            Bounds::new(
                                point(px(clamped_x), px(origin_y)),
                                size(px(clamped_end - clamped_x), px(bar_h)),
                            ),
                            bracket_color,
                        ));
                        if loop_x >= origin_x {
                            window.paint_quad(fill(
                                Bounds::new(
                                    point(px(clamped_x), px(origin_y)),
                                    size(px(2.0), px(cap_h.min(height))),
                                ),
                                bracket_color,
                            ));
                        }
                        if loop_x + loop_w <= origin_x + width {
                            let right_cap_x = (clamped_end - 2.0).max(clamped_x);
                            window.paint_quad(fill(
                                Bounds::new(
                                    point(px(right_cap_x), px(origin_y)),
                                    size(px(2.0), px(cap_h.min(height))),
                                ),
                                bracket_color,
                            ));
                        }
                    }
                }

                let max_visible_bars = ((width / ppb.max(1.0)).ceil() as u64)
                    .min(total_bars)
                    .min(2_048);
                for bar_idx in 0..=max_visible_bars {
                    let tick_x = origin_x + (bar_idx as f32) * ppb;
                    if tick_x > origin_x + width {
                        break;
                    }
                    let is_phrase = bar_idx % 4 == 0;
                    let tick_h = if is_phrase { 8.0 } else { 4.0 };
                    let tick_color = if is_phrase {
                        theme.border_strong
                    } else {
                        theme.border_subtle
                    };
                    window.paint_quad(fill(
                        Bounds::new(
                            point(px(tick_x), px(origin_y + height - tick_h)),
                            size(px(1.0), px(tick_h)),
                        ),
                        tick_color,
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
            .id("timeline-section-lane")
            .debug_selector(|| "timeline-section-lane".to_owned())
            .flex_1()
            .h_full()
            .relative()
            .overflow_hidden()
            .child(ruler_grid);

        if let Some(lr) = active_loop {
            let (loop_left_px, loop_width_px) = loop_horizontal_bounds_px(lr, ppb);
            let state_selector = if lr.enabled {
                "timeline-loop-bracket-active"
            } else {
                "timeline-loop-bracket-inactive"
            };
            let mut bracket = div()
                .id("timeline-loop-bracket")
                .debug_selector(|| "timeline-loop-bracket".to_owned())
                .absolute()
                .top(px(0.0))
                .left(px(loop_left_px))
                .w(px(loop_width_px.max(4.0)))
                .h(px(3.0))
                .bg(if lr.enabled {
                    theme.accent_loop
                } else {
                    theme.border_strong
                })
                .cursor(CursorStyle::PointingHand)
                .child(
                    div()
                        .id(state_selector)
                        .debug_selector(move || state_selector.to_owned())
                        .size_full(),
                );
            if let Some(ref cb) = shared_cb {
                let cb = Arc::clone(cb);
                bracket = bracket.on_click(move |_: &ClickEvent, window, cx| {
                    cx.stop_propagation();
                    let next = LoopRange::new(lr.start_bar, lr.end_bar, !lr.enabled).ok();
                    cb(&next, window, cx);
                });
            }
            lane = lane.child(bracket);
        }

        if self.sections.is_empty() {
            lane = lane.child(
                div()
                    .h_full()
                    .px(px(8.0))
                    .flex()
                    .items_center()
                    .text_size(px(11.0))
                    .text_color(theme.text_muted)
                    .child(SharedString::from(format!(
                        "1..{total_bars} bars (No arrangement sections)"
                    ))),
            );
        } else {
            for section in self.sections.iter() {
                let (left_px, width_px) = section_horizontal_bounds_px(section, ppb);
                let accent = parse_hex_color(&section.color).unwrap_or(theme.accent_primary);
                let end_excl = section.end_bar_exclusive().min(u64::from(u32::MAX)) as u32;
                let is_looping_section = active_loop.is_some_and(|lr| {
                    lr.enabled && lr.start_bar == section.bar_start && lr.end_bar == end_excl
                });
                let selector = section_block_selector(&section.id);
                let section_clone = section.clone();
                let cb_clone = shared_cb.clone();

                let mut block = div()
                    .id(SharedString::from(selector.clone()))
                    .debug_selector(move || selector.clone())
                    .absolute()
                    .top(px(3.0))
                    .left(px(left_px))
                    .w(px((width_px - 1.0).max(16.0)))
                    .h(px(22.0))
                    .px(px(6.0))
                    .rounded(px(3.0))
                    .bg(if is_looping_section {
                        theme.panel_active
                    } else {
                        theme.panel_secondary
                    })
                    .border_1()
                    .border_color(if is_looping_section {
                        theme.accent_loop
                    } else {
                        accent
                    })
                    .cursor(CursorStyle::PointingHand)
                    .flex()
                    .flex_row()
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
                            .text_color(if is_looping_section {
                                theme.accent_loop
                            } else {
                                theme.text_secondary
                            })
                            .child(SharedString::from(format!("{}b", section.length_bars))),
                    );

                if let Some(cb) = cb_clone {
                    block = block.on_click(move |_: &ClickEvent, window, cx| {
                        cx.stop_propagation();
                        let next_loop = toggle_section_loop_range(active_loop, &section_clone);
                        cb(&next_loop, window, cx);
                    });
                }

                lane = lane.child(block);
            }
        }

        if let Some(telemetry) = self.telemetry {
            let tm = self.tempo_map.unwrap_or_default();
            let ts = tm.time_signature_at(isor_core::Tick::ZERO);
            let ticks_per_bar = ts.ticks_per_bar(tm.ppq());
            let mut overlay = TimelinePlayheadOverlay::new(
                telemetry,
                tm.bpm_at(isor_core::Tick::ZERO),
                ticks_per_bar,
                tm.ppq(),
                ppb,
            )
            .with_id("timeline-ruler-playhead-overlay")
            .tempo_map(tm)
            .is_playing(self.is_playing);
            if let Some(probe) = self.playhead_probe {
                overlay = overlay.paint_probe(probe);
            }
            lane = lane.child(overlay);
        }

        div()
            .id(self.id)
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
                    .w(px(self.header_width_px))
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
            .child(lane)
    }
}
