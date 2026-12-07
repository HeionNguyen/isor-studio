use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use isor_core::{
    BarBeat, DEFAULT_BPM, DEFAULT_PPQ, DEFAULT_SAMPLE_RATE, MAX_BPM, MAX_PPQ, MIN_BPM, SamplePos,
    TempoMap, Tick, TimeSignature,
};

/// Snapshot of a playhead sample position projected onto musical [`TempoMap`] and timeline pixel coordinates.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct PlayheadProjection {
    pub playhead_samples: u64,
    pub sample_rate: u32,
    pub tick: Tick,
    pub bar_beat: BarBeat,
    pub time_signature: TimeSignature,
    pub bpm: f64,
    pub elapsed_ms: u64,
    pub bars_from_start: f64,
    pub x_px: f32,
}

/// Lock-free atomic probe recording the most recent [`gpui::Element::paint`] pass of a playhead element.
///
/// Safe for 120Hz paint passes and deterministic `#[gpui::test]` verification with zero heap
/// allocations, zero locks, and zero `cx.notify()` entity wakeups.
#[derive(Debug, Default)]
pub struct PlayheadPaintProbe {
    paint_count: AtomicU64,
    last_playhead_samples: AtomicU64,
    last_sample_rate: AtomicU32,
    last_x_px_bits: AtomicU32,
    last_requested_animation_frame: AtomicBool,
    last_visible: AtomicBool,
}

