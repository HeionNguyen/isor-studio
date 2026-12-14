use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use isor_core::{AssetId, ClipId, MAX_SAMPLE_RATE, MIN_SAMPLE_RATE, TempoMap, Tick, TrackId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::format::{FormatError, MAX_GAIN_DB, MIN_GAIN_DB, round_db_f32, validate_f32_range};

/// Canonical 4-level multi-resolution waveform mipmap decimation factors (`frames / bucket`).
pub const CANONICAL_MIPMAP_FACTORS: [u32; 4] = [64, 256, 1024, 4096];

/// Monotonically increasing identifier for asynchronous media import/export jobs.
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
pub struct JobId(pub u64);

impl JobId {
    /// First valid non-zero job identifier (`1`).
    pub const FIRST: Self = Self(1);

    #[must_use]
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    #[must_use]
    pub const fn as_u64(self) -> u64 {
        self.0
    }

    #[must_use]
    pub const fn next(self) -> Self {
        Self(self.0.saturating_add(1))
    }
}

impl fmt::Display for JobId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "job-{}", self.0)
    }
}

/// Validates that `asset_id` conforms to `"sha256-<64 lowercase ASCII hex>"`,
/// returning the 64-character hex digest slice on success.
pub fn validate_sha256_asset_id(asset_id: &AssetId) -> Result<&str, FormatError> {
    let raw = asset_id.as_str();
    let Some(hex) = raw.strip_prefix("sha256-") else {
        return Err(FormatError::InvalidAudioAssetHash(raw.to_owned()));
    };
    if hex.len() != 64 || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(FormatError::InvalidAudioAssetHash(raw.to_owned()));
    }
    Ok(hex)
}

#[inline]
fn canonical_f32(v: f32) -> f32 {
    if v == 0.0 { 0.0 } else { v }
}

#[inline]
fn sanitize_sample(sample: f32) -> f32 {
    if sample.is_finite() {
        canonical_f32(sample.clamp(-1.0, 1.0))
    } else {
        0.0
    }
}

