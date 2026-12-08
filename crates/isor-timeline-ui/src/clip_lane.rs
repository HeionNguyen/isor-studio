use std::sync::Arc;

use gpui::prelude::*;
use gpui::{
    App, Bounds, ClickEvent, CursorStyle, Element, ElementId, ExternalPaths, GlobalElementId,
    InspectorElementId, LayoutId, Pixels, SharedString, Style, StyleRefinement, Styled, Window,
    canvas, div, fill, point, px, size,
};
use isor_core::{ClipId, DEFAULT_SAMPLE_RATE, TempoMap, Tick, TimeSignature, TrackId};
use isor_protocol::{
    CompiledMidiClip, RealtimeTelemetryReader, ScoreClipMode, TrackKind, TrackSnapshot,
};
use isor_ui_kit::StudioTheme;

use crate::transport_clock::{
    PlayheadPaintProbe, build_transport_tempo_map, playhead_x_px, sanitize_sample_rate,
};
use crate::waveform::{
    ClipSelectCallback, MediaDropCallback, TimelineDropEvent, TrackSelectCallback,
    WaveformPaintProbe, filter_supported_media_paths, render_audio_clip_card,
};

/// Computes `(left_px, width_px)` for a [`CompiledMidiClip`] relative to bar `1`.
#[must_use]
pub fn clip_horizontal_bounds_px(clip: &CompiledMidiClip, pixels_per_bar: f32) -> (f32, f32) {
    let ppb = if pixels_per_bar.is_finite() && pixels_per_bar > 0.0 {
        f64::from(pixels_per_bar)
    } else {
        48.0
    };
    let left_px = (f64::from(clip.bar_start.saturating_sub(1)) * ppb) as f32;
    let width_px = ((f64::from(clip.length_bars.max(1)) * ppb) as f32).max(4.0);
    (left_px, width_px)
}

/// Formats the deterministic `debug_selector` for a MIDI clip block on a track arrangement lane.
#[must_use]
pub fn midi_clip_selector(track_id: &TrackId, clip_id: &ClipId) -> String {
    format!("timeline-clip-{track_id}-{clip_id}")
}

/// Lock-free custom [`Element`] painting the vertical playhead line over Zone 2 arrangement lanes.
///
/// Polls `playhead_samples()`, `sample_rate()`, and `is_rt_playing()` directly during
/// [`Element::paint`], requesting a next animation frame strictly while active (`is_playing || is_rt_playing()`)
/// and never emitting GPUI `cx.notify()` entity notifications (`AGENTS.md` §3.2).
pub struct TimelinePlayheadOverlay {
    id: ElementId,
    telemetry: Arc<dyn RealtimeTelemetryReader>,
    bpm: f64,
    ticks_per_bar: u64,
    ppq: u32,
    pixels_per_bar: f32,
    time_signature: Option<TimeSignature>,
    tempo_map: Option<Arc<TempoMap>>,
    is_playing: bool,
    paint_probe: Option<Arc<PlayheadPaintProbe>>,
    style: StyleRefinement,
}

impl TimelinePlayheadOverlay {
    #[must_use]
    pub fn new(
        telemetry: Arc<dyn RealtimeTelemetryReader>,
        bpm: f64,
        ticks_per_bar: u64,
        ppq: u32,
        pixels_per_bar: f32,
    ) -> Self {
        Self {
            id: ElementId::Name(SharedString::from("timeline-playhead-overlay")),
            telemetry,
            bpm,
            ticks_per_bar: ticks_per_bar.max(1),
            ppq: ppq.max(8),
            pixels_per_bar,
            time_signature: None,
            tempo_map: None,
            is_playing: false,
            paint_probe: None,
            style: StyleRefinement::default(),
        }
        .absolute()
        .top_0()
        .bottom_0()
        .left_0()
        .right_0()
    }

    #[must_use]
    pub fn with_id(mut self, id: impl Into<ElementId>) -> Self {
        self.id = id.into();
        self
    }

