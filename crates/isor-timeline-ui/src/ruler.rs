use std::sync::Arc;

use gpui::prelude::*;
use gpui::{
    App, Bounds, ClickEvent, CursorStyle, ElementId, SharedString, Window, canvas, div, fill,
    point, px, size,
};
use isor_core::SectionId;
use isor_protocol::{LoopRange, SongSection};
use isor_ui_kit::{StudioTheme, parse_hex_color};

type LoopToggleCallback = Box<dyn Fn(Option<LoopRange>, &mut Window, &mut App) + 'static>;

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

/// Formats the deterministic `debug_selector` for a [`SongSection`] block.
#[must_use]
pub fn section_block_selector(section_id: &SectionId) -> String {
    format!("section-block-{section_id}")
}

/// Zone 2 Song-Block Ruler displaying bar grid ticks, active loop highlight, and clickable section blocks.
#[derive(IntoElement)]
pub struct SongBlockRuler {
    id: ElementId,
    sections: Arc<[SongSection]>,
    loop_range: Option<LoopRange>,
    total_bars: u64,
    pixels_per_bar: f32,
    header_width_px: f32,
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
    pub fn on_loop_change(
        mut self,
        handler: impl Fn(Option<LoopRange>, &mut Window, &mut App) + 'static,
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

                if let Some(lr) = active_loop
                    && lr.enabled
                {
                    let loop_x =
                        origin_x + (lr.start_bar.saturating_sub(1) as f32) * ppb;
                    let loop_w = (lr.end_bar.saturating_sub(lr.start_bar) as f32) * ppb;
                    let clamped_x = loop_x.max(origin_x);
                    let clamped_end = (loop_x + loop_w).min(origin_x + width);
                    if clamped_end > clamped_x {
                        let mut loop_tint = theme.accent_loop;
                        loop_tint.a = 0.16;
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
                                size(px(clamped_end - clamped_x), px(2.0)),
                            ),
                            theme.accent_loop,
                        ));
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
                        cb(next_loop, window, cx);
                    });
                }

                lane = lane.child(block);
            }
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
