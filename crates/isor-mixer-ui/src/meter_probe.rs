//! Lock-free 120Hz `Element::paint` telemetry sentinel and atomic probe for [`crate::MixerConsoleView`].
//!
//! Enforces `AGENTS.md` §3.2 (`0` `cx.notify()` entity wakeups per audio buffer, `0` heap allocations,
//! `0` blocking locks). Samples track and master [`StereoPeakRms`] directly during [`gpui::Element::paint`]
//! and requests animation frames strictly while real-time playback or live MIDI wake frames are active.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use gpui::{
    App, Bounds, Element, ElementId, GlobalElementId, InspectorElementId, IntoElement, LayoutId,
    Pixels, Refineable as _, SharedString, Style, StyleRefinement, Styled, Window, px,
};
use isor_protocol::{MOCK_MAX_TRACK_METERS, RealtimeTelemetryReader, StereoPeakRms};

/// Number of track meter slots captured inside [`MixerMeterPaintProbe`] for deterministic `#[gpui::test]` assertions.
pub const MAX_PROBE_TRACK_SLOTS: usize = 16;

/// Atomically decrements one wake frame from `counter`, returning `true` when a positive frame was consumed.
#[must_use]
pub fn consume_mixer_wake_frame(counter: &AtomicU32) -> bool {
    let mut current = counter.load(Ordering::Relaxed);
    while current > 0 {
        match counter.compare_exchange_weak(
            current,
            current - 1,
            Ordering::AcqRel,
            Ordering::Relaxed,
        ) {
            Ok(_) => return true,
            Err(observed) => current = observed,
        }
    }
    false
}

/// Arms `counter` to at least `frames` 120Hz animation frames without `cx.notify()`.
pub fn arm_mixer_wake_frames(counter: &AtomicU32, frames: u32) {
    let mut current = counter.load(Ordering::Relaxed);
    while current < frames {
        match counter.compare_exchange_weak(current, frames, Ordering::AcqRel, Ordering::Relaxed) {
            Ok(_) => break,
            Err(observed) => current = observed,
        }
    }
}

/// Lock-free atomic probe recording the latest [`gpui::Element::paint`] pass of [`crate::MixerConsoleView`].
///
/// Modeled directly on `isor_timeline_ui::PlayheadPaintProbe`: zero heap allocations, zero locks,
/// and zero `cx.notify()` calls.
#[derive(Debug)]
pub struct MixerMeterPaintProbe {
    paint_count: AtomicU64,
    last_track_count: AtomicU32,
    last_master_peak_l_bits: AtomicU32,
    last_master_peak_r_bits: AtomicU32,
    last_master_rms_l_bits: AtomicU32,
    last_master_rms_r_bits: AtomicU32,
    last_track_peak_l_bits: [AtomicU32; MAX_PROBE_TRACK_SLOTS],
    last_track_peak_r_bits: [AtomicU32; MAX_PROBE_TRACK_SLOTS],
    last_requested_animation_frame: AtomicBool,
}

impl Default for MixerMeterPaintProbe {
    fn default() -> Self {
        Self::new()
    }
}

