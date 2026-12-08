use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::CoreError;

/// Canonical pulses-per-quarter-note resolution (`960 PPQ`).
pub const DEFAULT_PPQ: u32 = 960;

/// Upper bound on PPQ to prevent integer overflow across beat/bar tick arithmetic.
pub const MAX_PPQ: u32 = 384_000;

/// Canonical studio sample rate on macOS CoreAudio (`48,000 Hz`).
pub const DEFAULT_SAMPLE_RATE: u32 = 48_000;

/// Minimum supported audio sample rate (`8,000 Hz`).
pub const MIN_SAMPLE_RATE: u32 = 8_000;

/// Maximum supported audio sample rate (`384,000 Hz`).
pub const MAX_SAMPLE_RATE: u32 = 384_000;

/// Default session tempo (`120.0 BPM`).
pub const DEFAULT_BPM: f64 = 120.0;

pub const MIN_BPM: f64 = 1.0;
pub const MAX_BPM: f64 = 999.0;

/// Symbolic musical pulse position (`960 PPQ` by default).
#[derive(
    Copy,
    Clone,
    Debug,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    JsonSchema,
)]
#[serde(transparent)]
pub struct Tick(pub u64);

impl Tick {
    pub const ZERO: Self = Self(0);

    #[must_use]
    pub const fn new(ticks: u64) -> Self {
        Self(ticks)
    }

    #[must_use]
    pub const fn as_u64(self) -> u64 {
        self.0
    }

    #[must_use]
    pub const fn saturating_add(self, rhs: u64) -> Self {
        Self(self.0.saturating_add(rhs))
    }

    #[must_use]
    pub const fn saturating_sub(self, rhs: u64) -> Self {
        Self(self.0.saturating_sub(rhs))
    }

    #[must_use]
    pub const fn checked_add(self, rhs: u64) -> Option<Self> {
        match self.0.checked_add(rhs) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }

    #[must_use]
    pub const fn checked_sub(self, rhs: u64) -> Option<Self> {
        match self.0.checked_sub(rhs) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }
}

/// Audio frame position in interleaved/planar samples from session start (`0`).
#[derive(
    Copy,
    Clone,
    Debug,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    JsonSchema,
)]
#[serde(transparent)]
pub struct SamplePos(pub u64);

impl SamplePos {
    pub const ZERO: Self = Self(0);

    #[must_use]
    pub const fn new(samples: u64) -> Self {
        Self(samples)
    }

    #[must_use]
    pub const fn as_u64(self) -> u64 {
        self.0
    }

    #[must_use]
    pub const fn saturating_add(self, rhs: u64) -> Self {
        Self(self.0.saturating_add(rhs))
    }

    #[must_use]
    pub const fn saturating_sub(self, rhs: u64) -> Self {
        Self(self.0.saturating_sub(rhs))
    }

    pub fn to_seconds(self, sample_rate: u32) -> Result<f64, CoreError> {
        if sample_rate == 0 {
            return Err(CoreError::InvalidSampleRate(sample_rate));
        }
        Ok(self.0 as f64 / f64::from(sample_rate))
    }

    pub fn from_seconds(seconds: f64, sample_rate: u32) -> Result<Self, CoreError> {
        if sample_rate == 0 {
            return Err(CoreError::InvalidSampleRate(sample_rate));
        }
        if !seconds.is_finite() || seconds < 0.0 {
            return Err(CoreError::InvalidSeconds(seconds));
        }
        let raw = (seconds * f64::from(sample_rate)).round();
        let samples = if raw >= u64::MAX as f64 {
            u64::MAX
        } else {
            raw as u64
        };
        Ok(Self(samples))
    }
}

#[derive(Copy, Clone, Debug, Serialize, Deserialize, JsonSchema)]
struct RawTimeSignature {
    #[schemars(range(min = 1))]
    numerator: u8,
    #[schemars(range(min = 1, max = 32))]
    denominator: u8,
}

/// Validated musical meter signature (`numerator / denominator`, e.g. `4/4`, `3/4`, `6/8`).
///
/// Invariant: `numerator >= 1` and `denominator` is one of `1 | 2 | 4 | 8 | 16 | 32`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawTimeSignature", into = "RawTimeSignature")]
pub struct TimeSignature {
    numerator: u8,
    denominator: u8,
}

impl TimeSignature {
    pub const COMMON_4_4: Self = Self {
        numerator: 4,
        denominator: 4,
    };