pub(crate) fn validate_sample_rate(
    field: &'static str,
    sample_rate: u32,
) -> Result<(), FormatError> {
    if !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&sample_rate) {
        return Err(FormatError::OutOfRange {
            field,
            value: f64::from(sample_rate),
            min: f64::from(MIN_SAMPLE_RATE),
            max: f64::from(MAX_SAMPLE_RATE),
        });
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 1. Multi-Resolution Waveform Mipmaps & Planar Decoded Audio Buffers
// ---------------------------------------------------------------------------

#[derive(Copy, Clone, Debug, Deserialize)]
struct RawWaveformPeakBucket {
    min: f32,
    max: f32,
    rms: f32,
}

/// Single peak + RMS envelope bucket covering a fixed window of PCM frames.
#[derive(Copy, Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawWaveformPeakBucket")]
pub struct WaveformPeakBucket {
    pub min: f32,
    pub max: f32,
    pub rms: f32,
}

impl WaveformPeakBucket {
    /// Silent zero-amplitude envelope bucket.
    pub const SILENCE: Self = Self {
        min: 0.0,
        max: 0.0,
        rms: 0.0,
    };

    pub fn new(min: f32, max: f32, rms: f32) -> Result<Self, FormatError> {
        let bucket = Self {
            min: canonical_f32(min),
            max: canonical_f32(max),
            rms: canonical_f32(rms),
        };
        bucket.validate()?;
        Ok(bucket)
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        if !self.min.is_finite() || !self.max.is_finite() || !self.rms.is_finite() {
            return Err(FormatError::InvalidWaveformMipmap(
                "peak bucket values must be finite",
            ));
        }
        if !(-1.0..=1.0).contains(&self.min) || !(-1.0..=1.0).contains(&self.max) {
            return Err(FormatError::InvalidWaveformMipmap(
                "peak bucket min/max must lie within [-1.0, 1.0]",
            ));
        }
        if self.min > self.max {
            return Err(FormatError::InvalidWaveformMipmap(
                "peak bucket min must be <= max",
            ));
        }
        if !(0.0..=1.0).contains(&self.rms) {
            return Err(FormatError::InvalidWaveformMipmap(
                "peak bucket rms must lie within [0.0, 1.0]",
            ));
        }
        Ok(())
    }
}

impl TryFrom<RawWaveformPeakBucket> for WaveformPeakBucket {
    type Error = FormatError;

    fn try_from(raw: RawWaveformPeakBucket) -> Result<Self, Self::Error> {
        Self::new(raw.min, raw.max, raw.rms)
    }
}

#[derive(Clone, Debug, Deserialize)]
struct RawWaveformMipmapLevel {
    frames_per_bucket: u32,
    left: Vec<WaveformPeakBucket>,
    right: Vec<WaveformPeakBucket>,
}

/// One decimation level of a stereo/mono [`WaveformMipmap`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawWaveformMipmapLevel")]
pub struct WaveformMipmapLevel {
    pub frames_per_bucket: u32,
    pub left: Arc<[WaveformPeakBucket]>,
    pub right: Arc<[WaveformPeakBucket]>,
}

impl WaveformMipmapLevel {
    pub fn new(
        frames_per_bucket: u32,
        left: Arc<[WaveformPeakBucket]>,
        right: Arc<[WaveformPeakBucket]>,
    ) -> Result<Self, FormatError> {
        let level = Self {
            frames_per_bucket,
            left,
            right,
        };
        level.validate()?;
        Ok(level)
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        if self.frames_per_bucket == 0 {
            return Err(FormatError::InvalidWaveformMipmap(
                "frames_per_bucket must be > 0",
            ));
        }
        if self.left.is_empty() {
            return Err(FormatError::InvalidWaveformMipmap(
                "mipmap level buckets must not be empty",
            ));
        }
        if self.left.len() != self.right.len() {
            return Err(FormatError::InvalidWaveformMipmap(
                "left and right channel bucket counts must match",
            ));
        }
        for bucket in self.left.iter() {
            bucket.validate()?;
        }
        if !Arc::ptr_eq(&self.left, &self.right) {
            for bucket in self.right.iter() {
                bucket.validate()?;
            }
        }
        Ok(())
    }

    #[must_use]
    pub fn bucket_count(&self) -> usize {
        self.left.len()
    }
}

impl TryFrom<RawWaveformMipmapLevel> for WaveformMipmapLevel {
    type Error = FormatError;

    fn try_from(raw: RawWaveformMipmapLevel) -> Result<Self, Self::Error> {
        Self::new(
            raw.frames_per_bucket,
            Arc::from(raw.left),
            Arc::from(raw.right),
        )
    }
}

#[derive(Copy, Clone)]
struct BucketAccum {
    min: f32,
    max: f32,
    sum_sq: f64,
    count: u64,
}

impl BucketAccum {
    fn to_bucket(self) -> WaveformPeakBucket {
        if self.count == 0 {
            return WaveformPeakBucket::SILENCE;
        }
        let rms = (self.sum_sq / (self.count as f64)).sqrt().clamp(0.0, 1.0) as f32;
        WaveformPeakBucket {
            min: canonical_f32(self.min),
            max: canonical_f32(self.max),
            rms: canonical_f32(rms),
        }
    }
}

fn build_channel_pyramid(samples: &[f32]) -> [Arc<[WaveformPeakBucket]>; 4] {
    let base_factor = CANONICAL_MIPMAP_FACTORS[0] as usize;
    let base_count = samples.len().div_ceil(base_factor);
    let mut prev_accum = Vec::with_capacity(base_count);
    let mut base_buckets = Vec::with_capacity(base_count);

    for chunk in samples.chunks(base_factor) {
        let mut min_v = f32::INFINITY;
        let mut max_v = f32::NEG_INFINITY;
        let mut sum_sq = 0.0_f64;
        for &raw in chunk {
            let s = sanitize_sample(raw);
            if s < min_v {
                min_v = s;
            }
            if s > max_v {
                max_v = s;
            }
            sum_sq += f64::from(s) * f64::from(s);
        }
        let acc = BucketAccum {
            min: min_v,
            max: max_v,
            sum_sq,
            count: chunk.len() as u64,
        };
        base_buckets.push(acc.to_bucket());
        prev_accum.push(acc);
    }

    let level0: Arc<[WaveformPeakBucket]> = Arc::from(base_buckets);

    let mut derived: [Option<Arc<[WaveformPeakBucket]>>; 3] = [None, None, None];
    for slot in &mut derived {
        let next_len = prev_accum.len().div_ceil(4);
        let mut next_accum = Vec::with_capacity(next_len);
        let mut next_buckets = Vec::with_capacity(next_len);
        for group in prev_accum.chunks(4) {
            let mut min_v = f32::INFINITY;
            let mut max_v = f32::NEG_INFINITY;
            let mut sum_sq = 0.0_f64;
            let mut count = 0_u64;
            for acc in group {
                if acc.min < min_v {
                    min_v = acc.min;
                }
                if acc.max > max_v {
                    max_v = acc.max;
                }
                sum_sq += acc.sum_sq;
                count = count.saturating_add(acc.count);
            }
            let merged = BucketAccum {
                min: min_v,
                max: max_v,
                sum_sq,
                count,
            };
            next_buckets.push(merged.to_bucket());
            next_accum.push(merged);
        }
        *slot = Some(Arc::from(next_buckets));
        prev_accum = next_accum;
    }

    let [l1, l2, l3] = derived;
    [
        level0,
        l1.unwrap_or_else(|| Arc::from([])),
        l2.unwrap_or_else(|| Arc::from([])),
        l3.unwrap_or_else(|| Arc::from([])),
    ]
}

fn aggregate_bucket_slice(buckets: &[WaveformPeakBucket]) -> WaveformPeakBucket {
    if buckets.is_empty() {
        return WaveformPeakBucket::SILENCE;
    }
    let mut min_v = f32::INFINITY;
    let mut max_v = f32::NEG_INFINITY;
    let mut sum_sq = 0.0_f64;
    for b in buckets {
        if b.min < min_v {
            min_v = b.min;
        }
        if b.max > max_v {
            max_v = b.max;
        }
        sum_sq += f64::from(b.rms) * f64::from(b.rms);
    }
    let rms = (sum_sq / (buckets.len() as f64)).sqrt().clamp(0.0, 1.0) as f32;
    WaveformPeakBucket {
        min: canonical_f32(min_v),
        max: canonical_f32(max_v),
        rms: canonical_f32(rms),
    }
}

#[derive(Clone, Debug, Deserialize)]
struct RawWaveformMipmap {
    asset_id: AssetId,
    sample_rate: u32,
    channels: u8,
    total_frames: u64,
    #[serde(default)]
    levels: Vec<WaveformMipmapLevel>,
}

/// Immutable multi-resolution peak/RMS pyramid for `O(1)` zoom-adaptive GPUI waveform rendering.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawWaveformMipmap")]
pub struct WaveformMipmap {
    pub asset_id: AssetId,
    pub sample_rate: u32,
    pub channels: u8,
    pub total_frames: u64,
    pub levels: Arc<[WaveformMipmapLevel]>,
}

impl WaveformMipmap {
    pub fn new(
        asset_id: AssetId,
        sample_rate: u32,
        channels: u8,
        total_frames: u64,
        levels: Arc<[WaveformMipmapLevel]>,
    ) -> Result<Self, FormatError> {
        let mipmap = Self {
            asset_id,
            sample_rate,
            channels,
            total_frames,
            levels,
        };
        mipmap.validate()?;
        Ok(mipmap)
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        let _ = validate_sha256_asset_id(&self.asset_id)?;
        validate_sample_rate("waveform.sample_rate", self.sample_rate)?;
        if self.channels != 1 && self.channels != 2 {
            return Err(FormatError::OutOfRange {
                field: "waveform.channels",
                value: f64::from(self.channels),
                min: 1.0,
                max: 2.0,
            });
        }
        if self.total_frames == 0 {
            if !self.levels.is_empty() {
                return Err(FormatError::InvalidWaveformMipmap(
                    "empty waveform (total_frames == 0) must not contain mipmap levels",
                ));
            }
            return Ok(());
        }
        if self.levels.is_empty() {
            return Err(FormatError::InvalidWaveformMipmap(
                "non-empty waveform must contain at least one mipmap level",
            ));
        }
        for level in self.levels.iter() {
            level.validate()?;
        }
        for pair in self.levels.windows(2) {
            if pair[0].frames_per_bucket >= pair[1].frames_per_bucket {
                return Err(FormatError::InvalidWaveformMipmap(
                    "mipmap levels must be sorted strictly ascending by frames_per_bucket",
                ));
            }
        }
        Ok(())
    }

    /// Builds a 4-level `[64, 256, 1024, 4096]` waveform mipmap pyramid in `O(N)` time.
    ///
    /// Non-finite samples are sanitized to `0.0` and out-of-range amplitudes are clamped to
    /// `[-1.0, 1.0]`. When `right` is `None`, `channels == 1` and right-channel buckets share
    /// the same `Arc` allocation as `left`.
    pub fn from_planar_f32(
        asset_id: AssetId,
        sample_rate: u32,
        left: &[f32],
        right: Option<&[f32]>,
    ) -> Result<Self, FormatError> {
        let _ = validate_sha256_asset_id(&asset_id)?;
        validate_sample_rate("waveform.sample_rate", sample_rate)?;
        if let Some(r) = right
            && r.len() != left.len()
        {
            return Err(FormatError::InvalidWaveformMipmap(
                "left and right planar buffers must have identical frame lengths",
            ));
        }
        let channels = if right.is_some() { 2 } else { 1 };
        let total_frames = left.len() as u64;
        if total_frames == 0 {
            return Ok(Self {
                asset_id,
                sample_rate,
                channels,
                total_frames: 0,
                levels: Arc::from([]),
            });
        }

        let left_levels = build_channel_pyramid(left);
        let right_levels = match right {
            Some(r) => build_channel_pyramid(r),
            None => [
                Arc::clone(&left_levels[0]),
                Arc::clone(&left_levels[1]),
                Arc::clone(&left_levels[2]),
                Arc::clone(&left_levels[3]),
            ],
        };

        let mut levels = Vec::with_capacity(CANONICAL_MIPMAP_FACTORS.len());
        for (idx, &factor) in CANONICAL_MIPMAP_FACTORS.iter().enumerate() {
            levels.push(WaveformMipmapLevel {
                frames_per_bucket: factor,
                left: Arc::clone(&left_levels[idx]),
                right: Arc::clone(&right_levels[idx]),
            });
        }

        Ok(Self {
            asset_id,
            sample_rate,
            channels,
            total_frames,
            levels: Arc::from(levels),
        })
    }

    /// Selects the optimal mipmap level for a horizontal zoom density of `frames_per_pixel`.
    ///
    /// Returns the coarsest level whose `frames_per_bucket <= frames_per_pixel.max(1.0)`
    /// (guaranteeing `O(1)` bucket reads per pixel column while never undersampling), falling
    /// back to level `0` when zoomed below `64` frames/px and to the coarsest level when zoomed
    /// beyond `4096` frames/px.
    #[must_use]
    pub fn select_level(&self, frames_per_pixel: f64) -> Option<&WaveformMipmapLevel> {
        if self.levels.is_empty() {
            return None;
        }
        let target = if frames_per_pixel.is_finite() {
            frames_per_pixel.max(1.0)
        } else {
            1.0
        };
        self.levels
            .iter()
            .rfind(|lvl| f64::from(lvl.frames_per_bucket) <= target)
            .or_else(|| self.levels.first())
    }

    /// Aggregates `(left_env, right_env)` across `[start_frame, end_frame)` using `select_level`
    /// so GPUI paints each horizontal pixel column in `O(1)` bucket reads.
    #[must_use]
    pub fn sample_column_envelope(
        &self,
        start_frame: u64,
        end_frame: u64,
    ) -> (WaveformPeakBucket, WaveformPeakBucket) {
        if self.total_frames == 0
            || self.levels.is_empty()
            || start_frame >= self.total_frames
            || end_frame <= start_frame
        {
            return (WaveformPeakBucket::SILENCE, WaveformPeakBucket::SILENCE);
        }
        let clamped_end = end_frame.min(self.total_frames);
        let span = clamped_end.saturating_sub(start_frame).max(1);
        let Some(level) = self.select_level(span as f64) else {
            return (WaveformPeakBucket::SILENCE, WaveformPeakBucket::SILENCE);
        };
        let fpb = u64::from(level.frames_per_bucket);
        let first_idx = (start_frame / fpb) as usize;
        if first_idx >= level.left.len() {
            return (WaveformPeakBucket::SILENCE, WaveformPeakBucket::SILENCE);
        }
        let last_idx = (((clamped_end - 1) / fpb) as usize).min(level.left.len() - 1);
        let left_env = aggregate_bucket_slice(&level.left[first_idx..=last_idx]);
        let right_env = if Arc::ptr_eq(&level.left, &level.right) {
            left_env
        } else {
            aggregate_bucket_slice(&level.right[first_idx..=last_idx])
        };
        (left_env, right_env)
    }
}

impl TryFrom<RawWaveformMipmap> for WaveformMipmap {
    type Error = FormatError;

    fn try_from(raw: RawWaveformMipmap) -> Result<Self, Self::Error> {
        Self::new(
            raw.asset_id,
            raw.sample_rate,
            raw.channels,
            raw.total_frames,
            Arc::from(raw.levels),
        )
    }
}

/// Runtime `Arc`-shared planar `f32` PCM audio buffer for zero-copy RT playback and mipmap generation.
#[derive(Clone, Debug, PartialEq)]
pub struct DecodedAudioBuffer {
    pub sample_rate: u32,
    pub channels: u8,
    pub left: Arc<[f32]>,
    pub right: Arc<[f32]>,
}

impl DecodedAudioBuffer {
    pub fn new_stereo(
        sample_rate: u32,
        left: impl Into<Arc<[f32]>>,
        right: impl Into<Arc<[f32]>>,
    ) -> Result<Self, FormatError> {
        validate_sample_rate("audio_buffer.sample_rate", sample_rate)?;
        let left = left.into();
        let right = right.into();
        if left.len() != right.len() {
            return Err(FormatError::InvalidWaveformMipmap(
                "stereo DecodedAudioBuffer left and right lengths must match",
            ));
        }
        Ok(Self {
            sample_rate,
            channels: 2,
            left,
            right,
        })
    }

    pub fn new_mono(sample_rate: u32, mono: impl Into<Arc<[f32]>>) -> Result<Self, FormatError> {
        validate_sample_rate("audio_buffer.sample_rate", sample_rate)?;
        let left = mono.into();
        let right = Arc::clone(&left);
        Ok(Self {
            sample_rate,
            channels: 1,
            left,
            right,
        })
    }

    #[must_use]
    pub fn frame_len(&self) -> u64 {
        self.left.len() as u64
    }
}

// ---------------------------------------------------------------------------
// 2. Audio Clip Snapshot
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Deserialize)]
struct RawAudioClipSnapshot {
    id: ClipId,
    name: Arc<str>,
    asset_id: AssetId,
    start_tick: Tick,
    duration_frames: u64,
    #[serde(default)]
    source_offset_frames: u64,
    sample_rate: u32,
    #[serde(default)]
    gain_db: f32,
    #[serde(default)]
    fade_in_frames: u64,
    #[serde(default)]
    fade_out_frames: u64,
}

