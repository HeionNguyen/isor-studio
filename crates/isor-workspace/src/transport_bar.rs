use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, Ordering};

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Bounds, ClickEvent, Context, Element, ElementId, GlobalElementId,
    InspectorElementId, LayoutId, Pixels, Rgba, SharedString, Style, StyleRefinement, Styled,
    Window, div, fill, point, px, size,
};
use isor_core::{
    DEFAULT_BPM, DEFAULT_SAMPLE_RATE, MAX_BPM, MIN_BPM, PitchClass, ScaleMode, TempoMap,
    TimeSignature,
};
use isor_protocol::{AbSlot, MasterTelemetryMeterView, ProjectCommand, RealtimeTelemetryReader};
use isor_timeline_ui::{format_dual_playhead_clock, project_playhead, sanitize_sample_rate};
use isor_ui_kit::{
    MeterOrientation, PeakMeter, StudioButton, StudioButtonSize, StudioButtonVariant, StudioTheme,
};

use crate::actions::{Redo, ToggleCrewDock, ToggleSampleBrowser, Undo};
use crate::export_dialog::TOP_EXPORT_BTN_SELECTOR;
use crate::sample_browser::TOP_SAMPLES_BTN_SELECTOR;
use crate::shell::IsorWorkspace;
use crate::state::{TOP_BAR_HEIGHT_PX, scale_mode_label};

/// Canonical studio time signatures cycled by the Zone 1 meter control.
pub const TIME_SIGNATURE_PRESETS: [(u8, u8); 4] = [(4, 4), (3, 4), (6, 8), (5, 4)];

/// Default 120Hz animation-frame wake window (`16` frames `~133 ms`) armed on live MIDI input
/// so Zone 1/2 telemetry elements paint smoothly across async background dispatch, CoreAudio
/// buffer latency, and synth ADSR release decay while transport is stopped, then settle to `0` FPS.
pub const DEFAULT_MIDI_WAKE_FRAMES: u32 = 16;

/// Canonical scale mode cycle order for the Zone 1 Scale Mode selector.
pub const SCALE_MODE_CYCLE: [ScaleMode; 13] = [
    ScaleMode::Ionian,
    ScaleMode::Aeolian,
    ScaleMode::Dorian,
    ScaleMode::Mixolydian,
    ScaleMode::MinorPentatonic,
    ScaleMode::MajorPentatonic,
    ScaleMode::Phrygian,
    ScaleMode::Lydian,
    ScaleMode::HarmonicMinor,
    ScaleMode::MelodicMinor,
    ScaleMode::Blues,
    ScaleMode::Locrian,
    ScaleMode::Chromatic,
];

/// Clamps an arbitrary BPM float strictly into `1.0..=999.0` (`MIN_BPM..=MAX_BPM`).
#[must_use]
pub fn clamp_transport_bpm(raw_bpm: f64) -> f64 {
    if raw_bpm.is_finite() {
        raw_bpm.clamp(MIN_BPM, MAX_BPM)
    } else {
        DEFAULT_BPM
    }
}

/// Steps transport BPM by `delta_bpm`, clamping strictly into `1.0..=999.0`.
#[must_use]
pub fn step_transport_bpm(current_bpm: f64, delta_bpm: f64) -> f64 {
    let base = clamp_transport_bpm(current_bpm);
    let delta = if delta_bpm.is_finite() {
        delta_bpm
    } else {
        0.0
    };
    clamp_transport_bpm(base + delta)
}

/// Cycles to the next studio [`TimeSignature`] preset (`4/4 -> 3/4 -> 6/8 -> 5/4 -> 4/4`).
#[must_use]
pub fn cycle_time_signature(current: TimeSignature) -> TimeSignature {
    let current_pair = (current.numerator(), current.denominator());
    let next_idx = TIME_SIGNATURE_PRESETS
        .iter()
        .position(|&pair| pair == current_pair)
        .map_or(0, |idx| (idx + 1) % TIME_SIGNATURE_PRESETS.len());
    let (num, den) = TIME_SIGNATURE_PRESETS[next_idx];
    TimeSignature::new(num, den).unwrap_or(TimeSignature::COMMON_4_4)
}

/// Cycles [`PitchClass`] chromatically (`C -> C# -> ... -> B -> C`).
#[must_use]
pub const fn cycle_scale_root(current: PitchClass) -> PitchClass {
    current.transpose(1)
}