    pub const fn new(numerator: u8, denominator: u8) -> Result<Self, CoreError> {
        let valid_den = matches!(denominator, 1 | 2 | 4 | 8 | 16 | 32);
        if numerator == 0 || !valid_den {
            return Err(CoreError::InvalidTimeSignature {
                numerator,
                denominator,
            });
        }
        Ok(Self {
            numerator,
            denominator,
        })
    }

    #[must_use]
    pub const fn numerator(self) -> u8 {
        self.numerator
    }

    #[must_use]
    pub const fn denominator(self) -> u8 {
        self.denominator
    }

    /// Ticks in one meter beat (denominator note value) at `ppq` ticks per quarter note.
    #[must_use]
    pub const fn ticks_per_beat(self, ppq: u32) -> u32 {
        let num = (ppq as u64).saturating_mul(4);
        let beat_ticks = num / (self.denominator as u64);
        if beat_ticks > (u32::MAX as u64) {
            u32::MAX
        } else {
            beat_ticks as u32
        }
    }

    /// Ticks in one full bar at `ppq` ticks per quarter note.
    #[must_use]
    pub const fn ticks_per_bar(self, ppq: u32) -> u64 {
        (self.ticks_per_beat(ppq) as u64).saturating_mul(self.numerator as u64)
    }
}

impl TryFrom<RawTimeSignature> for TimeSignature {
    type Error = CoreError;

    fn try_from(raw: RawTimeSignature) -> Result<Self, Self::Error> {
        Self::new(raw.numerator, raw.denominator)
    }
}

impl From<TimeSignature> for RawTimeSignature {
    fn from(ts: TimeSignature) -> Self {
        Self {
            numerator: ts.numerator,
            denominator: ts.denominator,
        }
    }
}

impl Default for TimeSignature {
    fn default() -> Self {
        Self::COMMON_4_4
    }
}

impl fmt::Display for TimeSignature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.numerator, self.denominator)
    }
}

/// 1-indexed musical position (`bar >= 1`, `beat >= 1`, `tick` sub-beat offset `0..ticks_per_beat`).
#[derive(
    Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
pub struct BarBeat {
    #[schemars(range(min = 1))]
    pub bar: u32,
    #[schemars(range(min = 1))]
    pub beat: u8,
    pub tick: u32,
}

impl BarBeat {
    pub const START: Self = Self {
        bar: 1,
        beat: 1,
        tick: 0,
    };

    #[must_use]
    pub const fn new(bar: u32, beat: u8, tick: u32) -> Self {
        Self { bar, beat, tick }
    }

    /// Formats as transport display `BBB.B.TT` (hundredths of a beat at `ppq`).
    #[must_use]
    pub fn format_transport(self, ticks_per_beat: u32) -> String {
        let centi = if ticks_per_beat == 0 {
            0
        } else {
            ((u64::from(self.tick) * 100) / u64::from(ticks_per_beat)).min(99)
        };
        format!("{:03}.{}.{:02}", self.bar, self.beat, centi)
    }
}

impl Default for BarBeat {
    fn default() -> Self {
        Self::START
    }
}

impl fmt::Display for BarBeat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.bar, self.beat, self.tick)
    }
}

/// Piecewise-constant tempo and meter change anchored at a bar boundary.
#[derive(Copy, Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TempoPoint {
    pub tick: Tick,
    pub bar: u32,
    pub bpm: f64,
    pub time_signature: TimeSignature,
}

#[derive(Copy, Clone, Debug)]
struct CompiledSegment {
    start_tick: u64,
    start_bar: u32,
    start_seconds: f64,
    bpm: f64,
    time_signature: TimeSignature,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct RawTempoMap {
    ppq: u32,
    sample_rate: u32,
    points: Vec<TempoPoint>,
}

/// Exact bidirectional converter between [`Tick`], [`BarBeat`], seconds, and [`SamplePos`].
///
/// Invariants (enforced across all constructors and `Deserialize`):
/// - `8 <= ppq <= MAX_PPQ` and `ppq % 8 == 0`
/// - `sample_rate > 0`
/// - `points` is non-empty, strictly sorted by `tick`, anchored at `tick == 0, bar == 1`,
///   bar-aligned across meter changes, and `segments` is precompiled (`0` heap allocations per query).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(try_from = "RawTempoMap", into = "RawTempoMap")]
pub struct TempoMap {
    ppq: u32,
    sample_rate: u32,
    points: Vec<TempoPoint>,
    segments: Vec<CompiledSegment>,
}

impl PartialEq for TempoMap {
    fn eq(&self, other: &Self) -> bool {
        self.ppq == other.ppq
            && self.sample_rate == other.sample_rate
            && self.points == other.points
    }
}

impl TryFrom<RawTempoMap> for TempoMap {
    type Error = CoreError;