/// Immutable timeline audio clip with persisted domain metadata and zero-copy runtime waveform/PCM handles.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(try_from = "RawAudioClipSnapshot")]
pub struct AudioClipSnapshot {
    pub id: ClipId,
    pub name: Arc<str>,
    pub asset_id: AssetId,
    pub start_tick: Tick,
    pub duration_frames: u64,
    #[serde(default)]
    pub source_offset_frames: u64,
    pub sample_rate: u32,
    #[serde(default)]
    pub gain_db: f32,
    #[serde(default)]
    pub fade_in_frames: u64,
    #[serde(default)]
    pub fade_out_frames: u64,
    #[serde(skip)]
    pub waveform: Option<Arc<WaveformMipmap>>,
    #[serde(skip)]
    pub audio_buffer: Option<Arc<DecodedAudioBuffer>>,
}

impl PartialEq for AudioClipSnapshot {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.name == other.name
            && self.asset_id == other.asset_id
            && self.start_tick == other.start_tick
            && self.duration_frames == other.duration_frames
            && self.source_offset_frames == other.source_offset_frames
            && self.sample_rate == other.sample_rate
            && self.gain_db == other.gain_db
            && self.fade_in_frames == other.fade_in_frames
            && self.fade_out_frames == other.fade_out_frames
    }
}

