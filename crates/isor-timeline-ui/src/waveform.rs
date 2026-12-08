use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use gpui::prelude::*;
use gpui::{
    App, Bounds, ClickEvent, CursorStyle, Element, ElementId, ExternalPaths, GlobalElementId,
    InspectorElementId, LayoutId, Pixels, SharedString, Style, StyleRefinement, Styled, Window,
    canvas, div, fill, point, px, size,
};
use isor_core::{ClipId, DEFAULT_SAMPLE_RATE, TempoMap, Tick, TimeSignature, TrackId};
use isor_protocol::{
    AudioClipSnapshot, ImportMediaKind, RealtimeTelemetryReader, TrackKind, TrackSnapshot,
    WaveformMipmap, WaveformPeakBucket,
};
use isor_ui_kit::StudioTheme;

use crate::clip_lane::TimelinePlayheadOverlay;
use crate::transport_clock::{
    PlayheadPaintProbe, bar_beat_to_bars_from_start, build_transport_tempo_map,
    sanitize_sample_rate,
};

pub(crate) type ClipSelectCallback =
    Box<dyn Fn(&(TrackId, ClipId), &mut Window, &mut App) + 'static>;
pub(crate) type TrackSelectCallback = Box<dyn Fn(&TrackId, &mut Window, &mut App) + 'static>;
pub(crate) type MediaDropCallback =
    Box<dyn Fn(&TimelineDropEvent, &mut Window, &mut App) + 'static>;

/// Maximum horizontal waveform columns painted per clip element to bound GPU quad submission.
const MAX_WAVEFORM_COLUMNS: f32 = 4_096.0;

/// Single-reference payload emitted when supported media files are dropped onto a Timeline lane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimelineDropEvent {
    pub paths: Vec<PathBuf>,
    pub target_track_id: Option<TrackId>,
    pub place_at_tick: Tick,
}

/// Filters dropped or selected file paths to those supported by `ImportMediaKind`
/// (`.wav`, `.flac`, `.mp3`, `.mid`, `.midi`) without performing any disk I/O.
#[must_use]
pub fn filter_supported_media_paths(paths: &[PathBuf]) -> Vec<PathBuf> {
    paths
        .iter()
        .filter(|path| ImportMediaKind::detect_from_path(path).is_ok())
        .cloned()
        .collect()
}

/// Computes `(left_px, width_px)` for an [`AudioClipSnapshot`] relative to bar `1.1.0`.
#[must_use]
pub fn audio_clip_horizontal_bounds_px(
    clip: &AudioClipSnapshot,
    tempo_map: &TempoMap,
    pixels_per_bar: f32,
) -> (f32, f32) {
    let ppb = if pixels_per_bar.is_finite() && pixels_per_bar > 0.0 {
        f64::from(pixels_per_bar)
    } else {
        48.0
    };
    let start_bb = tempo_map.tick_to_bar_beat(clip.start_tick);
    let start_ts = tempo_map.time_signature_at(clip.start_tick);
    let start_bars = bar_beat_to_bars_from_start(start_bb, start_ts, tempo_map.ppq());

    let end_tick = clip.end_tick(tempo_map);
    let end_bb = tempo_map.tick_to_bar_beat(end_tick);
    let end_ts = tempo_map.time_signature_at(end_tick);
    let end_bars = bar_beat_to_bars_from_start(end_bb, end_ts, tempo_map.ppq());

    let left_px = (start_bars * ppb).max(0.0) as f32;
    let width_px = (((end_bars - start_bars).max(0.0) * ppb) as f32).max(4.0);
    (left_px, width_px)
}

/// Formats the deterministic `debug_selector` for an audio clip card on a track arrangement lane.
#[must_use]
pub fn audio_clip_selector(track_id: &TrackId, clip_id: &ClipId) -> String {
    format!("timeline-audio-clip-{track_id}-{clip_id}")
}