/// Cycles [`ScaleMode`] across [`SCALE_MODE_CYCLE`].
#[must_use]
pub fn cycle_scale_mode(current: ScaleMode) -> ScaleMode {
    let next_idx = SCALE_MODE_CYCLE
        .iter()
        .position(|&mode| mode == current)
        .map_or(0, |idx| (idx + 1) % SCALE_MODE_CYCLE.len());
    SCALE_MODE_CYCLE[next_idx]
}

/// Formats RT audio callback DSP load permille (`0..=1000+`) as a percentage string (e.g. `"12.5%"`).
#[must_use]
pub fn format_rt_cpu_percent(permille: u16) -> String {
    let whole = permille / 10;
    let tenths = permille % 10;
    format!("{whole}.{tenths}%")
}

/// Lock-free atomic state recording the latest values polled inside Zone 1 custom [`Element::paint`] passes.
///
/// Designed for zero-allocation 120Hz paint passes and deterministic `#[gpui::test]` verification.
#[derive(Debug, Default)]
pub struct Zone1TelemetryPaintState {
    clock_paint_count: AtomicU64,
    last_playhead_samples: AtomicU64,
    last_sample_rate: AtomicU32,
    last_clock_requested_frame: AtomicBool,

    midi_paint_count: AtomicU64,
    last_midi_active: AtomicBool,
    last_midi_event_count: AtomicU64,
    last_midi_requested_frame: AtomicBool,
    midi_wake_frames: AtomicU32,
    wake_callback_pending: AtomicBool,
    input_wake_schedule_count: AtomicU64,

    cpu_paint_count: AtomicU64,
    last_rt_cpu_permille: AtomicU16,
    last_xrun_count: AtomicU32,
    last_master_peak_l_bits: AtomicU32,
    last_master_peak_r_bits: AtomicU32,
    last_cpu_requested_frame: AtomicBool,
}