impl AudioClipSnapshot {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: ClipId,
        name: impl Into<Arc<str>>,
        asset_id: AssetId,
        start_tick: Tick,
        duration_frames: u64,
        source_offset_frames: u64,
        sample_rate: u32,
        gain_db: f32,
        fade_in_frames: u64,
        fade_out_frames: u64,
    ) -> Result<Self, FormatError> {
        let name_arc = name.into();
        let trimmed = name_arc.trim();
        if trimmed.is_empty() {
            return Err(FormatError::EmptyField {
                field: "audio_clip.name",
            });
        }
        let normalized_name: Arc<str> = if trimmed.len() == name_arc.len() {
            name_arc
        } else {
            Arc::from(trimmed)
        };
        let _ = validate_sha256_asset_id(&asset_id)?;
        if duration_frames == 0 {
            return Err(FormatError::OutOfRange {
                field: "audio_clip.duration_frames",
                value: 0.0,
                min: 1.0,
                max: u64::MAX as f64,
            });
        }
        validate_sample_rate("audio_clip.sample_rate", sample_rate)?;
        validate_f32_range("audio_clip.gain_db", gain_db, MIN_GAIN_DB, MAX_GAIN_DB)?;
        if fade_in_frames.saturating_add(fade_out_frames) > duration_frames {
            return Err(FormatError::OutOfRange {
                field: "audio_clip.fade_frames",
                value: fade_in_frames.saturating_add(fade_out_frames) as f64,
                min: 0.0,
                max: duration_frames as f64,
            });
        }
        Ok(Self {
            id,
            name: normalized_name,
            asset_id,
            start_tick,
            duration_frames,
            source_offset_frames,
            sample_rate,
            gain_db: round_db_f32(gain_db),
            fade_in_frames,
            fade_out_frames,
            waveform: None,
            audio_buffer: None,
        })
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        let _ = Self::new(
            self.id.clone(),
            Arc::clone(&self.name),
            self.asset_id.clone(),
            self.start_tick,
            self.duration_frames,
            self.source_offset_frames,
            self.sample_rate,
            self.gain_db,
            self.fade_in_frames,
            self.fade_out_frames,
        )?;
        if let Some(ref wf) = self.waveform {
            wf.validate()?;
        }
        Ok(())
    }

    #[must_use]
    pub fn with_waveform(mut self, waveform: Arc<WaveformMipmap>) -> Self {
        self.waveform = Some(waveform);
        self
    }

    #[must_use]
    pub fn with_audio_buffer(mut self, audio_buffer: Arc<DecodedAudioBuffer>) -> Self {
        self.audio_buffer = Some(audio_buffer);
        self
    }

    /// Computes clip duration in musical ticks relative to `tempo_map`, returning at least `1`.
    #[must_use]
    pub fn duration_ticks(&self, tempo_map: &TempoMap) -> u64 {
        let target_sr = u128::from(tempo_map.sample_rate().max(1));
        let src_sr = u128::from(self.sample_rate.max(1));
        let rescaled_frames = if target_sr == src_sr {
            self.duration_frames
        } else {
            let num = u128::from(self.duration_frames).saturating_mul(target_sr);
            let rounded = num.saturating_add(src_sr / 2) / src_sr;
            rounded.min(u128::from(u64::MAX)) as u64
        };
        let start_sample = tempo_map.tick_to_sample(self.start_tick);
        let end_sample = start_sample.saturating_add(rescaled_frames);
        let end_tick = tempo_map.sample_to_tick(end_sample);
        end_tick
            .as_u64()
            .saturating_sub(self.start_tick.as_u64())
            .max(1)
    }

    /// Exclusive end tick on the timeline under `tempo_map`.
    #[must_use]
    pub fn end_tick(&self, tempo_map: &TempoMap) -> Tick {
        self.start_tick
            .saturating_add(self.duration_ticks(tempo_map))
    }
}