impl MixerMeterPaintProbe {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            paint_count: AtomicU64::new(0),
            last_track_count: AtomicU32::new(0),
            last_master_peak_l_bits: AtomicU32::new(0),
            last_master_peak_r_bits: AtomicU32::new(0),
            last_master_rms_l_bits: AtomicU32::new(0),
            last_master_rms_r_bits: AtomicU32::new(0),
            last_track_peak_l_bits: [const { AtomicU32::new(0) }; MAX_PROBE_TRACK_SLOTS],
            last_track_peak_r_bits: [const { AtomicU32::new(0) }; MAX_PROBE_TRACK_SLOTS],
            last_requested_animation_frame: AtomicBool::new(false),
        }
    }

    pub fn record_paint(
        &self,
        tracks: &[StereoPeakRms],
        master: StereoPeakRms,
        requested_animation_frame: bool,
    ) {
        self.last_track_count
            .store(tracks.len() as u32, Ordering::Relaxed);
        self.last_master_peak_l_bits
            .store(master.peak_l.to_bits(), Ordering::Relaxed);
        self.last_master_peak_r_bits
            .store(master.peak_r.to_bits(), Ordering::Relaxed);
        self.last_master_rms_l_bits
            .store(master.rms_l.to_bits(), Ordering::Relaxed);
        self.last_master_rms_r_bits
            .store(master.rms_r.to_bits(), Ordering::Relaxed);

        let limit = tracks.len().min(MAX_PROBE_TRACK_SLOTS);
        for (idx, frame) in tracks.iter().take(limit).enumerate() {
            self.last_track_peak_l_bits[idx].store(frame.peak_l.to_bits(), Ordering::Relaxed);
            self.last_track_peak_r_bits[idx].store(frame.peak_r.to_bits(), Ordering::Relaxed);
        }
        for idx in limit..MAX_PROBE_TRACK_SLOTS {
            self.last_track_peak_l_bits[idx].store(0.0_f32.to_bits(), Ordering::Relaxed);
            self.last_track_peak_r_bits[idx].store(0.0_f32.to_bits(), Ordering::Relaxed);
        }

        self.last_requested_animation_frame
            .store(requested_animation_frame, Ordering::Relaxed);
        self.paint_count.fetch_add(1, Ordering::Release);
    }

    #[must_use]
    pub fn paint_count(&self) -> u64 {
        self.paint_count.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn last_track_count(&self) -> u32 {
        self.last_track_count.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn last_master_peaks(&self) -> (f32, f32) {
        (
            f32::from_bits(self.last_master_peak_l_bits.load(Ordering::Relaxed)),
            f32::from_bits(self.last_master_peak_r_bits.load(Ordering::Relaxed)),
        )
    }

    #[must_use]
    pub fn last_master_rms(&self) -> (f32, f32) {
        (
            f32::from_bits(self.last_master_rms_l_bits.load(Ordering::Relaxed)),
            f32::from_bits(self.last_master_rms_r_bits.load(Ordering::Relaxed)),
        )
    }

    #[must_use]
    pub fn last_track_peaks(&self, track_idx: usize) -> Option<(f32, f32)> {
        if track_idx >= MAX_PROBE_TRACK_SLOTS {
            return None;
        }
        Some((
            f32::from_bits(
                self.last_track_peak_l_bits[track_idx].load(Ordering::Relaxed),
            ),
            f32::from_bits(
                self.last_track_peak_r_bits[track_idx].load(Ordering::Relaxed),
            ),
        ))
    }

    #[must_use]
    pub fn last_requested_animation_frame(&self) -> bool {
        self.last_requested_animation_frame.load(Ordering::Relaxed)
    }
}

/// Lightweight custom [`Element`] embedded inside [`crate::MixerConsoleView`] to drive 120Hz
/// animation-frame meter repaints and update [`MixerMeterPaintProbe`] with zero `cx.notify()` churn.
pub struct MixerMeterPaintElement {
    id: ElementId,
    telemetry: Arc<dyn RealtimeTelemetryReader>,
    track_count: usize,
    is_playing: bool,
    wake_frames: Option<Arc<AtomicU32>>,
    probe: Option<Arc<MixerMeterPaintProbe>>,
    style: StyleRefinement,
}

impl MixerMeterPaintElement {
    #[must_use]
    pub fn new(telemetry: Arc<dyn RealtimeTelemetryReader>, track_count: usize) -> Self {
        let mut style = StyleRefinement::default();
        style.size.width = Some(px(0.0).into());
        style.size.height = Some(px(0.0).into());
        Self {
            id: ElementId::Name(SharedString::from("mixer-meter-paint-hook")),
            telemetry,
            track_count,
            is_playing: false,
            wake_frames: None,
            probe: None,
            style,
        }
    }

    #[must_use]
    pub fn with_id(mut self, id: impl Into<ElementId>) -> Self {
        self.id = id.into();
        self
    }

    #[must_use]
    pub fn is_playing(mut self, is_playing: bool) -> Self {
        self.is_playing = is_playing;
        self
    }

    #[must_use]
    pub fn wake_frames(mut self, wake_frames: Arc<AtomicU32>) -> Self {
        self.wake_frames = Some(wake_frames);
        self
    }

    #[must_use]
    pub fn paint_probe(mut self, probe: Arc<MixerMeterPaintProbe>) -> Self {
        self.probe = Some(probe);
        self
    }
}

impl Styled for MixerMeterPaintElement {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}

impl IntoElement for MixerMeterPaintElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for MixerMeterPaintElement {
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
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        _cx: &mut App,
    ) {
        let clamped_tracks = self.track_count.min(MOCK_MAX_TRACK_METERS);
        let mut stack_meters = [StereoPeakRms::SILENCE; MOCK_MAX_TRACK_METERS];
        if clamped_tracks > 0 {
            self.telemetry
                .read_track_meters(&mut stack_meters[..clamped_tracks]);
        }
        let master = self.telemetry.master_meter();

        let wake_active = self
            .wake_frames
            .as_ref()
            .is_some_and(|counter| consume_mixer_wake_frame(counter));
        let should_animate = self.is_playing
            || self.telemetry.is_rt_playing()
            || self.telemetry.midi_in_active()
            || wake_active;

        if should_animate {
            window.request_animation_frame();
        }

        if let Some(ref probe) = self.probe {
            probe.record_paint(&stack_meters[..clamped_tracks], master, should_animate);
        }
    }
}