    fn try_from(raw: RawTempoMap) -> Result<Self, Self::Error> {
        Self::from_points(raw.ppq, raw.sample_rate, raw.points)
    }
}

impl From<TempoMap> for RawTempoMap {
    fn from(map: TempoMap) -> Self {
        Self {
            ppq: map.ppq,
            sample_rate: map.sample_rate,
            points: map.points,
        }
    }
}

impl TempoMap {
    pub fn new(
        bpm: f64,
        time_signature: TimeSignature,
        ppq: u32,
        sample_rate: u32,
    ) -> Result<Self, CoreError> {
        Self::validate_globals(ppq, sample_rate)?;
        Self::validate_bpm(bpm)?;
        TimeSignature::new(time_signature.numerator(), time_signature.denominator())?;
        let points = vec![TempoPoint {
            tick: Tick::ZERO,
            bar: 1,
            bpm,
            time_signature,
        }];
        let segments = Self::compile_segments(ppq, &points);
        Ok(Self {
            ppq,
            sample_rate,
            points,
            segments,
        })
    }

    pub fn from_points(
        ppq: u32,
        sample_rate: u32,
        mut points: Vec<TempoPoint>,
    ) -> Result<Self, CoreError> {
        Self::validate_globals(ppq, sample_rate)?;
        if points.is_empty() {
            return Err(CoreError::EmptyTempoMap);
        }

        for pt in &points {
            Self::validate_bpm(pt.bpm)?;
            TimeSignature::new(
                pt.time_signature.numerator(),
                pt.time_signature.denominator(),
            )?;
        }

        points.sort_by_key(|p| p.tick);

        if points[0].tick != Tick::ZERO {
            return Err(CoreError::InvalidBarBeat {
                bar: points[0].bar,
                beat: 1,
                sub_tick: points[0].tick.as_u64().min(u64::from(u32::MAX)) as u32,
                max_beat: points[0].time_signature.numerator(),
                ticks_per_beat: points[0].time_signature.ticks_per_beat(ppq),
            });
        }
        if points[0].bar != 1 {
            return Err(CoreError::InvalidTempoPointBar {
                tick: points[0].tick,
                expected_bar: 1,
                actual_bar: points[0].bar,
            });
        }

        let mut normalized: Vec<TempoPoint> = Vec::with_capacity(points.len());
        for pt in points {
            if let Some(prev) = normalized.last() {
                if pt.tick == prev.tick {
                    return Err(CoreError::DuplicateTempoPointTick(pt.tick));
                }
                let delta_ticks = pt.tick.as_u64() - prev.tick.as_u64();
                let prev_bar_ticks = prev.time_signature.ticks_per_bar(ppq);
                if !delta_ticks.is_multiple_of(prev_bar_ticks) {
                    return Err(CoreError::InvalidBarBeat {
                        bar: pt.bar,
                        beat: 1,
                        sub_tick: (delta_ticks % prev_bar_ticks).min(u64::from(u32::MAX)) as u32,
                        max_beat: prev.time_signature.numerator(),
                        ticks_per_beat: prev.time_signature.ticks_per_beat(ppq),
                    });
                }
                let bars_elapsed = (delta_ticks / prev_bar_ticks).min(u64::from(u32::MAX)) as u32;
                let expected_bar =
                    prev.bar
                        .checked_add(bars_elapsed)
                        .ok_or(CoreError::InvalidTempoPointBar {
                            tick: pt.tick,
                            expected_bar: u32::MAX,
                            actual_bar: pt.bar,
                        })?;
                if pt.bar != expected_bar {
                    return Err(CoreError::InvalidTempoPointBar {
                        tick: pt.tick,
                        expected_bar,
                        actual_bar: pt.bar,
                    });
                }
            }
            normalized.push(pt);
        }

        let segments = Self::compile_segments(ppq, &normalized);
        Ok(Self {
            ppq,
            sample_rate,
            points: normalized,
            segments,
        })
    }

    fn validate_globals(ppq: u32, sample_rate: u32) -> Result<(), CoreError> {
        if ppq == 0 || ppq > MAX_PPQ || !ppq.is_multiple_of(8) {
            return Err(CoreError::InvalidPpq(ppq));
        }
        if sample_rate == 0 {
            return Err(CoreError::InvalidSampleRate(sample_rate));
        }
        Ok(())
    }