impl TryFrom<RawAudioClipSnapshot> for AudioClipSnapshot {
    type Error = FormatError;

    fn try_from(raw: RawAudioClipSnapshot) -> Result<Self, Self::Error> {
        Self::new(
            raw.id,
            raw.name,
            raw.asset_id,
            raw.start_tick,
            raw.duration_frames,
            raw.source_offset_frames,
            raw.sample_rate,
            raw.gain_db,
            raw.fade_in_frames,
            raw.fade_out_frames,
        )
    }
}

// ---------------------------------------------------------------------------
// 3. Import / Export Jobs & Progress Reporting
// ---------------------------------------------------------------------------

/// Supported external media formats for Drag-and-Drop and File Import.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportMediaKind {
    AudioWav,
    AudioFlac,
    AudioMp3,
    MidiSmf,
}

impl ImportMediaKind {
    /// Detects media format from a file path extension (ASCII case-insensitive).
    pub fn detect_from_path(path: &Path) -> Result<Self, FormatError> {
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            return Err(FormatError::UnsupportedMediaExtension(
                path.display().to_string(),
            ));
        };
        if ext.eq_ignore_ascii_case("wav") {
            Ok(Self::AudioWav)
        } else if ext.eq_ignore_ascii_case("flac") {
            Ok(Self::AudioFlac)
        } else if ext.eq_ignore_ascii_case("mp3") {
            Ok(Self::AudioMp3)
        } else if ext.eq_ignore_ascii_case("mid") || ext.eq_ignore_ascii_case("midi") {
            Ok(Self::MidiSmf)
        } else {
            Err(FormatError::UnsupportedMediaExtension(ext.to_owned()))
        }
    }

    #[must_use]
    pub const fn is_audio(self) -> bool {
        !matches!(self, Self::MidiSmf)
    }

    #[must_use]
    pub const fn is_midi(self) -> bool {
        matches!(self, Self::MidiSmf)
    }
}