impl Zone1TelemetryPaintState {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            clock_paint_count: AtomicU64::new(0),
            last_playhead_samples: AtomicU64::new(0),
            last_sample_rate: AtomicU32::new(DEFAULT_SAMPLE_RATE),
            last_clock_requested_frame: AtomicBool::new(false),
            midi_paint_count: AtomicU64::new(0),
            last_midi_active: AtomicBool::new(false),
            last_midi_event_count: AtomicU64::new(0),
            last_midi_requested_frame: AtomicBool::new(false),
            midi_wake_frames: AtomicU32::new(0),
            wake_callback_pending: AtomicBool::new(false),
            input_wake_schedule_count: AtomicU64::new(0),
            cpu_paint_count: AtomicU64::new(0),
            last_rt_cpu_permille: AtomicU16::new(0),
            last_xrun_count: AtomicU32::new(0),
            last_master_peak_l_bits: AtomicU32::new(0),
            last_master_peak_r_bits: AtomicU32::new(0),
            last_cpu_requested_frame: AtomicBool::new(false),
        }
    }

    pub fn record_clock_paint(&self, samples: u64, sample_rate: u32, requested_frame: bool) {
        self.last_playhead_samples.store(samples, Ordering::Relaxed);
        self.last_sample_rate.store(sample_rate, Ordering::Relaxed);
        self.last_clock_requested_frame
            .store(requested_frame, Ordering::Relaxed);
        self.clock_paint_count.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_midi_paint(&self, active: bool, event_count: u64, requested_frame: bool) {
        self.wake_callback_pending.store(false, Ordering::Release);
        self.last_midi_active.store(active, Ordering::Relaxed);
        self.last_midi_event_count
            .store(event_count, Ordering::Relaxed);
        self.last_midi_requested_frame
            .store(requested_frame, Ordering::Relaxed);
        self.midi_paint_count.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_cpu_and_master_paint(
        &self,
        permille: u16,
        xrun_count: u32,
        peak_l: f32,
        peak_r: f32,
        requested_frame: bool,
    ) {
        self.last_rt_cpu_permille.store(permille, Ordering::Relaxed);
        self.last_xrun_count.store(xrun_count, Ordering::Relaxed);
        self.last_master_peak_l_bits
            .store(peak_l.to_bits(), Ordering::Relaxed);
        self.last_master_peak_r_bits
            .store(peak_r.to_bits(), Ordering::Relaxed);
        self.last_cpu_requested_frame
            .store(requested_frame, Ordering::Relaxed);
        self.cpu_paint_count.fetch_add(1, Ordering::Relaxed);
    }

    #[must_use]
    pub fn clock_paint_count(&self) -> u64 {
        self.clock_paint_count.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn last_playhead_samples(&self) -> u64 {
        self.last_playhead_samples.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn last_sample_rate(&self) -> u32 {
        self.last_sample_rate.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn last_clock_requested_frame(&self) -> bool {
        self.last_clock_requested_frame.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn last_formatted_clocks(&self, tempo_map: &TempoMap) -> (String, String) {
        format_dual_playhead_clock(
            self.last_playhead_samples(),
            self.last_sample_rate(),
            tempo_map,
        )
    }

    #[must_use]
    pub fn midi_paint_count(&self) -> u64 {
        self.midi_paint_count.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn last_midi_active(&self) -> bool {
        self.last_midi_active.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn last_midi_event_count(&self) -> u64 {
        self.last_midi_event_count.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn last_midi_requested_frame(&self) -> bool {
        self.last_midi_requested_frame.load(Ordering::Relaxed)
    }

    /// Extends or arms the post-MIDI animation-frame wake countdown to at least `frames`.
    pub fn kick_midi_wake(&self, frames: u32) {
        self.midi_wake_frames.fetch_max(frames, Ordering::AcqRel);
    }

    /// Remaining post-MIDI animation frames before `MidiInLedElement` returns to `0` idle FPS.
    #[must_use]
    pub fn midi_wake_frames_remaining(&self) -> u32 {
        self.midi_wake_frames.load(Ordering::Acquire)
    }

    /// Atomically consumes one wake frame if `midi_wake_frames > 0`, returning `true` when consumed.
    pub fn consume_midi_wake_frame(&self) -> bool {
        let mut current = self.midi_wake_frames.load(Ordering::Acquire);
        while let Some(next) = current.checked_sub(1) {
            match self.midi_wake_frames.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(observed) => current = observed,
            }
        }
        false
    }

    /// Monotonic count of next-frame animation wakeups scheduled from live MIDI input/flush handlers.
    #[must_use]
    pub fn input_wake_schedule_count(&self) -> u64 {
        self.input_wake_schedule_count.load(Ordering::Acquire)
    }

    /// Schedules a coalesced next-frame redraw on `window` from a `DrawPhase::None` event handler
    /// without emitting `cx.notify()`.
    ///
    /// In `gpui = "0.2.2"`, `Window::request_animation_frame()` calls `Window::current_view()`,
    /// which panics outside `request_layout`/`prepaint`/`paint`. Scheduling `window.refresh()` via
    /// `window.on_next_frame(...)` wakes the very next macOS `CVDisplayLink` VSync (`window.rs:1026`),
    /// after which `MidiInLedElement::paint` sustains 120Hz frames via `window.request_animation_frame()`.
    pub fn schedule_next_frame_wake(self: &Arc<Self>, window: &Window) {
        self.input_wake_schedule_count
            .fetch_add(1, Ordering::AcqRel);
        if !self.wake_callback_pending.swap(true, Ordering::AcqRel) {
            let state = Arc::clone(self);
            window.on_next_frame(move |window, _cx| {
                state.wake_callback_pending.store(false, Ordering::Release);
                window.refresh();
            });
        }
    }

    #[must_use]
    pub fn cpu_paint_count(&self) -> u64 {
        self.cpu_paint_count.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn last_rt_cpu_permille(&self) -> u16 {
        self.last_rt_cpu_permille.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn last_formatted_cpu_percent(&self) -> String {
        format_rt_cpu_percent(self.last_rt_cpu_permille())
    }

    #[must_use]
    pub fn last_xrun_count(&self) -> u32 {
        self.last_xrun_count.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn last_master_peaks(&self) -> (f32, f32) {
        (
            f32::from_bits(self.last_master_peak_l_bits.load(Ordering::Relaxed)),
            f32::from_bits(self.last_master_peak_r_bits.load(Ordering::Relaxed)),
        )
    }

    #[must_use]
    pub fn last_cpu_requested_frame(&self) -> bool {
        self.last_cpu_requested_frame.load(Ordering::Relaxed)
    }
}

/// Zero-allocation stack ASCII buffer for 120Hz LCD readout painting.
struct AsciiStackBuf<const N: usize> {
    bytes: [u8; N],
    len: usize,
}

impl<const N: usize> AsciiStackBuf<N> {
    const fn new() -> Self {
        Self {
            bytes: [0; N],
            len: 0,
        }
    }

    fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

impl<const N: usize> core::fmt::Write for AsciiStackBuf<N> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        for &b in s.as_bytes() {
            if self.len < N {
                self.bytes[self.len] = b;
                self.len += 1;
            }
        }
        Ok(())
    }
}

/// Compact 5x7 studio LCD bitmap glyph table for zero-allocation quad text painting.
const fn lcd_glyph_5x7(ch: u8) -> [u8; 7] {
    match ch {
        b'0' => [
            0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110,
        ],
        b'1' => [
            0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
        ],
        b'2' => [
            0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111,
        ],
        b'3' => [
            0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110,
        ],
        b'4' => [
            0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010,
        ],
        b'5' => [
            0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110,
        ],
        b'6' => [
            0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110,
        ],
        b'7' => [
            0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000,
        ],
        b'8' => [
            0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110,
        ],
        b'9' => [
            0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100,
        ],
        b'.' => [
            0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00110, 0b00110,
        ],
        b':' => [
            0b00000, 0b00110, 0b00110, 0b00000, 0b00110, 0b00110, 0b00000,
        ],
        b'%' => [
            0b11001, 0b11010, 0b00100, 0b01000, 0b10110, 0b00110, 0b00000,
        ],
        _ => [0; 7],
    }
}

fn paint_lcd_ascii(
    window: &mut Window,
    text: &[u8],
    start_x: f32,
    start_y: f32,
    max_x: f32,
    cell_px: f32,
    color: Rgba,
) -> f32 {
    let mut cursor_x = start_x;
    for &ch in text {
        let adv = if ch == b'.' || ch == b':' {
            cell_px * 3.5
        } else if ch == b' ' {
            cell_px * 4.0
        } else {
            cell_px * 6.0
        };
        if cursor_x + adv > max_x {
            break;
        }
        if ch != b' ' {
            let rows = lcd_glyph_5x7(ch);
            for (row_idx, &bits) in rows.iter().enumerate() {
                if bits == 0 {
                    continue;
                }
                let mut col = 0_u8;
                while col < 5 {
                    let mask = 1_u8 << (4 - col);
                    if (bits & mask) != 0 {
                        let run_start = col;
                        col += 1;
                        while col < 5 && (bits & (1_u8 << (4 - col))) != 0 {
                            col += 1;
                        }
                        let run_len = f32::from(col - run_start);
                        let qx = cursor_x + f32::from(run_start) * cell_px;
                        let qy = start_y + (row_idx as f32) * cell_px;
                        window.paint_quad(fill(
                            Bounds::new(
                                point(px(qx), px(qy)),
                                size(px(run_len * cell_px), px(cell_px)),
                            ),
                            color,
                        ));
                    } else {
                        col += 1;
                    }
                }
            }
        }
        cursor_x += adv;
    }
    cursor_x
}

/// Lock-free 120Hz Dual Playhead Clock (`Bar.Beat.Tick` primary + `mm:ss.ms` secondary).
///
/// Polls `playhead_samples()`, `sample_rate()`, and `is_rt_playing()` strictly inside [`Element::paint`].
pub struct DualPlayheadClockElement {
    telemetry: Arc<dyn RealtimeTelemetryReader>,
    tempo_map: Arc<TempoMap>,
    snapshot_is_playing: bool,
    paint_state: Arc<Zone1TelemetryPaintState>,
    style: StyleRefinement,
}

impl DualPlayheadClockElement {
    #[must_use]
    pub fn new(
        telemetry: Arc<dyn RealtimeTelemetryReader>,
        tempo_map: Arc<TempoMap>,
        snapshot_is_playing: bool,
        paint_state: Arc<Zone1TelemetryPaintState>,
    ) -> Self {
        Self {
            telemetry,
            tempo_map,
            snapshot_is_playing,
            paint_state,
            style: StyleRefinement::default(),
        }
        .w(px(136.0))
        .h(px(24.0))
    }
}

impl Styled for DualPlayheadClockElement {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}

impl IntoElement for DualPlayheadClockElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for DualPlayheadClockElement {
    type RequestLayoutState = Style;
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        Some(ElementId::Name(SharedString::from(
            "transport-dual-clock-el",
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
        let sr = sanitize_sample_rate(self.telemetry.sample_rate(), self.tempo_map.sample_rate());
        let active = self.snapshot_is_playing || self.telemetry.is_rt_playing();
        if active {
            window.request_animation_frame();
        }
        self.paint_state.record_clock_paint(samples, sr, active);

        let w = f32::from(bounds.size.width);
        let h = f32::from(bounds.size.height);
        if w <= 2.0 || h <= 2.0 {
            return;
        }

        let theme = StudioTheme::global_or_default(cx);
        window.paint_quad(fill(bounds, theme.surface_input));

        let proj = project_playhead(samples, sr, &self.tempo_map, 48.0);
        let mut bbt_buf = AsciiStackBuf::<16>::new();
        let _ = write!(
            &mut bbt_buf,
            "{:03}.{}.{:03}",
            proj.bar_beat.bar, proj.bar_beat.beat, proj.bar_beat.tick
        );

        let ms = proj.elapsed_ms % 1_000;
        let total_secs = proj.elapsed_ms / 1_000;
        let secs = total_secs % 60;
        let mins = total_secs / 60;
        let mut wall_buf = AsciiStackBuf::<16>::new();
        let _ = write!(&mut wall_buf, "{mins:02}:{secs:02}.{ms:03}");

        let ox = f32::from(bounds.origin.x);
        let oy = f32::from(bounds.origin.y);
        let max_x = ox + w - 4.0;
        let glyph_y = oy + ((h - 9.8) * 0.5).max(1.0);

        let after_bbt = paint_lcd_ascii(
            window,
            bbt_buf.as_bytes(),
            ox + 5.0,
            glyph_y,
            max_x,
            1.35,
            if active {
                theme.accent_play
            } else {
                theme.accent_primary
            },
        );
        let sep_x = after_bbt + 3.0;
        if sep_x + 1.0 < max_x {
            window.paint_quad(fill(
                Bounds::new(
                    point(px(sep_x), px(oy + 4.0)),
                    size(px(1.0), px((h - 8.0).max(2.0))),
                ),
                theme.border_subtle,
            ));
            let _ = paint_lcd_ascii(
                window,
                wall_buf.as_bytes(),
                sep_x + 4.0,
                glyph_y + 0.5,
                max_x,
                1.15,
                theme.text_secondary,
            );
        }
    }
}

/// Lock-free 120Hz `MIDI In` activity LED indicator.
///
/// Polls `midi_in_active()` and `midi_in_event_count()` strictly inside [`Element::paint`].
pub struct MidiInLedElement {
    telemetry: Arc<dyn RealtimeTelemetryReader>,
    paint_state: Arc<Zone1TelemetryPaintState>,
    style: StyleRefinement,
}

impl MidiInLedElement {
    #[must_use]
    pub fn new(
        telemetry: Arc<dyn RealtimeTelemetryReader>,
        paint_state: Arc<Zone1TelemetryPaintState>,
    ) -> Self {
        Self {
            telemetry,
            paint_state,
            style: StyleRefinement::default(),
        }
        .w(px(12.0))
        .h(px(12.0))
    }
}

impl Styled for MidiInLedElement {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}

impl IntoElement for MidiInLedElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for MidiInLedElement {
    type RequestLayoutState = Style;
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        Some(ElementId::Name(SharedString::from(
            "transport-midi-in-led-el",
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
        let active = self.telemetry.midi_in_active();
        let event_count = self.telemetry.midi_in_event_count();
        let request_frame = active || self.paint_state.consume_midi_wake_frame();
        if request_frame {
            window.request_animation_frame();
        }
        self.paint_state
            .record_midi_paint(active, event_count, request_frame);

        let w = f32::from(bounds.size.width);
        let h = f32::from(bounds.size.height);
        if w <= 1.0 || h <= 1.0 {
            return;
        }

        let theme = StudioTheme::global_or_default(cx);
        window.paint_quad(fill(bounds, theme.meter_trough));

        let core_color = if active {
            theme.accent_play
        } else if event_count > 0 {
            let mut seen = theme.accent_loop;
            seen.a = 0.45;
            seen
        } else {
            theme.border_subtle
        };

        let inset = 2.0_f32;
        let inner_w = (w - inset * 2.0).max(2.0);
        let inner_h = (h - inset * 2.0).max(2.0);
        window.paint_quad(fill(
            Bounds::new(
                point(
                    px(f32::from(bounds.origin.x) + inset),
                    px(f32::from(bounds.origin.y) + inset),
                ),
                size(px(inner_w), px(inner_h)),
            ),
            core_color,
        ));
    }
}

/// Lock-free 120Hz `RT CPU %` LCD readout.
///
/// Polls `rt_cpu_load_permille()`, `xrun_count()`, and `master_meter()` strictly inside [`Element::paint`].
pub struct RtCpuReadoutElement {
    telemetry: Arc<dyn RealtimeTelemetryReader>,
    snapshot_is_playing: bool,
    paint_state: Arc<Zone1TelemetryPaintState>,
    style: StyleRefinement,
}

impl RtCpuReadoutElement {
    #[must_use]
    pub fn new(
        telemetry: Arc<dyn RealtimeTelemetryReader>,
        snapshot_is_playing: bool,
        paint_state: Arc<Zone1TelemetryPaintState>,
    ) -> Self {
        Self {
            telemetry,
            snapshot_is_playing,
            paint_state,
            style: StyleRefinement::default(),
        }
        .w(px(40.0))
        .h(px(20.0))
    }
}

impl Styled for RtCpuReadoutElement {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}

impl IntoElement for RtCpuReadoutElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for RtCpuReadoutElement {
    type RequestLayoutState = Style;
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        Some(ElementId::Name(SharedString::from("transport-rt-cpu-el")))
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
        let permille = self.telemetry.rt_cpu_load_permille();
        let xruns = self.telemetry.xrun_count();
        let master = self.telemetry.master_meter();
        let has_meter_energy = master.peak_l > 1e-5 || master.peak_r > 1e-5;
        let active = self.snapshot_is_playing || self.telemetry.is_rt_playing() || has_meter_energy;
        if active {
            window.request_animation_frame();
        }
        self.paint_state.record_cpu_and_master_paint(
            permille,
            xruns,
            master.peak_l,
            master.peak_r,
            active,
        );

        let w = f32::from(bounds.size.width);
        let h = f32::from(bounds.size.height);
        if w <= 2.0 || h <= 2.0 {
            return;
        }

        let theme = StudioTheme::global_or_default(cx);
        window.paint_quad(fill(bounds, theme.surface_input));

        let mut cpu_buf = AsciiStackBuf::<12>::new();
        let _ = write!(&mut cpu_buf, "{}.{}%", permille / 10, permille % 10);

        let color = if xruns > 0 || permille >= 800 {
            theme.accent_danger
        } else if permille >= 500 {
            theme.meter_warn
        } else {
            theme.text_secondary
        };

        let ox = f32::from(bounds.origin.x);
        let oy = f32::from(bounds.origin.y);
        let glyph_y = oy + ((h - 8.4) * 0.5).max(1.0);
        let _ = paint_lcd_ascii(
            window,
            cpu_buf.as_bytes(),
            ox + 3.0,
            glyph_y,
            ox + w - 2.0,
            1.2,
            color,
        );
    }
}

/// Renders Zone 1 (`44px` fixed height) Interactive Transport Bar for [`IsorWorkspace`].
#[allow(clippy::too_many_lines)]
pub(crate) fn render_zone1_transport_bar(
    ws: &IsorWorkspace,
    theme: &StudioTheme,
    cx: &mut Context<IsorWorkspace>,
) -> AnyElement {
    let transport = &ws.snapshot.transport;
    let tempo_map = ws.current_tempo_map();
    let paint_state = Arc::clone(ws.telemetry_paint_state());

    let bpm_label = if (transport.bpm.fract()).abs() < 0.005 {
        format!("{:.0} BPM", transport.bpm)
    } else {
        format!("{:.2} BPM", transport.bpm)
    };
    let ts_label = format!("{}", transport.time_signature);
    let scale = transport.scale;
    let root_label = format!("{}", scale.root);
    let mode_label = scale_mode_label(scale.mode);

    let loop_label = match transport.loop_range {
        Some(lr) if lr.enabled => format!("Loop {}..{}", lr.start_bar, lr.end_bar),
        Some(lr) => format!("Loop {}..{} Off", lr.start_bar, lr.end_bar),
        None => "Loop".to_owned(),
    };
    let loop_active = transport.loop_range.is_some_and(|lr| lr.enabled);

    let ab_label = match (ws.snapshot.has_pending_preview, ws.snapshot.active_ab_slot) {
        (false, _) => "A (Main)",
        (true, AbSlot::OriginalA) => "A: Orig",
        (true, AbSlot::PreviewB) => "B: Prev *",
    };

    let cmd_k_armed = ws.is_computer_keyboard_armed();
    let cmd_k_label = ws.computer_midi.status_badge_label();

    let dual_clock = DualPlayheadClockElement::new(
        Arc::clone(&ws.telemetry),
        tempo_map,
        transport.is_playing,
        Arc::clone(&paint_state),
    );
    let midi_led = MidiInLedElement::new(Arc::clone(&ws.telemetry), Arc::clone(&paint_state));
    let rt_cpu =
        RtCpuReadoutElement::new(Arc::clone(&ws.telemetry), transport.is_playing, paint_state);
    let master_meter = PeakMeter::from_telemetry(
        "zone1-master-meter-bar",
        Arc::new(MasterTelemetryMeterView(Arc::clone(&ws.telemetry))),
        0,
    )
    .orientation(MeterOrientation::Horizontal)
    .w(px(34.0))
    .h(px(12.0));

    div()
        .id("zone-1-top-bar")
        .debug_selector(|| "zone-1-top-bar".to_owned())
        .h(px(TOP_BAR_HEIGHT_PX))
        .w_full()
        .flex_shrink_0()
        .px(px(8.0))
        .bg(theme.surface_chrome)
        .border_b_1()
        .border_color(theme.border_strong)
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(6.0))
        // Left cluster: Play/Stop, Return-to-Start, Loop Toggle
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .child(
                    StudioButton::new(
                        "transport-play-btn",
                        if transport.is_playing { "Stop" } else { "Play" },
                    )
                    .size(StudioButtonSize::Compact)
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
                        .debug_selector("transport-return-to-start")
                        .on_click(cx.listener(|ws, _: &ClickEvent, _, cx| {
                            ws.return_to_start_command(cx);
                        })),
                )
                .child(
                    StudioButton::new("transport-loop-btn", loop_label)
                        .size(StudioButtonSize::Compact)
                        .active(loop_active)
                        .debug_selector("transport-loop-toggle")
                        .on_click(cx.listener(|ws, _: &ClickEvent, _, cx| {
                            ws.toggle_loop_command(cx);
                        })),
                ),
        )
        // Center cluster: Dual Clock, BPM (- / value / +), TimeSig, Root / Scale / Lock
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .child(
                    div()
                        .id("transport-dual-clock")
                        .debug_selector(|| "transport-dual-clock".to_owned())
                        .rounded(px(4.0))
                        .border_1()
                        .border_color(theme.border_subtle)
                        .overflow_hidden()
                        .child(dual_clock),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(2.0))
                        .child(
                            StudioButton::new("transport-bpm-dec", "-")
                                .size(StudioButtonSize::Compact)
                                .variant(StudioButtonVariant::Ghost)
                                .debug_selector("transport-bpm-dec")
                                .on_click(cx.listener(|ws, evt: &ClickEvent, _, cx| {
                                    let step = if evt.modifiers().shift { -0.1 } else { -1.0 };
                                    ws.step_bpm_command(step, cx);
                                })),
                        )
                        .child(
                            div()
                                .id("transport-bpm-readout")
                                .debug_selector(|| "transport-bpm-readout".to_owned())
                                .px(px(5.0))
                                .py(px(2.0))
                                .rounded(px(3.0))
                                .bg(theme.surface_input)
                                .border_1()
                                .border_color(theme.border_subtle)
                                .text_size(px(11.0))
                                .text_color(theme.text_primary)
                                .child(SharedString::from(bpm_label)),
                        )
                        .child(
                            StudioButton::new("transport-bpm-inc", "+")
                                .size(StudioButtonSize::Compact)
                                .variant(StudioButtonVariant::Ghost)
                                .debug_selector("transport-bpm-inc")
                                .on_click(cx.listener(|ws, evt: &ClickEvent, _, cx| {
                                    let step = if evt.modifiers().shift { 0.1 } else { 1.0 };
                                    ws.step_bpm_command(step, cx);
                                })),
                        ),
                )
                .child(
                    StudioButton::new("transport-timesig-cycle", ts_label)
                        .size(StudioButtonSize::Compact)
                        .debug_selector("transport-timesig-cycle")
                        .on_click(cx.listener(|ws, _: &ClickEvent, _, cx| {
                            ws.cycle_time_signature_command(cx);
                        })),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(2.0))
                        .child(
                            StudioButton::new("transport-scale-root-btn", root_label)
                                .size(StudioButtonSize::Compact)
                                .debug_selector("transport-scale-root-btn")
                                .on_click(cx.listener(|ws, _: &ClickEvent, _, cx| {
                                    ws.cycle_scale_root_command(cx);
                                })),
                        )
                        .child(
                            StudioButton::new("transport-scale-mode-btn", mode_label)
                                .size(StudioButtonSize::Compact)
                                .debug_selector("transport-scale-mode-btn")
                                .on_click(cx.listener(|ws, _: &ClickEvent, _, cx| {
                                    ws.cycle_scale_mode_command(cx);
                                })),
                        )
                        .child(
                            StudioButton::new("transport-scale-lock-btn", "Lock")
                                .size(StudioButtonSize::Compact)
                                .active(scale.scale_lock)
                                .debug_selector("transport-scale-lock-btn")
                                .on_click(cx.listener(|ws, _: &ClickEvent, _, cx| {
                                    ws.toggle_scale_lock_command(cx);
                                })),
                        ),
                ),
        )
        // Right cluster: Cmd+K, MIDI In LED, RT CPU %, Master Meter, Undo/Redo, A/B, Drawers
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .child(
                    StudioButton::new("transport-cmd-k-toggle", cmd_k_label)
                        .size(StudioButtonSize::Compact)
                        .variant(if cmd_k_armed {
                            StudioButtonVariant::ToggleActive
                        } else {
                            StudioButtonVariant::Neutral
                        })
                        .active(cmd_k_armed)
                        .debug_selector("transport-cmd-k-toggle")
                        .on_click(cx.listener(|ws, _: &ClickEvent, window, cx| {
                            ws.toggle_computer_keyboard_command(window, cx);
                        })),
                )
                .child(
                    div()
                        .id("transport-midi-in-led")
                        .debug_selector(|| "transport-midi-in-led".to_owned())
                        .rounded(px(3.0))
                        .border_1()
                        .border_color(theme.border_subtle)
                        .overflow_hidden()
                        .child(midi_led),
                )
                .child(
                    div()
                        .id("transport-rt-cpu")
                        .debug_selector(|| "transport-rt-cpu".to_owned())
                        .rounded(px(3.0))
                        .border_1()
                        .border_color(theme.border_subtle)
                        .overflow_hidden()
                        .child(rt_cpu),
                )
                .child(
                    div()
                        .id("zone1-master-meter")
                        .debug_selector(|| "zone1-master-meter".to_owned())
                        .rounded(px(2.0))
                        .border_1()
                        .border_color(theme.border_subtle)
                        .overflow_hidden()
                        .child(master_meter),
                )
                .child(
                    StudioButton::new("top-undo-btn", "Undo")
                        .size(StudioButtonSize::Compact)
                        .disabled(!ws.snapshot.can_undo || ws.snapshot.has_pending_preview)
                        .debug_selector("top-undo-btn")
                        .on_click(cx.listener(|ws, _: &ClickEvent, window, cx| {
                            ws.on_undo_action(&Undo, window, cx);
                        })),
                )
                .child(
                    StudioButton::new("top-redo-btn", "Redo")
                        .size(StudioButtonSize::Compact)
                        .disabled(!ws.snapshot.can_redo || ws.snapshot.has_pending_preview)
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
                            ws.snapshot.has_pending_preview
                                && ws.snapshot.active_ab_slot == AbSlot::PreviewB,
                        )
                        .disabled(!ws.snapshot.has_pending_preview)
                        .debug_selector("top-ab-indicator")
                        .on_click(cx.listener(|ws, _: &ClickEvent, _, cx| {
                            ws.dispatch_project_command(ProjectCommand::ToggleAbSlot, cx);
                        })),
                )
                .child(
                    StudioButton::new(TOP_SAMPLES_BTN_SELECTOR, "Samples")
                        .size(StudioButtonSize::Compact)
                        .variant(StudioButtonVariant::Ghost)
                        .active(ws.is_sample_browser_open())
                        .debug_selector(TOP_SAMPLES_BTN_SELECTOR)
                        .on_click(cx.listener(|ws, _: &ClickEvent, window, cx| {
                            ws.on_toggle_sample_browser_action(&ToggleSampleBrowser, window, cx);
                        })),
                )
                .child(
                    StudioButton::new(TOP_EXPORT_BTN_SELECTOR, "Export")
                        .size(StudioButtonSize::Compact)
                        .variant(StudioButtonVariant::Primary)
                        .active(ws.is_export_dialog_open())
                        .debug_selector(TOP_EXPORT_BTN_SELECTOR)
                        .on_click(cx.listener(|ws, _: &ClickEvent, _, cx| {
                            ws.toggle_export_dialog(cx);
                        })),
                )
                .child(
                    StudioButton::new("top-drawer-toggle", "Insp")
                        .size(StudioButtonSize::Compact)
                        .variant(StudioButtonVariant::Ghost)
                        .active(ws.layout.bottom_drawer_open)
                        .debug_selector("top-drawer-toggle")
                        .on_click(cx.listener(|ws, _: &ClickEvent, _, cx| {
                            ws.layout.bottom_drawer_open = !ws.layout.bottom_drawer_open;
                            cx.notify();
                        })),
                )
                .child(
                    StudioButton::new("top-crew-toggle", "Crew")
                        .size(StudioButtonSize::Compact)
                        .variant(StudioButtonVariant::Ghost)
                        .active(ws.layout.crew_dock_open)
                        .debug_selector("top-crew-toggle")
                        .on_click(cx.listener(|ws, _: &ClickEvent, window, cx| {
                            ws.on_toggle_crew_dock_action(&ToggleCrewDock, window, cx);
                        })),
                ),
        )
        .into_any_element()
}