    fn validate_bpm(bpm: f64) -> Result<(), CoreError> {
        if !bpm.is_finite() || !(MIN_BPM..=MAX_BPM).contains(&bpm) {
            return Err(CoreError::InvalidBpm(bpm));
        }
        Ok(())
    }

    fn compile_segments(ppq: u32, points: &[TempoPoint]) -> Vec<CompiledSegment> {
        let mut out: Vec<CompiledSegment> = Vec::with_capacity(points.len());
        let mut acc_seconds = 0.0_f64;
        for (idx, pt) in points.iter().enumerate() {
            if idx > 0 {
                let prev = &points[idx - 1];
                let dticks = pt.tick.as_u64() - prev.tick.as_u64();
                acc_seconds += Self::ticks_duration_seconds(dticks, prev.bpm, ppq);
            }
            out.push(CompiledSegment {
                start_tick: pt.tick.as_u64(),
                start_bar: pt.bar,
                start_seconds: acc_seconds,
                bpm: pt.bpm,
                time_signature: pt.time_signature,
            });
        }
        out
    }

    #[inline]
    fn ticks_duration_seconds(ticks: u64, bpm: f64, ppq: u32) -> f64 {
        (ticks as f64 * 60.0) / (bpm * f64::from(ppq))
    }

    #[must_use]
    pub const fn ppq(&self) -> u32 {
        self.ppq
    }

    #[must_use]
    pub const fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    #[must_use]
    pub fn points(&self) -> &[TempoPoint] {
        &self.points
    }

    #[must_use]
    pub fn bpm_at(&self, tick: Tick) -> f64 {
        let idx = self
            .segments
            .partition_point(|s| s.start_tick <= tick.as_u64());
        self.segments[idx.saturating_sub(1)].bpm
    }

    #[must_use]
    pub fn time_signature_at(&self, tick: Tick) -> TimeSignature {
        let idx = self
            .segments
            .partition_point(|s| s.start_tick <= tick.as_u64());
        self.segments[idx.saturating_sub(1)].time_signature
    }

    /// Converts an absolute [`Tick`] into a 1-indexed [`BarBeat`] using exact integer arithmetic.
    #[must_use]
    pub fn tick_to_bar_beat(&self, tick: Tick) -> BarBeat {
        let idx = self
            .segments
            .partition_point(|s| s.start_tick <= tick.as_u64());
        let seg = &self.segments[idx.saturating_sub(1)];

        let rel_ticks = tick.as_u64() - seg.start_tick;
        let ticks_per_beat = u64::from(seg.time_signature.ticks_per_beat(self.ppq));
        let ticks_per_bar = seg.time_signature.ticks_per_bar(self.ppq);

        let bar_offset = (rel_ticks / ticks_per_bar).min(u64::from(u32::MAX)) as u32;
        let in_bar = rel_ticks % ticks_per_bar;
        let beat_offset = (in_bar / ticks_per_beat) as u8;
        let sub_tick = (in_bar % ticks_per_beat) as u32;

        BarBeat {
            bar: seg.start_bar.saturating_add(bar_offset),
            beat: beat_offset.saturating_add(1),
            tick: sub_tick,
        }
    }

    /// Converts a 1-indexed [`BarBeat`] into an absolute [`Tick`] using exact integer arithmetic.
    pub fn bar_beat_to_tick(&self, pos: BarBeat) -> Result<Tick, CoreError> {
        if pos.bar == 0 || pos.beat == 0 {
            let ts = self.segments[0].time_signature;
            return Err(CoreError::InvalidBarBeat {
                bar: pos.bar,
                beat: pos.beat,
                sub_tick: pos.tick,
                max_beat: ts.numerator(),
                ticks_per_beat: ts.ticks_per_beat(self.ppq),
            });
        }

        let idx = self.segments.partition_point(|s| s.start_bar <= pos.bar);
        let seg = &self.segments[idx.saturating_sub(1)];
        let ts = seg.time_signature;
        let ticks_per_beat = ts.ticks_per_beat(self.ppq);

        if pos.beat > ts.numerator() || pos.tick >= ticks_per_beat {
            return Err(CoreError::InvalidBarBeat {
                bar: pos.bar,
                beat: pos.beat,
                sub_tick: pos.tick,
                max_beat: ts.numerator(),
                ticks_per_beat,
            });
        }

        let bar_delta = u64::from(pos.bar - seg.start_bar);
        let beat_delta = u64::from(pos.beat - 1);
        let total_ticks = seg
            .start_tick
            .saturating_add(bar_delta.saturating_mul(ts.ticks_per_bar(self.ppq)))
            .saturating_add(beat_delta.saturating_mul(u64::from(ticks_per_beat)))
            .saturating_add(u64::from(pos.tick));

        Ok(Tick(total_ticks))
    }