#[derive(Clone, Debug, Deserialize)]
struct RawImportJob {
    job_id: JobId,
    source_path: PathBuf,
    #[serde(default)]
    target_track_id: Option<TrackId>,
    #[serde(default)]
    place_at_tick: Tick,
}

/// Request to decode, resample/compile, and place an audio or MIDI file onto the timeline.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawImportJob")]
pub struct ImportJob {
    pub job_id: JobId,
    pub source_path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_track_id: Option<TrackId>,
    #[serde(default)]
    pub place_at_tick: Tick,
}

impl ImportJob {
    pub fn new(
        job_id: JobId,
        source_path: impl Into<PathBuf>,
        target_track_id: Option<TrackId>,
        place_at_tick: Tick,
    ) -> Result<Self, FormatError> {
        let job = Self {
            job_id,
            source_path: source_path.into(),
            target_track_id,
            place_at_tick,
        };
        job.validate()?;
        Ok(job)
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        if self.job_id.as_u64() == 0 {
            return Err(FormatError::InvalidJobSpec("import job_id must be >= 1"));
        }
        if self.source_path.as_os_str().is_empty()
            || self
                .source_path
                .to_str()
                .is_some_and(|s| s.trim().is_empty())
        {
            return Err(FormatError::EmptyField {
                field: "import_job.source_path",
            });
        }
        let _ = ImportMediaKind::detect_from_path(&self.source_path)?;
        Ok(())
    }