impl PlayheadPaintProbe {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            paint_count: AtomicU64::new(0),
            last_playhead_samples: AtomicU64::new(0),
            last_sample_rate: AtomicU32::new(0),
            last_x_px_bits: AtomicU32::new(0),
            last_requested_animation_frame: AtomicBool::new(false),
            last_visible: AtomicBool::new(false),
        }
    }

    pub fn record_paint(
        &self,
        playhead_samples: u64,
        sample_rate: u32,
        x_px: f32,
        requested_animation_frame: bool,
        visible: bool,
    ) {
        self.last_playhead_samples
            .store(playhead_samples, Ordering::Relaxed);
        self.last_sample_rate.store(sample_rate, Ordering::Relaxed);
        self.last_x_px_bits
            .store(x_px.to_bits(), Ordering::Relaxed);
        self.last_requested_animation_frame
            .store(requested_animation_frame, Ordering::Relaxed);
        self.last_visible.store(visible, Ordering::Relaxed);
        self.paint_count.fetch_add(1, Ordering::Relaxed);
    }

    #[must_use]
    pub fn paint_count(&self) -> u64 {
        self.paint_count.load(Ordering::Relaxed)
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
    pub fn last_x_px(&self) -> f32 {
        f32::from_bits(self.last_x_px_bits.load(Ordering::Relaxed))
    }

    #[must_use]
    pub fn last_requested_animation_frame(&self) -> bool {
        self.last_requested_animation_frame.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn last_visible(&self) -> bool {
        self.last_visible.load(Ordering::Relaxed)
    }
}

/// Normalizes a sample rate, falling back to `fallback_sr` (or `48,000 Hz`) when `0`.
#[must_use]
pub const fn sanitize_sample_rate(sample_rate: u32, fallback_sr: u32) -> u32 {
    if sample_rate > 0 {
        sample_rate
    } else if fallback_sr > 0 {
        fallback_sr
    } else {
        DEFAULT_SAMPLE_RATE
    }
}

/// Normalizes a PPQ value into the valid `isor-core` range (`8..=MAX_PPQ`, divisible by `8`).
#[must_use]
pub const fn sanitize_ppq(ppq: u32) -> u32 {
    if ppq >= 8 && ppq <= MAX_PPQ && ppq.is_multiple_of(8) {
        ppq
    } else {
        DEFAULT_PPQ
    }
}

/// Constructs a single-segment [`TempoMap`] from transport scalars without panicking on edge inputs.
#[must_use]
pub fn build_transport_tempo_map(
    bpm: f64,
    time_signature: TimeSignature,
    ppq: u32,
    sample_rate: u32,
) -> TempoMap {
    let safe_bpm = if bpm.is_finite() {
        bpm.clamp(MIN_BPM, MAX_BPM)
    } else {
        DEFAULT_BPM
    };
    let safe_ppq = sanitize_ppq(ppq);
    let safe_sr = sanitize_sample_rate(sample_rate, DEFAULT_SAMPLE_RATE);
    TempoMap::new(safe_bpm, time_signature, safe_ppq, safe_sr).unwrap_or_default()
}

/// Converts `(playhead_samples, sample_rate)` into an exact session [`Tick`] across all [`TempoMap`] segments.
#[must_use]
pub fn sample_to_session_tick(
    playhead_samples: u64,
    sample_rate: u32,
    tempo_map: &TempoMap,
) -> Tick {
    let safe_sr = sanitize_sample_rate(sample_rate, tempo_map.sample_rate());
    if safe_sr == tempo_map.sample_rate() {
        tempo_map.sample_to_tick(SamplePos::new(playhead_samples))
    } else {
        let elapsed_seconds = (playhead_samples as f64) / f64::from(safe_sr);
        tempo_map.seconds_to_tick(elapsed_seconds)
    }
}

/// Computes elapsed wall-clock milliseconds using overflow-safe integer rounding.
#[must_use]
pub const fn samples_to_elapsed_ms(playhead_samples: u64, sample_rate: u32) -> u64 {
    let safe_sr = sanitize_sample_rate(sample_rate, DEFAULT_SAMPLE_RATE);
    let sr_u128 = safe_sr as u128;
    let numer = (playhead_samples as u128) * 1_000 + (sr_u128 / 2);
    let ms = numer / sr_u128;
    if ms > (u64::MAX as u128) {
        u64::MAX
    } else {
        ms as u64
    }
}

/// Computes fractional bar offset from `1.1.0` aligned 1:1 with `SongBlockRuler`, `ChordTrackStrip`, and `MidiClipLane`.
#[must_use]
pub fn bar_beat_to_bars_from_start(
    bar_beat: BarBeat,
    time_signature: TimeSignature,
    ppq: u32,
) -> f64 {
    let safe_ppq = sanitize_ppq(ppq);
    let numerator = f64::from(time_signature.numerator().max(1));
    let ticks_per_beat = f64::from(time_signature.ticks_per_beat(safe_ppq).max(1));
    let bar_zero = f64::from(bar_beat.bar.saturating_sub(1));
    let beat_zero =
        f64::from(bar_beat.beat.saturating_sub(1)) + (f64::from(bar_beat.tick) / ticks_per_beat);
    bar_zero + (beat_zero / numerator)
}

/// Projects `(playhead_samples, sample_rate)` onto [`TempoMap`] musical time, wall-clock ms, and timeline `x_px`.
#[must_use]
pub fn project_playhead(
    playhead_samples: u64,
    sample_rate: u32,
    tempo_map: &TempoMap,
    pixels_per_bar: f32,
) -> PlayheadProjection {
    let safe_sr = sanitize_sample_rate(sample_rate, tempo_map.sample_rate());
    let ppb = if pixels_per_bar.is_finite() && pixels_per_bar > 0.0 {
        f64::from(pixels_per_bar)
    } else {
        48.0
    };
    let tick = sample_to_session_tick(playhead_samples, safe_sr, tempo_map);
    let bar_beat = tempo_map.tick_to_bar_beat(tick);
    let time_signature = tempo_map.time_signature_at(tick);
    let bpm = tempo_map.bpm_at(tick);
    let elapsed_ms = samples_to_elapsed_ms(playhead_samples, safe_sr);
    let bars_from_start = bar_beat_to_bars_from_start(bar_beat, time_signature, tempo_map.ppq());
    let x_px = (bars_from_start * ppb) as f32;

    PlayheadProjection {
        playhead_samples,
        sample_rate: safe_sr,
        tick,
        bar_beat,
        time_signature,
        bpm,
        elapsed_ms,
        bars_from_start,
        x_px,
    }
}

/// Computes the horizontal timeline pixel offset `playhead_x_px` from bar `1.1.0`.
#[must_use]
pub fn playhead_x_px(
    playhead_samples: u64,
    sample_rate: u32,
    tempo_map: &TempoMap,
    pixels_per_bar: f32,
) -> f32 {
    project_playhead(playhead_samples, sample_rate, tempo_map, pixels_per_bar).x_px
}

/// Formats a 1-indexed [`BarBeat`] as canonical primary transport readout `BBB.B.TTT` (e.g. `001.1.000`).
#[must_use]
pub fn format_bar_beat_tick(bar_beat: BarBeat) -> String {
    format!("{:03}.{}.{:03}", bar_beat.bar, bar_beat.beat, bar_beat.tick)
}

/// Formats `(playhead_samples, sample_rate)` as wall-clock `mm:ss.ms` (e.g. `00:00.000`).
#[must_use]
pub fn format_wall_clock_ms(playhead_samples: u64, sample_rate: u32) -> String {
    let total_ms = samples_to_elapsed_ms(playhead_samples, sample_rate);
    let ms = total_ms % 1_000;
    let total_seconds = total_ms / 1_000;
    let seconds = total_seconds % 60;
    let minutes = total_seconds / 60;
    format!("{minutes:02}:{seconds:02}.{ms:03}")
}

/// Formats both primary (`Bar.Beat.Tick`) and secondary (`mm:ss.ms`) playhead clock strings.
#[must_use]
pub fn format_dual_playhead_clock(
    playhead_samples: u64,
    sample_rate: u32,
    tempo_map: &TempoMap,
) -> (String, String) {
    let safe_sr = sanitize_sample_rate(sample_rate, tempo_map.sample_rate());
    let tick = sample_to_session_tick(playhead_samples, safe_sr, tempo_map);
    let bar_beat = tempo_map.tick_to_bar_beat(tick);
    (
        format_bar_beat_tick(bar_beat),
        format_wall_clock_ms(playhead_samples, safe_sr),
    )
}