    /// Converts [`Tick`] to elapsed seconds from session start across all tempo segments.
    #[must_use]
    pub fn tick_to_seconds(&self, tick: Tick) -> f64 {
        let idx = self
            .segments
            .partition_point(|s| s.start_tick <= tick.as_u64());
        let seg = &self.segments[idx.saturating_sub(1)];
        let dticks = tick.as_u64() - seg.start_tick;
        seg.start_seconds + Self::ticks_duration_seconds(dticks, seg.bpm, self.ppq)
    }

    /// Converts elapsed seconds from session start to the nearest [`Tick`].
    #[must_use]
    pub fn seconds_to_tick(&self, seconds: f64) -> Tick {
        if !seconds.is_finite() || seconds <= 0.0 {
            return Tick::ZERO;
        }
        let idx = self
            .segments
            .partition_point(|s| s.start_seconds <= seconds);
        let seg = &self.segments[idx.saturating_sub(1)];
        let dsec = (seconds - seg.start_seconds).max(0.0);
        let raw_ticks = ((dsec * seg.bpm * f64::from(self.ppq)) / 60.0).round();
        let dticks = if raw_ticks >= u64::MAX as f64 {
            u64::MAX
        } else {
            raw_ticks as u64
        };
        Tick(seg.start_tick.saturating_add(dticks))
    }

    /// Converts [`Tick`] to the nearest [`SamplePos`] at `self.sample_rate`.
    #[must_use]
    pub fn tick_to_sample(&self, tick: Tick) -> SamplePos {
        if self.points.len() == 1 {
            let bpm_centi = (self.points[0].bpm * 100.0).round();
            if (self.points[0].bpm * 100.0 - bpm_centi).abs() < 1e-9 && bpm_centi > 0.0 {
                let num = u128::from(tick.as_u64())
                    .saturating_mul(u128::from(self.sample_rate))
                    .saturating_mul(6_000_u128);
                let den = (bpm_centi as u128) * u128::from(self.ppq);
                let rounded = num.saturating_add(den / 2) / den;
                return SamplePos(rounded.min(u128::from(u64::MAX)) as u64);
            }
        }
        let seconds = self.tick_to_seconds(tick);
        let raw = (seconds * f64::from(self.sample_rate)).round();
        let samples = if raw >= u64::MAX as f64 {
            u64::MAX
        } else {
            raw as u64
        };
        SamplePos(samples)
    }

    /// Converts [`SamplePos`] to the nearest [`Tick`] at `self.sample_rate`.
    #[must_use]
    pub fn sample_to_tick(&self, sample: SamplePos) -> Tick {
        if self.points.len() == 1 {
            let bpm_centi = (self.points[0].bpm * 100.0).round();
            if (self.points[0].bpm * 100.0 - bpm_centi).abs() < 1e-9 && bpm_centi > 0.0 {
                let num = u128::from(sample.as_u64())
                    .saturating_mul(bpm_centi as u128)
                    .saturating_mul(u128::from(self.ppq));
                let den = u128::from(self.sample_rate) * 6_000_u128;
                let rounded = num.saturating_add(den / 2) / den;
                return Tick(rounded.min(u128::from(u64::MAX)) as u64);
            }
        }
        let seconds = sample.as_u64() as f64 / f64::from(self.sample_rate);
        self.seconds_to_tick(seconds)
    }

    pub fn bar_beat_to_sample(&self, pos: BarBeat) -> Result<SamplePos, CoreError> {
        let tick = self.bar_beat_to_tick(pos)?;
        Ok(self.tick_to_sample(tick))
    }

    #[must_use]
    pub fn sample_to_bar_beat(&self, sample: SamplePos) -> BarBeat {
        let tick = self.sample_to_tick(sample);
        self.tick_to_bar_beat(tick)
    }
}

impl Default for TempoMap {
    fn default() -> Self {
        let points = vec![TempoPoint {
            tick: Tick::ZERO,
            bar: 1,
            bpm: DEFAULT_BPM,
            time_signature: TimeSignature::COMMON_4_4,
        }];
        let segments = Self::compile_segments(DEFAULT_PPQ, &points);
        Self {
            ppq: DEFAULT_PPQ,
            sample_rate: DEFAULT_SAMPLE_RATE,
            points,
            segments,
        }
    }
}