    pub fn media_kind(&self) -> Result<ImportMediaKind, FormatError> {
        ImportMediaKind::detect_from_path(&self.source_path)
    }
}

impl TryFrom<RawImportJob> for ImportJob {
    type Error = FormatError;

    fn try_from(raw: RawImportJob) -> Result<Self, Self::Error> {
        Self::new(
            raw.job_id,
            raw.source_path,
            raw.target_track_id,
            raw.place_at_tick,
        )
    }
}

/// Supported WAV encoding sample formats for Master and Multitrack Stems export.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WavBitDepth {
    #[default]
    Pcm24,
    Float32,
}

impl WavBitDepth {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Pcm24 => "24-bit PCM",
            Self::Float32 => "32-bit Float",
        }
    }

    #[must_use]
    pub const fn bits_per_sample(self) -> u16 {
        match self {
            Self::Pcm24 => 24,
            Self::Float32 => 32,
        }
    }
}

/// Target artifact format for offline rendering and Standard MIDI export.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportFormat {
    MasterWav {
        bit_depth: WavBitDepth,
    },
    MasterFlac24,
    StemsWav {
        bit_depth: WavBitDepth,
        include_master_bus: bool,
    },
    StandardMidiFormat1,
}

#[derive(Copy, Clone, Debug, Deserialize)]
struct RawExportBarRange {
    start_bar: u32,
    end_bar_exclusive: u32,
}

/// 1-indexed inclusive-start, exclusive-end bar span for offline export (`start_bar >= 1`).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "RawExportBarRange")]
pub struct ExportBarRange {
    pub start_bar: u32,
    pub end_bar_exclusive: u32,
}

impl ExportBarRange {
    pub fn new(start_bar: u32, end_bar_exclusive: u32) -> Result<Self, FormatError> {
        if start_bar == 0 || end_bar_exclusive <= start_bar {
            return Err(FormatError::InvalidJobSpec(
                "export bar_range requires start_bar >= 1 and end_bar_exclusive > start_bar",
            ));
        }
        Ok(Self {
            start_bar,
            end_bar_exclusive,
        })
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        let _ = Self::new(self.start_bar, self.end_bar_exclusive)?;
        Ok(())
    }
}

impl TryFrom<RawExportBarRange> for ExportBarRange {
    type Error = FormatError;

    fn try_from(raw: RawExportBarRange) -> Result<Self, Self::Error> {
        Self::new(raw.start_bar, raw.end_bar_exclusive)
    }
}

#[derive(Clone, Debug, Deserialize)]
struct RawExportJob {
    job_id: JobId,
    format: ExportFormat,
    output_path: PathBuf,
    sample_rate: u32,
    #[serde(default)]
    bar_range: Option<ExportBarRange>,
}

/// Request to render offline Master WAV/FLAC, Multitrack Stems WAV, or Standard MIDI Format 1.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawExportJob")]
pub struct ExportJob {
    pub job_id: JobId,
    pub format: ExportFormat,
    pub output_path: PathBuf,
    pub sample_rate: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bar_range: Option<ExportBarRange>,
}

impl ExportJob {
    pub fn new(
        job_id: JobId,
        format: ExportFormat,
        output_path: impl Into<PathBuf>,
        sample_rate: u32,
        bar_range: Option<ExportBarRange>,
    ) -> Result<Self, FormatError> {
        let job = Self {
            job_id,
            format,
            output_path: output_path.into(),
            sample_rate,
            bar_range,
        };
        job.validate()?;
        Ok(job)
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        if self.job_id.as_u64() == 0 {
            return Err(FormatError::InvalidJobSpec("export job_id must be >= 1"));
        }
        if self.output_path.as_os_str().is_empty()
            || self
                .output_path
                .to_str()
                .is_some_and(|s| s.trim().is_empty())
        {
            return Err(FormatError::EmptyField {
                field: "export_job.output_path",
            });
        }
        validate_sample_rate("export_job.sample_rate", self.sample_rate)?;
        if let Some(range) = self.bar_range {
            range.validate()?;
        }
        Ok(())
    }
}

impl TryFrom<RawExportJob> for ExportJob {
    type Error = FormatError;

    fn try_from(raw: RawExportJob) -> Result<Self, Self::Error> {
        Self::new(
            raw.job_id,
            raw.format,
            raw.output_path,
            raw.sample_rate,
            raw.bar_range,
        )
    }
}