/// Formats the deterministic `debug_selector` for a clip's GPU [`WaveformMipmapElement`].
#[must_use]
pub fn waveform_element_selector(track_id: &TrackId, clip_id: &ClipId) -> String {
    format!("timeline-waveform-{track_id}-{clip_id}")
}

/// Lock-free atomic probe recording the most recent [`WaveformMipmapElement::paint`] pass.
///
/// Safe for deterministic headless `#[gpui::test]` verification across zoom scales with zero
/// heap allocations, zero locks, and zero `cx.notify()` churn.
#[derive(Debug, Default)]
pub struct WaveformPaintProbe {
    paint_count: AtomicU64,
    last_columns_painted: AtomicU32,
    last_frames_per_bucket: AtomicU32,
    last_frames_per_pixel_bits: AtomicU64,
    last_width_px_bits: AtomicU32,
    last_max_peak_bits: AtomicU32,
    last_max_rms_bits: AtomicU32,
    last_channel_count: AtomicU32,
}

impl WaveformPaintProbe {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            paint_count: AtomicU64::new(0),
            last_columns_painted: AtomicU32::new(0),
            last_frames_per_bucket: AtomicU32::new(0),
            last_frames_per_pixel_bits: AtomicU64::new(0),
            last_width_px_bits: AtomicU32::new(0),
            last_max_peak_bits: AtomicU32::new(0),
            last_max_rms_bits: AtomicU32::new(0),
            last_channel_count: AtomicU32::new(0),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_paint(
        &self,
        columns_painted: u32,
        frames_per_bucket: u32,
        frames_per_pixel: f64,
        width_px: f32,
        max_peak: f32,
        max_rms: f32,
        channel_count: u8,
    ) {
        self.last_columns_painted
            .store(columns_painted, Ordering::Relaxed);
        self.last_frames_per_bucket
            .store(frames_per_bucket, Ordering::Relaxed);
        self.last_frames_per_pixel_bits
            .store(frames_per_pixel.to_bits(), Ordering::Relaxed);
        self.last_width_px_bits
            .store(width_px.to_bits(), Ordering::Relaxed);
        self.last_max_peak_bits
            .store(max_peak.to_bits(), Ordering::Relaxed);
        self.last_max_rms_bits
            .store(max_rms.to_bits(), Ordering::Relaxed);
        self.last_channel_count
            .store(u32::from(channel_count), Ordering::Relaxed);
        self.paint_count.fetch_add(1, Ordering::Relaxed);
    }