    #[must_use]
    pub fn time_signature(mut self, time_signature: TimeSignature) -> Self {
        self.time_signature = Some(time_signature);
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
    pub fn paint_probe(mut self, probe: Arc<PlayheadPaintProbe>) -> Self {
        self.paint_probe = Some(probe);
        self
    }

    fn compute_offset_px(&self, samples: u64, sr: u32) -> f32 {
        if let Some(ref tm) = self.tempo_map {
            return playhead_x_px(samples, sr, tm, self.pixels_per_bar);
        }
        if let Some(ts) = self.time_signature {
            let tm = build_transport_tempo_map(self.bpm, ts, self.ppq, sr);
            return playhead_x_px(samples, sr, &tm, self.pixels_per_bar);
        }
        let safe_bpm = if self.bpm.is_finite() && self.bpm > 0.0 {
            self.bpm
        } else {
            120.0
        };
        let ppb = if self.pixels_per_bar.is_finite() && self.pixels_per_bar > 0.0 {
            self.pixels_per_bar
        } else {
            48.0
        };
        let seconds = (samples as f64) / f64::from(sr);
        let ticks = (seconds * (safe_bpm / 60.0) * f64::from(self.ppq)).max(0.0);
        let bars_elapsed = (ticks / (self.ticks_per_bar as f64)) as f32;
        bars_elapsed * ppb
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
        let sr = sanitize_sample_rate(self.telemetry.sample_rate(), DEFAULT_SAMPLE_RATE);
        let active = self.is_playing || self.telemetry.is_rt_playing();
        if active {
            window.request_animation_frame();
        }

        let offset_px = self.compute_offset_px(samples, sr);
        let w = f32::from(bounds.size.width);
        let h = f32::from(bounds.size.height);
        let visible = offset_px >= 0.0 && offset_px <= w && h > 0.0;
        if let Some(ref probe) = self.paint_probe {
            probe.record_paint(samples, sr, offset_px, active, visible);
        }
        if !visible {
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

/// Zone 2 Track Arrangement Lane rendering bar-positioned [`CompiledMidiClip`] cards,
/// loop boundary tick marks, groove badges, mini pitch-contour note bars, and playhead overlay.
#[derive(IntoElement)]
pub struct MidiClipLane {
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

impl MidiClipLane {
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
    pub fn telemetry(mut self, reader: Arc<dyn RealtimeTelemetryReader>) -> Self {
        self.telemetry = Some(reader);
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

fn clip_mode_badge(mode: ScoreClipMode) -> &'static str {
    match mode {
        ScoreClipMode::Grid => "GRID",
        ScoreClipMode::Voicing => "VOIC",
        ScoreClipMode::Notes => "NOTE",
    }
}

impl RenderOnce for MidiClipLane {
    #[allow(clippy::too_many_lines)]
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = StudioTheme::global_or_default(cx);
        let ppb = self.pixels_per_bar;
        let total_bars = self.total_bars;
        let ts = self.time_signature;
        let track = self.track;
        let selected_clip = self.selected_clip_id;
        let is_track_selected = self.is_track_selected;
        let shared_clip_cb: Option<Arc<ClipSelectCallback>> = self.on_select_clip.map(Arc::new);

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

        if track.kind == TrackKind::Midi && !track.clips.is_empty() {
            for clip in track.clips.iter() {
                let (left_px, width_px) = clip_horizontal_bounds_px(clip, ppb);
                let is_clip_selected =
                    is_track_selected && selected_clip.as_ref().is_some_and(|sel| sel == &clip.id);
                let selector = midi_clip_selector(&track.id, &clip.id);
                let badge_label = match (&clip.groove, clip.loop_bars) {
                    (Some(groove), Some(lb)) => format!("{groove} · ↻{lb}b"),
                    (Some(groove), None) => groove.to_string(),
                    (None, Some(lb)) => format!("{} · ↻{lb}b", clip_mode_badge(clip.mode)),
                    (None, None) => clip_mode_badge(clip.mode).to_owned(),
                };

                let clip_for_canvas = Arc::clone(clip);
                let contour_canvas = canvas(
                    move |bounds, _, _| bounds,
                    move |bounds, _, window, cx| {
                        let theme = StudioTheme::global_or_default(cx);
                        let ox = f32::from(bounds.origin.x);
                        let oy = f32::from(bounds.origin.y);
                        let cw = f32::from(bounds.size.width);
                        let ch = f32::from(bounds.size.height);
                        if cw <= 1.0 || ch <= 1.0 {
                            return;
                        }

                        // Loop boundary tick marks (`clip.loop_bars`).
                        if let Some(lb) = clip_for_canvas.loop_bars
                            && lb > 0
                            && lb < clip_for_canvas.length_bars
                        {
                            let mut loop_bar = lb;
                            while loop_bar < clip_for_canvas.length_bars {
                                let frac = (loop_bar as f32) / (clip_for_canvas.length_bars as f32);
                                let lx = ox + frac * cw;
                                window.paint_quad(fill(
                                    Bounds::new(point(px(lx), px(oy)), size(px(1.0), px(ch))),
                                    theme.accent_loop,
                                ));
                                loop_bar = loop_bar.saturating_add(lb);
                            }
                        }

                        // Mini pitch-contour note bars.
                        let clip_ticks = clip_for_canvas.clip_duration_ticks(ts).max(1) as f32;
                        if let Some((min_p, max_p)) = clip_for_canvas.pitch_range() {
                            let min_midi = f32::from(min_p.midi());
                            let span_midi = f32::from(max_p.midi().saturating_sub(min_p.midi()));
                            let bar_h = (ch / (span_midi + 3.0)).clamp(2.0, 5.0);
                            let usable_h = (ch - bar_h - 2.0).max(0.0);

                            for note in clip_for_canvas.notes.iter() {
                                let nx = ox + (note.start_tick.as_u64() as f32 / clip_ticks) * cw;
                                if nx >= ox + cw {
                                    continue;
                                }
                                let nw = ((note.duration_ticks as f32 / clip_ticks) * cw)
                                    .max(2.0)
                                    .min((ox + cw - nx).max(1.0));
                                let norm_y = if span_midi < 0.5 {
                                    0.5
                                } else {
                                    (f32::from(note.pitch.midi()) - min_midi) / span_midi
                                };
                                let ny = oy + 1.0 + (1.0 - norm_y) * usable_h;
                                window.paint_quad(fill(
                                    Bounds::new(point(px(nx), px(ny)), size(px(nw), px(bar_h))),
                                    if is_clip_selected {
                                        theme.accent_play
                                    } else {
                                        theme.accent_primary
                                    },
                                ));
                            }
                        }
                    },
                )
                .flex_1()
                .w_full();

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
                        theme.accent_primary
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
                                    .text_color(theme.accent_loop)
                                    .child(SharedString::from(badge_label)),
                            ),
                    )
                    .child(contour_canvas);

                if let Some(ref cb) = shared_clip_cb {
                    let cb = Arc::clone(cb);
                    let pair = (track.id.clone(), clip.id.clone());
                    card = card.on_click(move |_: &ClickEvent, window, cx| {
                        cx.stop_propagation();
                        cb(&pair, window, cx);
                    });
                }

                lane = lane.child(card);
            }
        } else if track.kind == TrackKind::Audio && !track.audio_clips.is_empty() {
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
            let summary = match (track.kind, &track.score_file, &track.rack_file) {
                (TrackKind::Audio, _, Some(rack)) => format!("Drop WAV / FLAC / MP3 · {rack}"),
                (TrackKind::Audio, _, None) => "Drop WAV / FLAC / MP3".to_owned(),
                (_, Some(score), Some(rack)) => format!("{score} · {rack}"),
                (_, Some(score), None) => score.to_string(),
                (_, None, Some(rack)) => rack.to_string(),
                (_, None, None) => "Empty lane".to_owned(),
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
                        .child(SharedString::from(summary)),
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