/// Formats a deterministic multitrack stem filename `<NN>_<sanitized_snake_track_name>.wav`.
///
/// Example: `format_stem_filename(1, "BoomBap Kit") == "01_boombap_kit.wav"`.
#[must_use]
pub fn format_stem_filename(one_based_index: usize, track_name: &str) -> String {
    let idx = one_based_index.max(1);
    let mut slug = String::with_capacity(track_name.len());
    let mut prev_underscore = true;
    for ch in track_name.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_underscore = false;
        } else if !prev_underscore {
            slug.push('_');
            prev_underscore = true;
        }
    }
    while slug.ends_with('_') {
        slug.pop();
    }
    if slug.is_empty() {
        slug.push_str("track");
    }
    format!("{idx:02}_{slug}.wav")
}

/// High-level category of a background media job.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobKind {
    Import,
    Export,
}

/// Lifecycle state of an asynchronous media job.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Running,
    Completed,
    Cancelled,
    Failed,
}

/// Fine-grained processing stage for UI progress readouts.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStage {
    Queued,
    Decoding,
    Resampling,
    BuildingMipmap,
    CompilingMidi,
    RenderingAudio,
    EncodingOutput,
    Completed,
    Cancelled,
    Failed,
}

fn is_empty_path_arc_slice(paths: &Arc<[PathBuf]>) -> bool {
    paths.is_empty()
}

#[derive(Clone, Debug, Deserialize)]
struct RawJobProgress {
    job_id: JobId,
    kind: JobKind,
    status: JobStatus,
    stage: JobStage,
    completed_units: u64,
    total_units: u64,
    fraction: f32,
    message: Arc<str>,
    #[serde(default)]
    output_paths: Vec<PathBuf>,
}

/// Immutable progress update published via `BackendEvent::JobProgressUpdated`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawJobProgress")]
pub struct JobProgress {
    pub job_id: JobId,
    pub kind: JobKind,
    pub status: JobStatus,
    pub stage: JobStage,
    pub completed_units: u64,
    pub total_units: u64,
    pub fraction: f32,
    pub message: Arc<str>,
    #[serde(default, skip_serializing_if = "is_empty_path_arc_slice")]
    pub output_paths: Arc<[PathBuf]>,
}

impl JobProgress {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        job_id: JobId,
        kind: JobKind,
        status: JobStatus,
        stage: JobStage,
        completed_units: u64,
        total_units: u64,
        fraction: f32,
        message: impl Into<Arc<str>>,
        output_paths: impl Into<Arc<[PathBuf]>>,
    ) -> Result<Self, FormatError> {
        let message_arc = message.into();
        let trimmed = message_arc.trim();
        if trimmed.is_empty() {
            return Err(FormatError::EmptyField {
                field: "job_progress.message",
            });
        }
        let normalized_msg: Arc<str> = if trimmed.len() == message_arc.len() {
            message_arc
        } else {
            Arc::from(trimmed)
        };
        let progress = Self {
            job_id,
            kind,
            status,
            stage,
            completed_units,
            total_units,
            fraction: if status == JobStatus::Completed && (fraction - 1.0).abs() <= 1e-6 {
                1.0
            } else {
                canonical_f32(fraction)
            },
            message: normalized_msg,
            output_paths: output_paths.into(),
        };
        progress.validate()?;
        Ok(progress)
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        if self.job_id.as_u64() == 0 {
            return Err(FormatError::InvalidJobSpec(
                "job_progress job_id must be >= 1",
            ));
        }
        if self.completed_units > self.total_units {
            return Err(FormatError::InvalidJobSpec(
                "job_progress completed_units must be <= total_units",
            ));
        }
        if !self.fraction.is_finite() || !(0.0..=1.0).contains(&self.fraction) {
            return Err(FormatError::OutOfRange {
                field: "job_progress.fraction",
                value: f64::from(self.fraction),
                min: 0.0,
                max: 1.0,
            });
        }
        if self.status == JobStatus::Completed && (self.fraction - 1.0).abs() > 1e-6 {
            return Err(FormatError::InvalidJobSpec(
                "completed job_progress must report fraction == 1.0",
            ));
        }
        if self.message.trim().is_empty() {
            return Err(FormatError::EmptyField {
                field: "job_progress.message",
            });
        }
        Ok(())
    }

    #[must_use]
    pub const fn is_terminal(&self) -> bool {
        !matches!(self.status, JobStatus::Running)
    }
}

impl TryFrom<RawJobProgress> for JobProgress {
    type Error = FormatError;

    fn try_from(raw: RawJobProgress) -> Result<Self, Self::Error> {
        Self::new(
            raw.job_id,
            raw.kind,
            raw.status,
            raw.stage,
            raw.completed_units,
            raw.total_units,
            raw.fraction,
            raw.message,
            Arc::from(raw.output_paths),
        )
    }
}