    #[must_use]
    pub fn paint_count(&self) -> u64 {
        self.paint_count.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn last_columns_painted(&self) -> u32 {
        self.last_columns_painted.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn last_frames_per_bucket(&self) -> u32 {
        self.last_frames_per_bucket.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn last_frames_per_pixel(&self) -> f64 {
        f64::from_bits(self.last_frames_per_pixel_bits.load(Ordering::Relaxed))
    }

    #[must_use]
    pub fn last_width_px(&self) -> f32 {
        f32::from_bits(self.last_width_px_bits.load(Ordering::Relaxed))
    }

    #[must_use]
    pub fn last_max_peak(&self) -> f32 {
        f32::from_bits(self.last_max_peak_bits.load(Ordering::Relaxed))
    }

    #[must_use]
    pub fn last_max_rms(&self) -> f32 {
        f32::from_bits(self.last_max_rms_bits.load(Ordering::Relaxed))
    }

    #[must_use]
    pub fn last_channel_count(&self) -> u8 {
        self.last_channel_count.load(Ordering::Relaxed) as u8
    }
}

fn db_to_visual_gain(gain_db: f32) -> f32 {
    if !gain_db.is_finite() {
        return 1.0;
    }
    if gain_db <= -95.5 {
        return 0.0;
    }
    10.0_f32.powf(gain_db / 20.0).clamp(0.0, 4.0)
}

fn fade_multiplier_at_frame(
    rel_frame: u64,
    duration_frames: u64,
    fade_in_frames: u64,
    fade_out_frames: u64,
) -> f32 {
    let mut gain = 1.0_f32;
    if fade_in_frames > 0 && rel_frame < fade_in_frames {
        gain *= (rel_frame as f64 / fade_in_frames as f64).clamp(0.0, 1.0) as f32;
    }
    if fade_out_frames > 0 {
        let fade_out_start = duration_frames.saturating_sub(fade_out_frames);
        if rel_frame >= fade_out_start {
            let remaining = duration_frames.saturating_sub(rel_frame);
            gain *= (remaining as f64 / fade_out_frames as f64).clamp(0.0, 1.0) as f32;
        }
    }
    gain
}

#[derive(Copy, Clone)]
struct WaveformColumnBrush {
    col_x: f32,
    col_w: f32,
    amp_scale: f32,
    peak_color: gpui::Rgba,
    rms_color: gpui::Rgba,
}

fn paint_channel_column(
    window: &mut Window,
    mid_y: f32,
    amp_h: f32,
    bucket: WaveformPeakBucket,
    brush: WaveformColumnBrush,
) -> (f32, f32) {
    let scaled_min = (bucket.min * brush.amp_scale).clamp(-1.0, 1.0);
    let scaled_max = (bucket.max * brush.amp_scale).clamp(-1.0, 1.0);
    let scaled_rms = (bucket.rms * brush.amp_scale).clamp(0.0, 1.0);

    let y_top = mid_y - scaled_max * amp_h;
    let y_bot = mid_y - scaled_min * amp_h;
    let peak_h = (y_bot - y_top).max(1.0);
    window.paint_quad(fill(
        Bounds::new(
            point(px(brush.col_x), px(y_top)),
            size(px(brush.col_w), px(peak_h)),
        ),
        brush.peak_color,
    ));

    if scaled_rms > 0.005 {
        let rms_half = (scaled_rms * amp_h).max(0.5);
        window.paint_quad(fill(
            Bounds::new(
                point(px(brush.col_x), px(mid_y - rms_half)),
                size(px(brush.col_w), px((rms_half * 2.0).max(1.0))),
            ),
            brush.rms_color,
        ));
    }

    (scaled_min.abs().max(scaled_max.abs()), scaled_rms)
}

/// Custom GPU [`Element`] painting a multi-resolution [`WaveformMipmap`] peak + RMS envelope.
///
/// Queries [`WaveformMipmap::select_level`] and [`WaveformMipmap::sample_column_envelope`] directly
/// during [`Element::paint`] so every horizontal pixel column renders in `O(1)` bucket reads across
/// arbitrary zoom scales with zero foreground disk I/O and zero `cx.notify()` churn.
pub struct WaveformMipmapElement {
    id: ElementId,
    waveform: Option<Arc<WaveformMipmap>>,
    source_offset_frames: u64,
    duration_frames: u64,
    fade_in_frames: u64,
    fade_out_frames: u64,
    gain_linear: f32,
    selected: bool,
    column_width_px: f32,
    paint_probe: Option<Arc<WaveformPaintProbe>>,
    style: StyleRefinement,
}

impl WaveformMipmapElement {
    #[must_use]
    pub fn from_clip(id: impl Into<ElementId>, clip: &AudioClipSnapshot) -> Self {
        Self {
            id: id.into(),
            waveform: clip.waveform.clone(),
            source_offset_frames: clip.source_offset_frames,
            duration_frames: clip.duration_frames,
            fade_in_frames: clip.fade_in_frames,
            fade_out_frames: clip.fade_out_frames,
            gain_linear: db_to_visual_gain(clip.gain_db),
            selected: false,
            column_width_px: 1.0,
            paint_probe: None,
            style: StyleRefinement::default(),
        }
        .flex_1()
        .w_full()
    }

    #[must_use]
    pub fn new(
        id: impl Into<ElementId>,
        waveform: Option<Arc<WaveformMipmap>>,
        duration_frames: u64,
    ) -> Self {
        Self {
            id: id.into(),
            waveform,
            source_offset_frames: 0,
            duration_frames,
            fade_in_frames: 0,
            fade_out_frames: 0,
            gain_linear: 1.0,
            selected: false,
            column_width_px: 1.0,
            paint_probe: None,
            style: StyleRefinement::default(),
        }
        .flex_1()
        .w_full()
    }

    #[must_use]
    pub fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    #[must_use]
    pub fn source_offset_frames(mut self, frames: u64) -> Self {
        self.source_offset_frames = frames;
        self
    }

    #[must_use]
    pub fn fade_frames(mut self, fade_in_frames: u64, fade_out_frames: u64) -> Self {
        self.fade_in_frames = fade_in_frames;
        self.fade_out_frames = fade_out_frames;
        self
    }

    #[must_use]
    pub fn gain_db(mut self, gain_db: f32) -> Self {
        self.gain_linear = db_to_visual_gain(gain_db);
        self
    }

    #[must_use]
    pub fn column_width_px(mut self, width_px: f32) -> Self {
        if width_px.is_finite() && width_px >= 1.0 {
            self.column_width_px = width_px;
        }
        self
    }

    #[must_use]
    pub fn paint_probe(mut self, probe: Arc<WaveformPaintProbe>) -> Self {
        self.paint_probe = Some(probe);
        self
    }
}

impl Styled for WaveformMipmapElement {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}

impl IntoElement for WaveformMipmapElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for WaveformMipmapElement {
    type RequestLayoutState = Style;
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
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

    #[allow(clippy::too_many_lines)]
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
        let ox = f32::from(bounds.origin.x);
        let oy = f32::from(bounds.origin.y);
        let w = f32::from(bounds.size.width);
        let h = f32::from(bounds.size.height);

        if w <= 0.5 || h <= 1.0 {
            if let Some(ref probe) = self.paint_probe {
                probe.record_paint(0, 0, 0.0, w.max(0.0), 0.0, 0.0, 0);
            }
            return;
        }

        let theme = StudioTheme::global_or_default(cx);
        let peak_color = if self.selected {
            theme.accent_play
        } else {
            theme.accent_primary
        };
        let rms_color = if self.selected {
            theme.meter_rms_overlay
        } else {
            theme.accent_preview_a
        };

        let Some(ref waveform) = self.waveform else {
            let mid_y = oy + h * 0.5;
            window.paint_quad(fill(
                Bounds::new(point(px(ox), px(mid_y)), size(px(w), px(1.0))),
                theme.border_strong,
            ));
            if let Some(ref probe) = self.paint_probe {
                probe.record_paint(0, 0, 0.0, w, 0.0, 0.0, 0);
            }
            return;
        };

        let effective_frames = self.duration_frames.min(
            waveform
                .total_frames
                .saturating_sub(self.source_offset_frames),
        );
        if waveform.total_frames == 0 || effective_frames == 0 {
            let mid_y = oy + h * 0.5;
            window.paint_quad(fill(
                Bounds::new(point(px(ox), px(mid_y)), size(px(w), px(1.0))),
                theme.border_strong,
            ));
            if let Some(ref probe) = self.paint_probe {
                probe.record_paint(0, 0, 0.0, w, 0.0, 0.0, waveform.channels);
            }
            return;
        }

        let col_step = self.column_width_px.max(1.0).max(w / MAX_WAVEFORM_COLUMNS);
        let num_cols = ((w / col_step).ceil() as usize).max(1);
        let frames_per_pixel = (self.duration_frames as f64 / f64::from(w)).max(1.0);
        let selected_frames_per_bucket = waveform
            .select_level(frames_per_pixel)
            .map_or(0, |lvl| lvl.frames_per_bucket);

        let split_stereo = waveform.channels >= 2 && h >= 18.0;
        if split_stereo {
            let half_h = h * 0.5;
            let mid_l = oy + half_h * 0.5;
            let mid_r = oy + half_h + half_h * 0.5;
            window.paint_quad(fill(
                Bounds::new(point(px(ox), px(oy + half_h)), size(px(w), px(1.0))),
                theme.border_subtle,
            ));
            window.paint_quad(fill(
                Bounds::new(point(px(ox), px(mid_l)), size(px(w), px(1.0))),
                theme.border_subtle,
            ));
            window.paint_quad(fill(
                Bounds::new(point(px(ox), px(mid_r)), size(px(w), px(1.0))),
                theme.border_subtle,
            ));
        } else {
            let mid_y = oy + h * 0.5;
            window.paint_quad(fill(
                Bounds::new(point(px(ox), px(mid_y)), size(px(w), px(1.0))),
                theme.border_subtle,
            ));
        }

        let total_span_f64 = self.duration_frames as f64;
        let mut columns_painted: u32 = 0;
        let mut max_peak: f32 = 0.0;
        let mut max_rms: f32 = 0.0;

        for col_idx in 0..num_cols {
            let col_x = ox + (col_idx as f32) * col_step;
            let col_w = col_step.min((ox + w - col_x).max(0.0));
            if col_w <= 0.0 {
                break;
            }

            let frac0 = (col_idx as f64) / (num_cols as f64);
            let frac1 = ((col_idx + 1) as f64) / (num_cols as f64);
            let rel_start = (frac0 * total_span_f64).floor() as u64;
            let rel_end = ((frac1 * total_span_f64).ceil() as u64)
                .max(rel_start.saturating_add(1))
                .min(self.duration_frames);
            let rel_mid = rel_start.saturating_add((rel_end.saturating_sub(rel_start)) / 2);

            let src_start = self.source_offset_frames.saturating_add(rel_start);
            let src_end = self.source_offset_frames.saturating_add(rel_end);
            let (left_env, right_env) = waveform.sample_column_envelope(src_start, src_end);

            let fade_mul = fade_multiplier_at_frame(
                rel_mid,
                self.duration_frames,
                self.fade_in_frames,
                self.fade_out_frames,
            );
            let amp_scale = (self.gain_linear * fade_mul).clamp(0.0, 4.0);

            let brush = WaveformColumnBrush {
                col_x,
                col_w,
                amp_scale,
                peak_color,
                rms_color,
            };

            if split_stereo {
                let half_h = h * 0.5;
                let amp_h = (half_h * 0.5 - 1.5).max(1.0);
                let mid_l = oy + half_h * 0.5;
                let mid_r = oy + half_h + half_h * 0.5;

                let (pl, rl) = paint_channel_column(window, mid_l, amp_h, left_env, brush);
                let (pr, rr) = paint_channel_column(window, mid_r, amp_h, right_env, brush);
                max_peak = max_peak.max(pl).max(pr);
                max_rms = max_rms.max(rl).max(rr);
            } else {
                let mid_y = oy + h * 0.5;
                let amp_h = (h * 0.5 - 1.5).max(1.0);
                let (p, r) = paint_channel_column(window, mid_y, amp_h, left_env, brush);
                max_peak = max_peak.max(p);
                max_rms = max_rms.max(r);
            }

            columns_painted = columns_painted.saturating_add(1);
        }

        if self.fade_in_frames > 0 && self.duration_frames > 0 {
            let fade_in_w = ((self.fade_in_frames as f64 / total_span_f64) * f64::from(w)) as f32;
            let bar_w = fade_in_w.clamp(2.0, w);
            window.paint_quad(fill(
                Bounds::new(point(px(ox), px(oy)), size(px(bar_w), px(2.0))),
                theme.accent_loop,
            ));
        }

        if self.fade_out_frames > 0 && self.duration_frames > 0 {
            let fade_out_w = ((self.fade_out_frames as f64 / total_span_f64) * f64::from(w)) as f32;
            let bar_w = fade_out_w.clamp(2.0, w);
            window.paint_quad(fill(
                Bounds::new(point(px(ox + w - bar_w), px(oy)), size(px(bar_w), px(2.0))),
                theme.accent_loop,
            ));
        }

        if let Some(ref probe) = self.paint_probe {
            probe.record_paint(
                columns_painted,
                selected_frames_per_bucket,
                frames_per_pixel,
                w,
                max_peak,
                max_rms,
                waveform.channels,
            );
        }
    }
}

fn format_audio_clip_badge(clip: &AudioClipSnapshot) -> String {
    let sr_khz = f64::from(clip.sample_rate) / 1_000.0;
    let ch = clip.waveform.as_ref().map_or(2, |wf| wf.channels);
    let ch_label = if ch <= 1 { "M" } else { "ST" };
    if clip.gain_db.abs() >= 0.05 {
        format!("{ch_label} · {sr_khz:.1}k · {:+.1}dB", clip.gain_db)
    } else {
        format!("{ch_label} · {sr_khz:.1}k")
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_audio_clip_card(
    track_id: &TrackId,
    clip: &AudioClipSnapshot,
    tempo_map: &TempoMap,
    pixels_per_bar: f32,
    is_clip_selected: bool,
    theme: StudioTheme,
    waveform_probe: Option<Arc<WaveformPaintProbe>>,
    shared_clip_cb: Option<&Arc<ClipSelectCallback>>,
) -> impl IntoElement {
    let (left_px, width_px) = audio_clip_horizontal_bounds_px(clip, tempo_map, pixels_per_bar);
    let selector = audio_clip_selector(track_id, &clip.id);
    let wf_selector = waveform_element_selector(track_id, &clip.id);
    let badge_label = format_audio_clip_badge(clip);

    let mut wf_elem =
        WaveformMipmapElement::from_clip(SharedString::from(wf_selector.clone()), clip)
            .selected(is_clip_selected);
    if let Some(probe) = waveform_probe {
        wf_elem = wf_elem.paint_probe(probe);
    }

    let mut card = div()
        .id(SharedString::from(selector.clone()))
        .debug_selector(move || selector.clone())
        .absolute()
        .top(px(4.0))
        .bottom(px(4.0))
        .left(px(left_px))
        .w(px((width_px - 1.0).max(8.0)))
        .rounded(px(4.0))
        .bg(if is_clip_selected {
            theme.panel_active
        } else {
            theme.panel_secondary
        })
        .border_1()
        .border_color(if is_clip_selected {
            theme.accent_play
        } else {
            theme.border_strong
        })
        .cursor(CursorStyle::PointingHand)
        .flex()
        .flex_col()
        .overflow_hidden()
        .child(
            div()
                .h(px(16.0))
                .w_full()
                .px(px(5.0))
                .bg(theme.surface_elevated)
                .border_b_1()
                .border_color(theme.border_subtle)
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(4.0))
                .overflow_hidden()
                .child(
                    div()
                        .text_size(px(10.0))
                        .text_color(theme.text_primary)
                        .child(SharedString::from(clip.name.to_string())),
                )
                .child(
                    div()
                        .text_size(px(9.0))
                        .text_color(theme.accent_play)
                        .child(SharedString::from(badge_label)),
                ),
        )
        .child(
            div()
                .debug_selector(move || wf_selector.clone())
                .flex_1()
                .w_full()
                .flex()
                .overflow_hidden()
                .child(wf_elem),
        );

    if let Some(cb) = shared_clip_cb {
        let cb = Arc::clone(cb);
        let pair = (track_id.clone(), clip.id.clone());
        card = card.on_click(move |_: &ClickEvent, window, cx| {
            cx.stop_propagation();
            cb(&pair, window, cx);
        });
    }

    card
}

/// Zone 2 Audio Track Arrangement Lane rendering bar-positioned [`AudioClipSnapshot`] cards with
/// GPU multi-resolution [`WaveformMipmapElement`]s, drag-and-drop import, and lock-free playhead.
#[derive(IntoElement)]
pub struct AudioClipLane {
    id: ElementId,
    track: Arc<TrackSnapshot>,
    time_signature: TimeSignature,
    bpm: f64,
    ppq: u32,
    total_bars: u64,
    pixels_per_bar: f32,
    selected_clip_id: Option<ClipId>,
    is_track_selected: bool,
    is_playing: bool,
    tempo_map: Option<Arc<TempoMap>>,
    telemetry: Option<Arc<dyn RealtimeTelemetryReader>>,
    playhead_probe: Option<Arc<PlayheadPaintProbe>>,
    waveform_probe: Option<Arc<WaveformPaintProbe>>,
    on_select_clip: Option<ClipSelectCallback>,
    on_select_track: Option<TrackSelectCallback>,
    on_drop_media: Option<MediaDropCallback>,
}

impl AudioClipLane {
    #[must_use]
    pub fn new(
        id: impl Into<ElementId>,
        track: Arc<TrackSnapshot>,
        time_signature: TimeSignature,
        ppq: u32,
        total_bars: u64,
        pixels_per_bar: f32,
    ) -> Self {
        Self {
            id: id.into(),
            track,
            time_signature,
            bpm: 120.0,
            ppq: ppq.max(8),
            total_bars: total_bars.max(1),
            pixels_per_bar: if pixels_per_bar.is_finite() && pixels_per_bar > 0.0 {
                pixels_per_bar
            } else {
                48.0
            },
            selected_clip_id: None,
            is_track_selected: false,
            is_playing: false,
            tempo_map: None,
            telemetry: None,
            playhead_probe: None,
            waveform_probe: None,
            on_select_clip: None,
            on_select_track: None,
            on_drop_media: None,
        }
    }

    #[must_use]
    pub fn bpm(mut self, bpm: f64) -> Self {
        if bpm.is_finite() && bpm > 0.0 {
            self.bpm = bpm;
        }
        self
    }

    #[must_use]
    pub fn is_playing(mut self, is_playing: bool) -> Self {
        self.is_playing = is_playing;
        self
    }

    #[must_use]
    pub fn tempo_map(mut self, tempo_map: Arc<TempoMap>) -> Self {
        self.tempo_map = Some(tempo_map);
        self
    }

    #[must_use]
    pub fn telemetry(mut self, reader: Arc<dyn RealtimeTelemetryReader>) -> Self {
        self.telemetry = Some(reader);
        self
    }

    #[must_use]
    pub fn playhead_probe(mut self, probe: Arc<PlayheadPaintProbe>) -> Self {
        self.playhead_probe = Some(probe);
        self
    }

    #[must_use]
    pub fn waveform_probe(mut self, probe: Arc<WaveformPaintProbe>) -> Self {
        self.waveform_probe = Some(probe);
        self
    }

    #[must_use]
    pub fn selected_clip_id(mut self, clip_id: Option<ClipId>) -> Self {
        self.selected_clip_id = clip_id;
        self
    }

    #[must_use]
    pub fn track_selected(mut self, selected: bool) -> Self {
        self.is_track_selected = selected;
        self
    }

    #[must_use]
    pub fn on_select_clip(
        mut self,
        handler: impl Fn(&(TrackId, ClipId), &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_select_clip = Some(Box::new(handler));
        self
    }

    #[must_use]
    pub fn on_select_track(
        mut self,
        handler: impl Fn(&TrackId, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_select_track = Some(Box::new(handler));
        self
    }

    #[must_use]
    pub fn on_drop_media(
        mut self,
        handler: impl Fn(&TimelineDropEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_drop_media = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for AudioClipLane {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = StudioTheme::global_or_default(cx);
        let ppb = self.pixels_per_bar;
        let total_bars = self.total_bars;
        let ts = self.time_signature;
        let track = self.track;
        let selected_clip = self.selected_clip_id;
        let is_track_selected = self.is_track_selected;
        let shared_clip_cb: Option<Arc<ClipSelectCallback>> = self.on_select_clip.map(Arc::new);

        let fallback_sr = self.telemetry.as_ref().map_or(DEFAULT_SAMPLE_RATE, |t| {
            sanitize_sample_rate(t.sample_rate(), DEFAULT_SAMPLE_RATE)
        });
        let resolved_tempo_map = self.tempo_map.clone().unwrap_or_else(|| {
            Arc::new(build_transport_tempo_map(
                self.bpm,
                ts,
                self.ppq,
                fallback_sr,
            ))
        });

        let lane_grid = canvas(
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
                    let line_color = if bar_idx % 4 == 0 {
                        theme.border_strong
                    } else {
                        theme.border_subtle
                    };
                    window.paint_quad(fill(
                        Bounds::new(point(px(line_x), px(origin_y)), size(px(1.0), px(height))),
                        line_color,
                    ));
                }
            },
        )
        .absolute()
        .top_0()
        .bottom_0()
        .left_0()
        .right_0();

        let lane_selector = format!("timeline-lane-{}", track.id);
        let mut lane = div()
            .id(self.id)
            .debug_selector(move || lane_selector.clone())
            .flex_1()
            .h_full()
            .relative()
            .bg(theme.surface_canvas)
            .overflow_hidden()
            .child(lane_grid);

        if let Some(on_track) = self.on_select_track {
            let track_id_for_lane = track.id.clone();
            lane = lane.on_click(move |_: &ClickEvent, window, cx| {
                on_track(&track_id_for_lane, window, cx);
            });
        }

        if let Some(on_drop_media) = self.on_drop_media {
            let track_id_for_drop = track.id.clone();
            lane = lane.on_drop(move |external: &ExternalPaths, window, cx| {
                let supported = filter_supported_media_paths(external.paths());
                if !supported.is_empty() {
                    let evt = TimelineDropEvent {
                        paths: supported,
                        target_track_id: Some(track_id_for_drop.clone()),
                        place_at_tick: Tick::ZERO,
                    };
                    on_drop_media(&evt, window, cx);
                }
            });
        }

        if track.kind == TrackKind::Audio && !track.audio_clips.is_empty() {
            for clip in track.audio_clips.iter() {
                let is_clip_selected =
                    is_track_selected && selected_clip.as_ref().is_some_and(|sel| sel == &clip.id);
                let card = render_audio_clip_card(
                    &track.id,
                    clip,
                    &resolved_tempo_map,
                    ppb,
                    is_clip_selected,
                    theme,
                    self.waveform_probe.clone(),
                    shared_clip_cb.as_ref(),
                );
                lane = lane.child(card);
            }
        } else {
            let hint = match &track.rack_file {
                Some(rack) => format!("Drop WAV / FLAC / MP3 · {rack}"),
                None => "Drop WAV / FLAC / MP3".to_owned(),
            };
            lane = lane.child(
                div().h_full().px(px(8.0)).flex().items_center().child(
                    div()
                        .px(px(8.0))
                        .py(px(4.0))
                        .rounded(px(4.0))
                        .bg(theme.panel_primary)
                        .border_1()
                        .border_color(theme.border_subtle)
                        .text_size(px(11.0))
                        .text_color(theme.text_secondary)
                        .child(SharedString::from(hint)),
                ),
            );
        }

        if let Some(telemetry) = self.telemetry {
            let ticks_per_bar = ts.ticks_per_bar(self.ppq);
            let mut overlay =
                TimelinePlayheadOverlay::new(telemetry, self.bpm, ticks_per_bar, self.ppq, ppb)
                    .with_id(SharedString::from(format!(
                        "timeline-playhead-{}",
                        track.id
                    )))
                    .time_signature(ts)
                    .is_playing(self.is_playing);
            if let Some(tm) = self.tempo_map {
                overlay = overlay.tempo_map(tm);
            }
            if let Some(probe) = self.playhead_probe {
                overlay = overlay.paint_probe(probe);
            }
            lane = lane.child(overlay);
        }

        lane
    }
}
