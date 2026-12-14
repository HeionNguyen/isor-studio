use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path};
use std::sync::Arc;

use isor_core::{
    AssetId, BarBeat, ClipId, CoreError, DEFAULT_BPM, DEFAULT_PPQ, DeviceId, MAX_BPM, MAX_PPQ,
    MIN_BPM, PitchClass, Scale, ScaleMode, SectionId, Tick, TimeSignature, TrackId,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::catalog::{DRUM_PAD_COUNT, DrumPadBinding, validate_sha256_hex};
use crate::media::{AudioClipSnapshot, validate_sample_rate, validate_sha256_asset_id};

use crate::rack::{
    CoreRackSpec, MacroBinding, MacroTargetDevice, MacroTargetRef, RESERVED_INSTRUMENT_DEVICE_ID,
    RackFxKind, RackFxSpec, RackInstrumentKind, RackInstrumentSpec,
};
use crate::snapshot::{
    AutomationLaneSnapshot, ChordEvent, IntoOptionalText, MasterBusSnapshot, SendRoute,
    SidechainRoute, SongSection, TrackKind,
};

/// Canonical `.isor/` TOML schema version for MVP (`M0`–`M3`).
pub const ISOR_SCHEMA_VERSION: u32 = 1;

/// Alias for [`ISOR_SCHEMA_VERSION`] used by asset and session manifests.
pub const CURRENT_SCHEMA_VERSION: u32 = ISOR_SCHEMA_VERSION;

/// Canonical filenames and subdirectories inside a `<name>.isor/` project bundle.
pub const SESSION_TOML_FILE: &str = "session.toml";
pub const MIXER_TOML_FILE: &str = "mixer.toml";
pub const SCORES_DIR: &str = "scores";
pub const RACKS_DIR: &str = "racks";
pub const ASSETS_DIR: &str = "assets";
pub const ASSETS_MANIFEST_FILE: &str = "manifest.toml";
pub const CACHE_DIR: &str = ".isor-cache";

/// Acoustic parameter bounds enforced across commands and `.isor/` TOML files.
pub const MIN_GAIN_DB: f32 = -96.0;
pub const MAX_GAIN_DB: f32 = 24.0;
pub const MIN_CEILING_DBTP: f32 = -24.0;
pub const MAX_CEILING_DBTP: f32 = 0.0;
pub const MIN_HPF_HZ: f32 = 10.0;
pub const MAX_HPF_HZ: f32 = 20_000.0;
pub const MIN_SIDECHAIN_DB: f32 = -60.0;
pub const MAX_SIDECHAIN_DB: f32 = 24.0;
pub const MIN_RELEASE_MS: f32 = 1.0;
pub const MAX_RELEASE_MS: f32 = 5_000.0;
pub const MAX_MACRO_SLOTS: u8 = 8;

/// True-peak warning threshold (`-0.3 dBTP`) above which acoustic clipping/headroom warnings fire.
pub const TRUE_PEAK_WARNING_THRESHOLD_DBTP: f32 = -0.3;

/// Lower frequency bound (`40 Hz`) of the low-end spectral masking analysis band.
pub const LOW_END_MASKING_MIN_HZ: u32 = 40;

/// Upper frequency bound (`160 Hz`) of the low-end spectral masking analysis band.
pub const LOW_END_MASKING_MAX_HZ: u32 = 160;

/// Validation and wire-format errors for `<name>.isor/` TOML DTOs.
#[derive(Clone, Debug, PartialEq, Error)]
pub enum FormatError {
    #[error(transparent)]
    Core(#[from] CoreError),

    #[error("unsupported .isor schema_version {found} (expected {ISOR_SCHEMA_VERSION})")]
    UnsupportedSchemaVersion { found: u32 },

    #[error("field '{field}' must not be empty")]
    EmptyField { field: &'static str },

    #[error("parameter '{field}' value {value} is out of valid range ({min}..={max})")]
    OutOfRange {
        field: &'static str,
        value: f64,
        min: f64,
        max: f64,
    },

    #[error("duplicate {kind} identifier '{id}'")]
    DuplicateId { kind: &'static str, id: String },

    #[error("section '{id}' invalid bar span (bar_start={bar_start}, length_bars={length_bars})")]
    InvalidSectionSpan {
        id: String,
        bar_start: u32,
        length_bars: u32,
    },

    #[error("overlapping arrangement sections '{first}' and '{second}' at bar {bar}")]
    OverlappingSections {
        first: String,
        second: String,
        bar: u32,
    },

    #[error("invalid chord event '{raw}': {reason}")]
    InvalidChordEvent { raw: String, reason: &'static str },

    #[error("duplicate chord event at position {0}")]
    DuplicateChordPosition(BarBeat),

    #[error("unsafe or invalid relative .isor path in '{field}': '{path}'")]
    InvalidRelativePath { field: &'static str, path: String },

    #[error("track '{0}' cannot route sidechain to itself")]
    SelfSidechain(String),

    #[error("invalid macro slot {0} (must be within 1..=8 and unique)")]
    InvalidMacroSlot(u8),

    #[error(
        "clip '{id}' has invalid bar/loop span (bar_start={bar_start}, length_bars={length_bars}, loop_bars={loop_bars:?})"
    )]
    InvalidClipSpan {
        id: String,
        bar_start: u32,
        length_bars: u32,
        loop_bars: Option<u32>,
    },

    #[error("overlapping MIDI clips '{first}' and '{second}' on track '{track_id}' at bar {bar}")]
    OverlappingClips {
        track_id: String,
        first: String,
        second: String,
        bar: u32,
    },

    #[error("non-MIDI track '{track_id}' ({kind:?}) cannot contain MIDI clips")]
    NonMidiTrackClips { track_id: String, kind: TrackKind },

    #[error("invalid 1-indexed score source span (line={line}, column={column}, length={length})")]
    InvalidScoreSpan { line: u32, column: u32, length: u32 },

    #[error("MIDI note velocity {0} out of valid range (1..=127)")]
    InvalidMidiVelocity(u8),

    #[error("MIDI note {0} duration_ticks must be >= 1")]
    ZeroNoteDuration(isor_core::NoteId),

    #[error("unknown or invalid rack device kind '{0}'")]
    UnknownCoreDeviceKind(String),

    #[error("rack FX device identifier '{0}' is reserved")]
    ReservedDeviceId(String),

    #[error("macro slot {slot} targets unknown FX device '{device}'")]
    UnknownMacroTargetDevice { slot: u8, device: String },

    #[error("cyclic sidechain routing detected via track '{track_id}' -> '{source_track_id}'")]
    CyclicSidechain {
        track_id: String,
        source_track_id: String,
    },

    #[error("track '{track_id}' routes sidechain from non-existent track '{source_track_id}'")]
    DanglingSidechain {
        track_id: String,
        source_track_id: String,
    },

    #[error("non-audio track '{track_id}' ({kind:?}) cannot contain audio clips")]
    NonAudioTrackClips { track_id: String, kind: TrackKind },

    #[error("invalid SHA-256 audio asset hash '{0}' (expected 'sha256-<64 lowercase hex>')")]
    InvalidAudioAssetHash(String),

    #[error("invalid waveform mipmap: {0}")]
    InvalidWaveformMipmap(&'static str),

    #[error("unsupported media file extension '{0}'")]
    UnsupportedMediaExtension(String),

    #[error("invalid media job specification: {0}")]
    InvalidJobSpec(&'static str),

    #[error("unknown Studio Crew role '{0}' (expected producer, composer, sound, or mixer)")]
    UnknownCrewRole(String),

    #[error("track '{0}' cannot route a mixer send to itself")]
    SelfSend(String),

    #[error("invalid tool argument '{field}': {reason}")]
    InvalidToolArguments {
        field: &'static str,
        reason: &'static str,
    },

    #[error("invalid MCP tool JSON schema: {0}")]
    InvalidJsonSchema(&'static str),

    #[error("invalid Musical Context Sieve payload: {0}")]
    InvalidMusicalSieve(&'static str),
}

/// Canonicalize `-0.0` to `0.0` and round BPM to `2` decimal places (`docs/04` §1).
#[must_use]
pub fn round_bpm(bpm: f64) -> f64 {
    let rounded = (bpm * 100.0).round() / 100.0;
    if rounded == 0.0 { 0.0 } else { rounded }
}

/// Canonicalize `-0.0` to `0.0` and round decibel/pan values to `2` decimal places (`docs/04` §1).
#[must_use]
pub fn round_db_f32(value: f32) -> f32 {
    let rounded = ((f64::from(value) * 100.0).round() / 100.0) as f32;
    if rounded == 0.0 { 0.0 } else { rounded }
}

/// Canonicalize `-0.0` to `0.0` and round normalized `f32` values to `4` decimal places (`docs/04` §1).
#[must_use]
pub fn round_norm_f32(value: f32) -> f32 {
    let rounded = ((f64::from(value) * 10_000.0).round() / 10_000.0) as f32;
    if rounded == 0.0 { 0.0 } else { rounded }
}

/// Canonicalize `-0.0` to `0.0` and round normalized `f64` values to `4` decimal places (`docs/04` §1).
#[must_use]
pub fn round_norm_f64(value: f64) -> f64 {
    let rounded = (value * 10_000.0).round() / 10_000.0;
    if rounded == 0.0 { 0.0 } else { rounded }
}

/// Validates that `raw` is a clean relative path inside `<name>.isor/` with no parent (`..`) or root components.
pub fn validate_relative_isor_path(raw: &str, field: &'static str) -> Result<(), FormatError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed != raw || raw.contains('\\') || raw.contains('\0') {
        return Err(FormatError::InvalidRelativePath {
            field,
            path: raw.to_owned(),
        });
    }
    let path = Path::new(raw);
    if path.is_absolute() {
        return Err(FormatError::InvalidRelativePath {
            field,
            path: raw.to_owned(),
        });
    }
    let mut has_normal = false;
    for comp in path.components() {
        match comp {
            Component::Normal(seg) if !seg.is_empty() => has_normal = true,
            _ => {
                return Err(FormatError::InvalidRelativePath {
                    field,
                    path: raw.to_owned(),
                });
            }
        }
    }
    if !has_normal {
        return Err(FormatError::InvalidRelativePath {
            field,
            path: raw.to_owned(),
        });
    }
    Ok(())
}

pub(crate) fn validate_f32_range(
    field: &'static str,
    value: f32,
    min: f32,
    max: f32,
) -> Result<(), FormatError> {
    if !value.is_finite() || !(min..=max).contains(&value) {
        return Err(FormatError::OutOfRange {
            field,
            value: f64::from(value),
            min: f64::from(min),
            max: f64::from(max),
        });
    }
    Ok(())
}

pub(crate) fn validate_f64_range(
    field: &'static str,
    value: f64,
    min: f64,
    max: f64,
) -> Result<(), FormatError> {
    if !value.is_finite() || !(min..=max).contains(&value) {
        return Err(FormatError::OutOfRange {
            field,
            value,
            min,
            max,
        });
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 1. `session.toml` DTOs (`docs/04-ISOR-FORMAT-AND-SCORE-DSL.md` §2.1)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Deserialize)]
struct RawKeySignatureTomlDto {
    root: String,
    mode: String,
    scale_lock: bool,
}

/// `[key_signature]` table in `session.toml`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawKeySignatureTomlDto")]
pub struct KeySignatureTomlDto {
    pub root: String,
    pub mode: ScaleMode,
    pub scale_lock: bool,
}

impl KeySignatureTomlDto {
    pub fn new(
        root: impl Into<String>,
        mode: ScaleMode,
        scale_lock: bool,
    ) -> Result<Self, FormatError> {
        let root_str = root.into();
        let trimmed = root_str.trim();
        let _ = PitchClass::parse(trimmed)?;
        Ok(Self {
            root: trimmed.to_owned(),
            mode,
            scale_lock,
        })
    }

    #[must_use]
    pub fn from_scale(scale: Scale) -> Self {
        Self {
            root: scale.root.sharp_name().to_owned(),
            mode: scale.mode,
            scale_lock: scale.scale_lock,
        }
    }

    pub fn to_scale(&self) -> Result<Scale, FormatError> {
        let root = PitchClass::parse(&self.root)?;
        Ok(Scale::new(root, self.mode, self.scale_lock))
    }
}

impl Default for KeySignatureTomlDto {
    fn default() -> Self {
        Self::from_scale(Scale::default())
    }
}

impl TryFrom<RawKeySignatureTomlDto> for KeySignatureTomlDto {
    type Error = FormatError;

    fn try_from(raw: RawKeySignatureTomlDto) -> Result<Self, Self::Error> {
        let mode = ScaleMode::from_name(&raw.mode)?;
        Self::new(raw.root, mode, raw.scale_lock)
    }
}

#[derive(Clone, Debug, Deserialize)]
struct RawSectionTomlDto {
    id: SectionId,
    name: String,
    bar_start: u32,
    length_bars: u32,
    color: String,
    #[serde(default)]
    energy_hint: Option<String>,
}

/// `[[sections]]` entry in `session.toml`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawSectionTomlDto")]
pub struct SectionTomlDto {
    pub id: SectionId,
    pub name: String,
    pub bar_start: u32,
    pub length_bars: u32,
    pub color: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub energy_hint: Option<String>,
}

impl SectionTomlDto {
    pub fn new(
        id: SectionId,
        name: impl Into<String>,
        bar_start: u32,
        length_bars: u32,
        color: impl Into<String>,
    ) -> Result<Self, FormatError> {
        let name = name.into();
        let color = color.into();
        if name.trim().is_empty() {
            return Err(FormatError::EmptyField {
                field: "sections.name",
            });
        }
        if color.trim().is_empty() {
            return Err(FormatError::EmptyField {
                field: "sections.color",
            });
        }
        if bar_start == 0
            || length_bars == 0
            || u64::from(bar_start).saturating_add(u64::from(length_bars)) - 1 > u64::from(u32::MAX)
        {
            return Err(FormatError::InvalidSectionSpan {
                id: id.to_string(),
                bar_start,
                length_bars,
            });
        }
        Ok(Self {
            id,
            name,
            bar_start,
            length_bars,
            color,
            energy_hint: None,
        })
    }

    pub fn with_energy_hint(
        mut self,
        energy_hint: impl IntoOptionalText,
    ) -> Result<Self, FormatError> {
        match energy_hint.into_optional_text() {
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return Err(FormatError::EmptyField {
                        field: "sections.energy_hint",
                    });
                }
                self.energy_hint = Some(trimmed.to_owned());
            }
            None => {
                self.energy_hint = None;
            }
        }
        Ok(self)
    }

    #[must_use]
    pub fn end_bar_exclusive(&self) -> u64 {
        u64::from(self.bar_start) + u64::from(self.length_bars)
    }

    pub fn to_song_section(&self) -> Result<SongSection, FormatError> {
        let sec = SongSection::new(
            self.id.clone(),
            self.name.as_str(),
            self.bar_start,
            self.length_bars,
            self.color.as_str(),
        )?;
        sec.with_energy_hint(self.energy_hint.as_ref())
    }

    #[must_use]
    pub fn from_song_section(sec: &SongSection) -> Self {
        Self {
            id: sec.id.clone(),
            name: sec.name.to_string(),
            bar_start: sec.bar_start,
            length_bars: sec.length_bars,
            color: sec.color.to_string(),
            energy_hint: sec.energy_hint.as_ref().map(|h| h.to_string()),
        }
    }
}

impl TryFrom<RawSectionTomlDto> for SectionTomlDto {
    type Error = FormatError;

    fn try_from(raw: RawSectionTomlDto) -> Result<Self, Self::Error> {
        let dto = Self::new(raw.id, raw.name, raw.bar_start, raw.length_bars, raw.color)?;
        dto.with_energy_hint(raw.energy_hint)
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
struct RawChordTrackTomlDto {
    #[serde(default)]
    events: Vec<String>,
}

/// `[chords]` table in `session.toml` (`events = ["1.1: Fm9", ...]`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawChordTrackTomlDto")]
pub struct ChordTrackTomlDto {
    #[serde(default)]
    pub events: Vec<String>,
}

impl TryFrom<RawChordTrackTomlDto> for ChordTrackTomlDto {
    type Error = FormatError;

    fn try_from(raw: RawChordTrackTomlDto) -> Result<Self, Self::Error> {
        let mut seen = BTreeSet::new();
        let mut normalized = Vec::with_capacity(raw.events.len());
        for entry in &raw.events {
            let parsed = ChordEvent::parse_wire(entry)?;
            if !seen.insert(parsed.position) {
                return Err(FormatError::DuplicateChordPosition(parsed.position));
            }
            normalized.push(parsed.to_wire_string());
        }
        Ok(Self { events: normalized })
    }
}

#[derive(Clone, Debug, Deserialize)]
struct RawAudioClipTomlDto {
    id: ClipId,
    name: String,
    asset_id: AssetId,
    start_tick: u64,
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

/// `[[tracks.audio_clips]]` entry in `session.toml`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawAudioClipTomlDto")]
pub struct AudioClipTomlDto {
    pub id: ClipId,
    pub name: String,
    pub asset_id: AssetId,
    pub start_tick: u64,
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
}

impl AudioClipTomlDto {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: ClipId,
        name: impl Into<String>,
        asset_id: AssetId,
        start_tick: u64,
        duration_frames: u64,
        source_offset_frames: u64,
        sample_rate: u32,
        gain_db: f32,
        fade_in_frames: u64,
        fade_out_frames: u64,
    ) -> Result<Self, FormatError> {
        let raw_name = name.into();
        let trimmed = raw_name.trim();
        if trimmed.is_empty() {
            return Err(FormatError::EmptyField {
                field: "audio_clips.name",
            });
        }
        let _ = validate_sha256_asset_id(&asset_id)?;
        if duration_frames == 0 {
            return Err(FormatError::OutOfRange {
                field: "audio_clips.duration_frames",
                value: 0.0,
                min: 1.0,
                max: u64::MAX as f64,
            });
        }
        validate_sample_rate("audio_clips.sample_rate", sample_rate)?;
        validate_f32_range("audio_clips.gain_db", gain_db, MIN_GAIN_DB, MAX_GAIN_DB)?;
        if fade_in_frames.saturating_add(fade_out_frames) > duration_frames {
            return Err(FormatError::OutOfRange {
                field: "audio_clips.fade_frames",
                value: fade_in_frames.saturating_add(fade_out_frames) as f64,
                min: 0.0,
                max: duration_frames as f64,
            });
        }
        Ok(Self {
            id,
            name: trimmed.to_owned(),
            asset_id,
            start_tick,
            duration_frames,
            source_offset_frames,
            sample_rate,
            gain_db: round_db_f32(gain_db),
            fade_in_frames,
            fade_out_frames,
        })
    }

    pub fn to_snapshot(&self) -> Result<AudioClipSnapshot, FormatError> {
        AudioClipSnapshot::new(
            self.id.clone(),
            self.name.as_str(),
            self.asset_id.clone(),
            Tick::new(self.start_tick),
            self.duration_frames,
            self.source_offset_frames,
            self.sample_rate,
            self.gain_db,
            self.fade_in_frames,
            self.fade_out_frames,
        )
    }

    pub fn from_snapshot(clip: &AudioClipSnapshot) -> Result<Self, FormatError> {
        Self::new(
            clip.id.clone(),
            clip.name.as_ref(),
            clip.asset_id.clone(),
            clip.start_tick.as_u64(),
            clip.duration_frames,
            clip.source_offset_frames,
            clip.sample_rate,
            clip.gain_db,
            clip.fade_in_frames,
            clip.fade_out_frames,
        )
    }
}

impl TryFrom<RawAudioClipTomlDto> for AudioClipTomlDto {
    type Error = FormatError;

    fn try_from(raw: RawAudioClipTomlDto) -> Result<Self, Self::Error> {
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

#[derive(Clone, Debug, Deserialize)]
struct RawTrackTomlDto {
    id: TrackId,
    name: String,
    kind: TrackKind,
    #[serde(default)]
    register_hint: Option<String>,
    #[serde(default)]
    score_file: Option<String>,
    #[serde(default)]
    rack_file: Option<String>,
    #[serde(default)]
    audio_clips: Vec<AudioClipTomlDto>,
}

/// `[[tracks]]` entry in `session.toml`.
///
/// Scalar fields precede `audio_clips` so `toml::to_string_pretty` always serializes without `ValueAfterTable`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawTrackTomlDto")]
pub struct TrackTomlDto {
    pub id: TrackId,
    pub name: String,
    pub kind: TrackKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub register_hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rack_file: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub audio_clips: Vec<AudioClipTomlDto>,
}

impl TrackTomlDto {
    pub fn new(
        id: TrackId,
        name: impl Into<String>,
        kind: TrackKind,
        register_hint: Option<String>,
        score_file: Option<String>,
        rack_file: Option<String>,
    ) -> Result<Self, FormatError> {
        let name = name.into();
        if name.trim().is_empty() {
            return Err(FormatError::EmptyField {
                field: "tracks.name",
            });
        }
        if let Some(ref hint) = register_hint
            && hint.trim().is_empty()
        {
            return Err(FormatError::EmptyField {
                field: "tracks.register_hint",
            });
        }
        if let Some(ref sf) = score_file {
            validate_relative_isor_path(sf, "tracks.score_file")?;
        }
        if let Some(ref rf) = rack_file {
            validate_relative_isor_path(rf, "tracks.rack_file")?;
        }
        Ok(Self {
            id,
            name,
            kind,
            register_hint,
            score_file,
            rack_file,
            audio_clips: Vec::new(),
        })
    }

    pub fn with_audio_clips(
        mut self,
        audio_clips: Vec<AudioClipTomlDto>,
    ) -> Result<Self, FormatError> {
        if !audio_clips.is_empty() && self.kind != TrackKind::Audio {
            return Err(FormatError::NonAudioTrackClips {
                track_id: self.id.to_string(),
                kind: self.kind,
            });
        }
        let mut seen = BTreeSet::new();
        let mut normalized = Vec::with_capacity(audio_clips.len());
        for clip in audio_clips {
            let clean = AudioClipTomlDto::new(
                clip.id,
                clip.name,
                clip.asset_id,
                clip.start_tick,
                clip.duration_frames,
                clip.source_offset_frames,
                clip.sample_rate,
                clip.gain_db,
                clip.fade_in_frames,
                clip.fade_out_frames,
            )?;
            if !seen.insert(clean.id.clone()) {
                return Err(FormatError::DuplicateId {
                    kind: "ClipId",
                    id: clean.id.to_string(),
                });
            }
            normalized.push(clean);
        }
        normalized.sort_by(|a, b| {
            a.start_tick
                .cmp(&b.start_tick)
                .then_with(|| a.id.cmp(&b.id))
        });
        self.audio_clips = normalized;
        Ok(self)
    }
}

impl TryFrom<RawTrackTomlDto> for TrackTomlDto {
    type Error = FormatError;

    fn try_from(raw: RawTrackTomlDto) -> Result<Self, Self::Error> {
        Self::new(
            raw.id,
            raw.name,
            raw.kind,
            raw.register_hint,
            raw.score_file,
            raw.rack_file,
        )?
        .with_audio_clips(raw.audio_clips)
    }
}

fn default_ppq() -> u32 {
    DEFAULT_PPQ
}

#[derive(Clone, Debug, Deserialize)]
struct RawSessionTomlDto {
    schema_version: u32,
    title: String,
    bpm: f64,
    time_signature: [u8; 2],
    #[serde(default = "default_ppq")]
    ppq: u32,
    key_signature: KeySignatureTomlDto,
    #[serde(default)]
    sections: Vec<SectionTomlDto>,
    #[serde(default)]
    chords: ChordTrackTomlDto,
    #[serde(default)]
    tracks: Vec<TrackTomlDto>,
}

/// Validated wire DTO for `<name>.isor/session.toml` (`@producer` domain).
///
/// Field declaration order places scalar headers before TOML tables and array-of-tables
/// so `toml::to_string` / `toml::to_string_pretty` always serializes deterministically.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawSessionTomlDto")]
pub struct SessionTomlDto {
    pub schema_version: u32,
    pub title: String,
    pub bpm: f64,
    pub time_signature: [u8; 2],
    pub ppq: u32,
    pub key_signature: KeySignatureTomlDto,
    pub chords: ChordTrackTomlDto,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sections: Vec<SectionTomlDto>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tracks: Vec<TrackTomlDto>,
}

impl SessionTomlDto {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        title: impl Into<String>,
        bpm: f64,
        time_signature: TimeSignature,
        ppq: u32,
        key_signature: KeySignatureTomlDto,
        sections: Vec<SectionTomlDto>,
        chords: ChordTrackTomlDto,
        tracks: Vec<TrackTomlDto>,
    ) -> Result<Self, FormatError> {
        let mut dto = Self {
            schema_version: ISOR_SCHEMA_VERSION,
            title: title.into(),
            bpm,
            time_signature: [time_signature.numerator(), time_signature.denominator()],
            ppq,
            key_signature,
            chords,
            sections,
            tracks,
        };
        dto.validate_and_normalize()?;
        Ok(dto)
    }

    pub fn parsed_time_signature(&self) -> Result<TimeSignature, FormatError> {
        Ok(TimeSignature::new(
            self.time_signature[0],
            self.time_signature[1],
        )?)
    }

    pub fn parsed_chords(&self) -> Result<Vec<ChordEvent>, FormatError> {
        let ts = self.parsed_time_signature()?;
        let ticks_per_beat = ts.ticks_per_beat(self.ppq);
        let mut seen = BTreeSet::new();
        let mut out = Vec::with_capacity(self.chords.events.len());
        for raw in &self.chords.events {
            let ev = ChordEvent::parse_wire(raw)?;
            if ev.position.beat > ts.numerator() || ev.position.tick >= ticks_per_beat {
                return Err(FormatError::Core(CoreError::InvalidBarBeat {
                    bar: ev.position.bar,
                    beat: ev.position.beat,
                    sub_tick: ev.position.tick,
                    max_beat: ts.numerator(),
                    ticks_per_beat,
                }));
            }
            if !seen.insert(ev.position) {
                return Err(FormatError::DuplicateChordPosition(ev.position));
            }
            out.push(ev);
        }
        out.sort_by_key(|c| c.position);
        Ok(out)
    }

    /// Validates all cross-field invariants and normalizes ordering & float precision for `0`-byte-drift TOML output.
    pub fn validate_and_normalize(&mut self) -> Result<(), FormatError> {
        if self.schema_version != ISOR_SCHEMA_VERSION {
            return Err(FormatError::UnsupportedSchemaVersion {
                found: self.schema_version,
            });
        }
        if self.title.trim().is_empty() {
            return Err(FormatError::EmptyField { field: "title" });
        }
        validate_f64_range("bpm", self.bpm, MIN_BPM, MAX_BPM)?;
        self.bpm = round_bpm(self.bpm);

        let _ts = self.parsed_time_signature()?;
        if self.ppq == 0 || self.ppq > MAX_PPQ || !self.ppq.is_multiple_of(8) {
            return Err(FormatError::Core(CoreError::InvalidPpq(self.ppq)));
        }
        let _ = self.key_signature.to_scale()?;

        let mut sec_ids = BTreeSet::new();
        let mut normalized_sections = Vec::with_capacity(self.sections.len());
        for sec in &self.sections {
            let clean_sec = SectionTomlDto::new(
                sec.id.clone(),
                sec.name.clone(),
                sec.bar_start,
                sec.length_bars,
                sec.color.clone(),
            )?
            .with_energy_hint(sec.energy_hint.as_ref())?;
            if !sec_ids.insert(clean_sec.id.clone()) {
                return Err(FormatError::DuplicateId {
                    kind: "SectionId",
                    id: clean_sec.id.to_string(),
                });
            }
            normalized_sections.push(clean_sec);
        }
        normalized_sections.sort_by_key(|s| s.bar_start);
        self.sections = normalized_sections;
        for pair in self.sections.windows(2) {
            if pair[0].end_bar_exclusive() > u64::from(pair[1].bar_start) {
                return Err(FormatError::OverlappingSections {
                    first: pair[0].id.to_string(),
                    second: pair[1].id.to_string(),
                    bar: pair[1].bar_start,
                });
            }
        }

        let parsed_chords = self.parsed_chords()?;
        self.chords.events = parsed_chords
            .iter()
            .map(ChordEvent::to_wire_string)
            .collect();

        let mut trk_ids = BTreeSet::new();
        let mut normalized_tracks = Vec::with_capacity(self.tracks.len());
        for trk in &self.tracks {
            let clean_trk = TrackTomlDto::new(
                trk.id.clone(),
                trk.name.clone(),
                trk.kind,
                trk.register_hint.clone(),
                trk.score_file.clone(),
                trk.rack_file.clone(),
            )?
            .with_audio_clips(trk.audio_clips.clone())?;
            if !trk_ids.insert(clean_trk.id.clone()) {
                return Err(FormatError::DuplicateId {
                    kind: "TrackId",
                    id: clean_trk.id.to_string(),
                });
            }
            normalized_tracks.push(clean_trk);
        }
        self.tracks = normalized_tracks;

        Ok(())
    }
}

impl Default for SessionTomlDto {
    fn default() -> Self {
        Self {
            schema_version: ISOR_SCHEMA_VERSION,
            title: "Untitled Session".to_owned(),
            bpm: DEFAULT_BPM,
            time_signature: [4, 4],
            ppq: DEFAULT_PPQ,
            key_signature: KeySignatureTomlDto::default(),
            chords: ChordTrackTomlDto::default(),
            sections: Vec::new(),
            tracks: Vec::new(),
        }
    }
}

impl TryFrom<RawSessionTomlDto> for SessionTomlDto {
    type Error = FormatError;

    fn try_from(raw: RawSessionTomlDto) -> Result<Self, Self::Error> {
        let mut dto = Self {
            schema_version: raw.schema_version,
            title: raw.title,
            bpm: raw.bpm,
            time_signature: raw.time_signature,
            ppq: raw.ppq,
            key_signature: raw.key_signature,
            chords: raw.chords,
            sections: raw.sections,
            tracks: raw.tracks,
        };
        dto.validate_and_normalize()?;
        Ok(dto)
    }
}

// ---------------------------------------------------------------------------
// 2. `mixer.toml` DTOs (`docs/04-ISOR-FORMAT-AND-SCORE-DSL.md` §2.3)
// ---------------------------------------------------------------------------

#[derive(Copy, Clone, Debug, Deserialize)]
struct RawMasterBusTomlDto {
    gain_db: f32,
    limiter_ceiling_dbtp: f32,
}

/// `[master]` table in `mixer.toml`.
#[derive(Copy, Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawMasterBusTomlDto")]
pub struct MasterBusTomlDto {
    pub gain_db: f32,
    pub limiter_ceiling_dbtp: f32,
}

impl MasterBusTomlDto {
    pub fn new(gain_db: f32, limiter_ceiling_dbtp: f32) -> Result<Self, FormatError> {
        validate_f32_range("master.gain_db", gain_db, MIN_GAIN_DB, MAX_GAIN_DB)?;
        validate_f32_range(
            "master.limiter_ceiling_dbtp",
            limiter_ceiling_dbtp,
            MIN_CEILING_DBTP,
            MAX_CEILING_DBTP,
        )?;
        Ok(Self {
            gain_db: round_db_f32(gain_db),
            limiter_ceiling_dbtp: round_db_f32(limiter_ceiling_dbtp),
        })
    }

    #[must_use]
    pub const fn to_snapshot(self) -> MasterBusSnapshot {
        MasterBusSnapshot {
            gain_db: self.gain_db,
            limiter_ceiling_dbtp: self.limiter_ceiling_dbtp,
        }
    }

    pub fn from_snapshot(snap: MasterBusSnapshot) -> Result<Self, FormatError> {
        Self::new(snap.gain_db, snap.limiter_ceiling_dbtp)
    }
}

impl Default for MasterBusTomlDto {
    fn default() -> Self {
        Self {
            gain_db: 0.0,
            limiter_ceiling_dbtp: -1.0,
        }
    }
}

impl TryFrom<RawMasterBusTomlDto> for MasterBusTomlDto {
    type Error = FormatError;

    fn try_from(raw: RawMasterBusTomlDto) -> Result<Self, Self::Error> {
        Self::new(raw.gain_db, raw.limiter_ceiling_dbtp)
    }
}

#[derive(Clone, Debug, Deserialize)]
struct RawSidechainSourceTomlDto {
    track_id: TrackId,
    amount_db: f32,
    release_ms: f32,
}

/// Inline `sidechain_source = { track_id = "...", amount_db = ..., release_ms = ... }` in `mixer.toml`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawSidechainSourceTomlDto")]
pub struct SidechainSourceTomlDto {
    pub track_id: TrackId,
    pub amount_db: f32,
    pub release_ms: f32,
}

impl SidechainSourceTomlDto {
    pub fn new(track_id: TrackId, amount_db: f32, release_ms: f32) -> Result<Self, FormatError> {
        validate_f32_range(
            "sidechain_source.amount_db",
            amount_db,
            MIN_SIDECHAIN_DB,
            MAX_SIDECHAIN_DB,
        )?;
        validate_f32_range(
            "sidechain_source.release_ms",
            release_ms,
            MIN_RELEASE_MS,
            MAX_RELEASE_MS,
        )?;
        Ok(Self {
            track_id,
            amount_db: round_db_f32(amount_db),
            release_ms: round_db_f32(release_ms),
        })
    }

    #[must_use]
    pub fn to_route(&self) -> SidechainRoute {
        SidechainRoute {
            source_track_id: self.track_id.clone(),
            amount_db: self.amount_db,
            release_ms: self.release_ms,
        }
    }

    pub fn from_route(route: &SidechainRoute) -> Result<Self, FormatError> {
        Self::new(
            route.source_track_id.clone(),
            route.amount_db,
            route.release_ms,
        )
    }
}

impl TryFrom<RawSidechainSourceTomlDto> for SidechainSourceTomlDto {
    type Error = FormatError;

    fn try_from(raw: RawSidechainSourceTomlDto) -> Result<Self, Self::Error> {
        Self::new(raw.track_id, raw.amount_db, raw.release_ms)
    }
}

#[derive(Clone, Debug, Deserialize)]
struct RawMixerStripTomlDto {
    track_id: TrackId,
    gain_db: f32,
    pan: f32,
    mute: bool,
    solo: bool,
    #[serde(default)]
    hpf_hz: Option<f32>,
    #[serde(default)]
    sidechain_source: Option<SidechainSourceTomlDto>,
    #[serde(default)]
    sends: Vec<SendRoute>,
    #[serde(default)]
    automation_lanes: Vec<AutomationLaneSnapshot>,
}

/// `[[strips]]` entry in `mixer.toml`.
///
/// Note: `sidechain_source`, `sends`, and `automation_lanes` are placed after all scalar fields
/// so `toml::to_string_pretty` never fails with `ValueAfterTable`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawMixerStripTomlDto")]
pub struct MixerStripTomlDto {
    pub track_id: TrackId,
    pub gain_db: f32,
    pub pan: f32,
    pub mute: bool,
    pub solo: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hpf_hz: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sidechain_source: Option<SidechainSourceTomlDto>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sends: Vec<SendRoute>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub automation_lanes: Vec<AutomationLaneSnapshot>,
}

impl MixerStripTomlDto {
    pub fn new(
        track_id: TrackId,
        gain_db: f32,
        pan: f32,
        mute: bool,
        solo: bool,
        hpf_hz: Option<f32>,
        sidechain_source: Option<SidechainSourceTomlDto>,
    ) -> Result<Self, FormatError> {
        validate_f32_range("strips.gain_db", gain_db, MIN_GAIN_DB, MAX_GAIN_DB)?;
        validate_f32_range("strips.pan", pan, -1.0, 1.0)?;
        let normalized_hpf = match hpf_hz {
            Some(hz) => {
                validate_f32_range("strips.hpf_hz", hz, MIN_HPF_HZ, MAX_HPF_HZ)?;
                Some(round_db_f32(hz))
            }
            None => None,
        };
        if let Some(ref sc) = sidechain_source
            && sc.track_id == track_id
        {
            return Err(FormatError::SelfSidechain(track_id.to_string()));
        }
        Ok(Self {
            track_id,
            gain_db: round_db_f32(gain_db),
            pan: round_db_f32(pan),
            mute,
            solo,
            hpf_hz: normalized_hpf,
            sidechain_source,
            sends: Vec::new(),
            automation_lanes: Vec::new(),
        })
    }

    pub fn with_sends(mut self, sends: Vec<SendRoute>) -> Result<Self, FormatError> {
        let mut seen_buses = BTreeSet::new();
        let mut normalized = Vec::with_capacity(sends.len());
        for send in sends {
            let clean = SendRoute::new_for_source(
                &self.track_id,
                send.bus_track_id,
                send.level_db,
                send.pre_fader,
            )?;
            if !seen_buses.insert(clean.bus_track_id.clone()) {
                return Err(FormatError::DuplicateId {
                    kind: "SendRoute.bus_track_id",
                    id: clean.bus_track_id.to_string(),
                });
            }
            normalized.push(clean);
        }
        self.sends = normalized;
        Ok(self)
    }

    pub fn with_automation_lanes(
        mut self,
        automation_lanes: Vec<AutomationLaneSnapshot>,
    ) -> Result<Self, FormatError> {
        let mut seen_params = BTreeSet::new();
        let mut normalized = Vec::with_capacity(automation_lanes.len());
        for lane in automation_lanes {
            let clean =
                AutomationLaneSnapshot::new(Arc::clone(&lane.target_param), lane.points.to_vec())?;
            if !seen_params.insert(clean.target_param.to_string()) {
                return Err(FormatError::DuplicateId {
                    kind: "AutomationLane.target_param",
                    id: clean.target_param.to_string(),
                });
            }
            normalized.push(clean);
        }
        self.automation_lanes = normalized;
        Ok(self)
    }
}

impl TryFrom<RawMixerStripTomlDto> for MixerStripTomlDto {
    type Error = FormatError;

    fn try_from(raw: RawMixerStripTomlDto) -> Result<Self, Self::Error> {
        Self::new(
            raw.track_id,
            raw.gain_db,
            raw.pan,
            raw.mute,
            raw.solo,
            raw.hpf_hz,
            raw.sidechain_source,
        )?
        .with_sends(raw.sends)?
        .with_automation_lanes(raw.automation_lanes)
    }
}

#[derive(Clone, Debug, Deserialize)]
struct RawMixerTomlDto {
    schema_version: u32,
    #[serde(default)]
    master: MasterBusTomlDto,
    #[serde(default)]
    strips: Vec<MixerStripTomlDto>,
}

/// Validated wire DTO for `<name>.isor/mixer.toml` (`@mixer` domain).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawMixerTomlDto")]
pub struct MixerTomlDto {
    pub schema_version: u32,
    pub master: MasterBusTomlDto,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub strips: Vec<MixerStripTomlDto>,
}

impl MixerTomlDto {
    pub fn new(
        master: MasterBusTomlDto,
        strips: Vec<MixerStripTomlDto>,
    ) -> Result<Self, FormatError> {
        let mut dto = Self {
            schema_version: ISOR_SCHEMA_VERSION,
            master,
            strips,
        };
        dto.validate_and_normalize()?;
        Ok(dto)
    }

    pub fn validate_and_normalize(&mut self) -> Result<(), FormatError> {
        if self.schema_version != ISOR_SCHEMA_VERSION {
            return Err(FormatError::UnsupportedSchemaVersion {
                found: self.schema_version,
            });
        }
        self.master = MasterBusTomlDto::new(self.master.gain_db, self.master.limiter_ceiling_dbtp)?;
        let mut seen = BTreeSet::new();
        let mut normalized = Vec::with_capacity(self.strips.len());
        for s in &self.strips {
            if !seen.insert(s.track_id.clone()) {
                return Err(FormatError::DuplicateId {
                    kind: "MixerStrip.track_id",
                    id: s.track_id.to_string(),
                });
            }
            normalized.push(
                MixerStripTomlDto::new(
                    s.track_id.clone(),
                    s.gain_db,
                    s.pan,
                    s.mute,
                    s.solo,
                    s.hpf_hz,
                    s.sidechain_source.clone(),
                )?
                .with_sends(s.sends.clone())?
                .with_automation_lanes(s.automation_lanes.clone())?,
            );
        }
        self.strips = normalized;
        Ok(())
    }
}

impl Default for MixerTomlDto {
    fn default() -> Self {
        Self {
            schema_version: ISOR_SCHEMA_VERSION,
            master: MasterBusTomlDto::default(),
            strips: Vec::new(),
        }
    }
}

impl TryFrom<RawMixerTomlDto> for MixerTomlDto {
    type Error = FormatError;

    fn try_from(raw: RawMixerTomlDto) -> Result<Self, Self::Error> {
        let mut dto = Self {
            schema_version: raw.schema_version,
            master: raw.master,
            strips: raw.strips,
        };
        dto.validate_and_normalize()?;
        Ok(dto)
    }
}

// ---------------------------------------------------------------------------
// 3. `racks/<track_id>.rack.toml` DTOs (`docs/04-ISOR-FORMAT-AND-SCORE-DSL.md` §2.2)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Deserialize)]
struct RawDrumPadTomlDto {
    pad_index: u8,
    sample_path: String,
    #[serde(default)]
    sample_name: Option<String>,
    #[serde(default)]
    sample_sha256: Option<String>,
}

/// Validated `[[instrument.drum_pads]]` entry in `<name>.isor/racks/<track_id>.rack.toml`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawDrumPadTomlDto")]
pub struct DrumPadTomlDto {
    pub pad_index: u8,
    pub sample_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_sha256: Option<String>,
}

impl DrumPadTomlDto {
    pub fn new(
        pad_index: u8,
        sample_path: impl Into<String>,
        sample_name: Option<String>,
        sample_sha256: Option<String>,
    ) -> Result<Self, FormatError> {
        if usize::from(pad_index) >= DRUM_PAD_COUNT {
            return Err(FormatError::OutOfRange {
                field: "instrument.drum_pads.pad_index",
                value: f64::from(pad_index),
                min: 0.0,
                max: (DRUM_PAD_COUNT - 1) as f64,
            });
        }
        let sample_path = sample_path.into();
        let trimmed_path = sample_path.trim();
        if trimmed_path.is_empty() {
            return Err(FormatError::EmptyField {
                field: "instrument.drum_pads.sample_path",
            });
        }
        let sample_path = if trimmed_path.len() == sample_path.len() {
            sample_path
        } else {
            trimmed_path.to_owned()
        };
        let sample_name = match sample_name {
            Some(name) => {
                let trimmed = name.trim();
                if trimmed.is_empty() {
                    return Err(FormatError::EmptyField {
                        field: "instrument.drum_pads.sample_name",
                    });
                }
                Some(trimmed.to_owned())
            }
            None => None,
        };
        let sample_sha256 = match sample_sha256 {
            Some(hash) => Some(validate_sha256_hex(
                &hash,
                "instrument.drum_pads.sample_sha256",
            )?),
            None => None,
        };
        Ok(Self {
            pad_index,
            sample_path,
            sample_name,
            sample_sha256,
        })
    }

    pub fn to_binding(&self) -> Result<DrumPadBinding, FormatError> {
        DrumPadBinding::new(
            self.pad_index,
            Arc::<str>::from(self.sample_path.as_str()),
            self.sample_name.as_deref().map(Arc::from),
            self.sample_sha256.as_deref().map(Arc::from),
        )
    }

    pub fn from_binding(binding: &DrumPadBinding) -> Result<Self, FormatError> {
        Self::new(
            binding.pad_index,
            binding.sample_path.as_ref(),
            binding.sample_name.as_ref().map(ToString::to_string),
            binding.sample_sha256.as_ref().map(ToString::to_string),
        )
    }
}

impl TryFrom<RawDrumPadTomlDto> for DrumPadTomlDto {
    type Error = FormatError;

    fn try_from(raw: RawDrumPadTomlDto) -> Result<Self, Self::Error> {
        Self::new(
            raw.pad_index,
            raw.sample_path,
            raw.sample_name,
            raw.sample_sha256,
        )
    }
}

#[derive(Clone, Debug, Deserialize)]
struct RawInstrumentTomlDto {
    kind: String,
    #[serde(default)]
    preset: Option<String>,
    #[serde(default)]
    sfz: Option<String>,
    #[serde(default)]
    params: BTreeMap<String, f64>,
    #[serde(default)]
    drum_pads: Vec<DrumPadTomlDto>,
}

/// Validated `[instrument]` table in `<name>.isor/racks/<track_id>.rack.toml`.
///
/// Scalar fields (`kind`, `preset`, `sfz`) strictly precede `params` and `drum_pads`
/// so TOML serialization never emits `ValueAfterTable`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawInstrumentTomlDto")]
pub struct InstrumentTomlDto {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sfz: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub drum_pads: Vec<DrumPadTomlDto>,
}

impl InstrumentTomlDto {
    pub fn new(
        kind: impl Into<String>,
        preset: Option<String>,
        params: BTreeMap<String, f64>,
    ) -> Result<Self, FormatError> {
        Self::with_sfz_and_drum_pads(kind, preset, None, params, Vec::new())
    }

    pub fn with_sfz(
        kind: impl Into<String>,
        preset: Option<String>,
        sfz: Option<String>,
        params: BTreeMap<String, f64>,
    ) -> Result<Self, FormatError> {
        Self::with_sfz_and_drum_pads(kind, preset, sfz, params, Vec::new())
    }

    pub fn with_sfz_and_drum_pads(
        kind: impl Into<String>,
        preset: Option<String>,
        sfz: Option<String>,
        mut params: BTreeMap<String, f64>,
        drum_pads: Vec<DrumPadTomlDto>,
    ) -> Result<Self, FormatError> {
        let kind = kind.into();
        let parsed_kind = RackInstrumentKind::parse(&kind)?;
        if let Some(ref p) = preset
            && p.trim().is_empty()
        {
            return Err(FormatError::EmptyField {
                field: "instrument.preset",
            });
        }
        if let Some(ref s) = sfz
            && s.trim().is_empty()
        {
            return Err(FormatError::EmptyField {
                field: "instrument.sfz",
            });
        }
        for (key, val) in &mut params {
            if key.trim().is_empty() {
                return Err(FormatError::EmptyField {
                    field: "instrument.params.key",
                });
            }
            validate_f64_range("instrument.params", *val, -1_000_000.0, 1_000_000.0)?;
            *val = round_norm_f64(*val);
        }
        let mut seen_pads = BTreeSet::new();
        let mut normalized_pads = Vec::with_capacity(drum_pads.len());
        for pad in drum_pads {
            let clean = DrumPadTomlDto::new(
                pad.pad_index,
                pad.sample_path,
                pad.sample_name,
                pad.sample_sha256,
            )?;
            if !seen_pads.insert(clean.pad_index) {
                return Err(FormatError::DuplicateId {
                    kind: "DrumPadIndex",
                    id: clean.pad_index.to_string(),
                });
            }
            normalized_pads.push(clean);
        }
        normalized_pads.sort_by_key(|p| p.pad_index);
        Ok(Self {
            kind: parsed_kind.wire_id().to_owned(),
            preset,
            sfz,
            params,
            drum_pads: normalized_pads,
        })
    }
}

impl TryFrom<RawInstrumentTomlDto> for InstrumentTomlDto {
    type Error = FormatError;

    fn try_from(raw: RawInstrumentTomlDto) -> Result<Self, Self::Error> {
        Self::with_sfz_and_drum_pads(raw.kind, raw.preset, raw.sfz, raw.params, raw.drum_pads)
    }
}

#[derive(Clone, Debug, Deserialize)]
struct RawFxDeviceTomlDto {
    id: DeviceId,
    kind: String,
    enabled: bool,
    #[serde(default)]
    params: BTreeMap<String, f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawFxDeviceTomlDto")]
pub struct FxDeviceTomlDto {
    pub id: DeviceId,
    pub kind: String,
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, f64>,
}

impl FxDeviceTomlDto {
    pub fn new(
        id: DeviceId,
        kind: impl Into<String>,
        enabled: bool,
        mut params: BTreeMap<String, f64>,
    ) -> Result<Self, FormatError> {
        if id.as_str() == RESERVED_INSTRUMENT_DEVICE_ID {
            return Err(FormatError::ReservedDeviceId(id.to_string()));
        }
        let kind = kind.into();
        let parsed_kind = RackFxKind::parse(&kind)?;
        for (key, val) in &mut params {
            if key.trim().is_empty() {
                return Err(FormatError::EmptyField {
                    field: "fx_chain.params.key",
                });
            }
            validate_f64_range("fx_chain.params", *val, -1_000_000.0, 1_000_000.0)?;
            *val = round_norm_f64(*val);
        }
        Ok(Self {
            id,
            kind: parsed_kind.wire_id().to_owned(),
            enabled,
            params,
        })
    }
}

impl TryFrom<RawFxDeviceTomlDto> for FxDeviceTomlDto {
    type Error = FormatError;

    fn try_from(raw: RawFxDeviceTomlDto) -> Result<Self, Self::Error> {
        Self::new(raw.id, raw.kind, raw.enabled, raw.params)
    }
}

#[derive(Clone, Debug, Deserialize)]
struct RawMacroTargetTomlDto {
    device: String,
    param: String,
    min: f64,
    max: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawMacroTargetTomlDto")]
pub struct MacroTargetTomlDto {
    pub device: String,
    pub param: String,
    pub min: f64,
    pub max: f64,
}

impl MacroTargetTomlDto {
    pub fn new(
        device: impl Into<String>,
        param: impl Into<String>,
        min: f64,
        max: f64,
    ) -> Result<Self, FormatError> {
        let device = device.into();
        let param = param.into();
        if device.trim().is_empty() || param.trim().is_empty() {
            return Err(FormatError::EmptyField {
                field: "macros.targets",
            });
        }
        let parsed_device = MacroTargetDevice::parse(&device)?;
        validate_f64_range("macros.targets.min", min, -1_000_000.0, 1_000_000.0)?;
        validate_f64_range("macros.targets.max", max, -1_000_000.0, 1_000_000.0)?;
        Ok(Self {
            device: parsed_device.as_str().to_owned(),
            param,
            min: round_norm_f64(min),
            max: round_norm_f64(max),
        })
    }
}

impl TryFrom<RawMacroTargetTomlDto> for MacroTargetTomlDto {
    type Error = FormatError;

    fn try_from(raw: RawMacroTargetTomlDto) -> Result<Self, Self::Error> {
        Self::new(raw.device, raw.param, raw.min, raw.max)
    }
}

#[derive(Clone, Debug, Deserialize)]
struct RawMacroSlotTomlDto {
    slot: u8,
    label: String,
    value: f64,
    #[serde(default)]
    targets: Vec<MacroTargetTomlDto>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawMacroSlotTomlDto")]
pub struct MacroSlotTomlDto {
    pub slot: u8,
    pub label: String,
    pub value: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub targets: Vec<MacroTargetTomlDto>,
}

impl MacroSlotTomlDto {
    pub fn new(
        slot: u8,
        label: impl Into<String>,
        value: f64,
        targets: Vec<MacroTargetTomlDto>,
    ) -> Result<Self, FormatError> {
        if slot == 0 || slot > MAX_MACRO_SLOTS {
            return Err(FormatError::InvalidMacroSlot(slot));
        }
        let label = label.into();
        if label.trim().is_empty() {
            return Err(FormatError::EmptyField {
                field: "macros.label",
            });
        }
        validate_f64_range("macros.value", value, 0.0, 1.0)?;
        let mut validated_targets = Vec::with_capacity(targets.len());
        for t in targets {
            validated_targets.push(MacroTargetTomlDto::new(t.device, t.param, t.min, t.max)?);
        }
        Ok(Self {
            slot,
            label,
            value: round_norm_f64(value),
            targets: validated_targets,
        })
    }
}

impl TryFrom<RawMacroSlotTomlDto> for MacroSlotTomlDto {
    type Error = FormatError;

    fn try_from(raw: RawMacroSlotTomlDto) -> Result<Self, Self::Error> {
        Self::new(raw.slot, raw.label, raw.value, raw.targets)
    }
}

#[derive(Clone, Debug, Deserialize)]
struct RawRackTomlDto {
    schema_version: u32,
    track_id: TrackId,
    instrument: InstrumentTomlDto,
    #[serde(default)]
    fx_chain: Vec<FxDeviceTomlDto>,
    #[serde(default)]
    macros: Vec<MacroSlotTomlDto>,
}

/// Validated wire DTO for `<name>.isor/racks/<track_id>.rack.toml` (`@sound` domain).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawRackTomlDto")]
pub struct RackTomlDto {
    pub schema_version: u32,
    pub track_id: TrackId,
    pub instrument: InstrumentTomlDto,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fx_chain: Vec<FxDeviceTomlDto>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub macros: Vec<MacroSlotTomlDto>,
}

impl RackTomlDto {
    pub fn new(
        track_id: TrackId,
        instrument: InstrumentTomlDto,
        fx_chain: Vec<FxDeviceTomlDto>,
        macros: Vec<MacroSlotTomlDto>,
    ) -> Result<Self, FormatError> {
        let mut dto = Self {
            schema_version: ISOR_SCHEMA_VERSION,
            track_id,
            instrument,
            fx_chain,
            macros,
        };
        dto.validate_and_normalize()?;
        Ok(dto)
    }

    pub fn validate_and_normalize(&mut self) -> Result<(), FormatError> {
        if self.schema_version != ISOR_SCHEMA_VERSION {
            return Err(FormatError::UnsupportedSchemaVersion {
                found: self.schema_version,
            });
        }
        self.instrument = InstrumentTomlDto::with_sfz_and_drum_pads(
            self.instrument.kind.clone(),
            self.instrument.preset.clone(),
            self.instrument.sfz.clone(),
            self.instrument.params.clone(),
            self.instrument.drum_pads.clone(),
        )?;
        let mut fx_ids = BTreeSet::new();
        let mut normalized_fx = Vec::with_capacity(self.fx_chain.len());
        for fx in &self.fx_chain {
            let clean_fx = FxDeviceTomlDto::new(
                fx.id.clone(),
                fx.kind.clone(),
                fx.enabled,
                fx.params.clone(),
            )?;
            if !fx_ids.insert(clean_fx.id.clone()) {
                return Err(FormatError::DuplicateId {
                    kind: "DeviceId",
                    id: clean_fx.id.to_string(),
                });
            }
            normalized_fx.push(clean_fx);
        }
        self.fx_chain = normalized_fx;

        let mut slots = BTreeSet::new();
        let mut normalized_macros = Vec::with_capacity(self.macros.len());
        for mac in &self.macros {
            if mac.slot == 0 || mac.slot > MAX_MACRO_SLOTS || !slots.insert(mac.slot) {
                return Err(FormatError::InvalidMacroSlot(mac.slot));
            }
            let clean_mac =
                MacroSlotTomlDto::new(mac.slot, mac.label.clone(), mac.value, mac.targets.clone())?;
            for target in &clean_mac.targets {
                if let MacroTargetDevice::Fx(ref dev_id) = MacroTargetDevice::parse(&target.device)?
                    && !fx_ids.contains(dev_id)
                {
                    return Err(FormatError::UnknownMacroTargetDevice {
                        slot: clean_mac.slot,
                        device: dev_id.to_string(),
                    });
                }
            }
            normalized_macros.push(clean_mac);
        }
        normalized_macros.sort_by_key(|m| m.slot);
        self.macros = normalized_macros;
        Ok(())
    }

    /// Converts this validated `racks/<track_id>.rack.toml` DTO into an immutable [`CoreRackSpec`].
    pub fn to_core_rack_spec(&self) -> Result<CoreRackSpec, FormatError> {
        if self.schema_version != ISOR_SCHEMA_VERSION {
            return Err(FormatError::UnsupportedSchemaVersion {
                found: self.schema_version,
            });
        }
        let mut drum_pad_samples = BTreeMap::new();
        for pad in &self.instrument.drum_pads {
            let binding = pad.to_binding()?;
            if drum_pad_samples
                .insert(binding.pad_index, binding)
                .is_some()
            {
                return Err(FormatError::DuplicateId {
                    kind: "DrumPadIndex",
                    id: pad.pad_index.to_string(),
                });
            }
        }
        let instrument = RackInstrumentSpec::with_drum_pad_samples(
            RackInstrumentKind::parse(&self.instrument.kind)?,
            self.instrument.preset.as_deref().map(Arc::from),
            self.instrument.sfz.as_deref().map(Arc::from),
            self.instrument.params.clone(),
            drum_pad_samples,
        )?;
        let mut fx_chain = Vec::with_capacity(self.fx_chain.len());
        for fx in &self.fx_chain {
            fx_chain.push(RackFxSpec::new(
                fx.id.clone(),
                RackFxKind::parse(&fx.kind)?,
                fx.enabled,
                fx.params.clone(),
            )?);
        }
        let mut macros = Vec::with_capacity(self.macros.len());
        for mac in &self.macros {
            let mut targets = Vec::with_capacity(mac.targets.len());
            for t in &mac.targets {
                targets.push(MacroTargetRef::new(
                    MacroTargetDevice::parse(&t.device)?,
                    t.param.as_str(),
                    t.min,
                    t.max,
                )?);
            }
            macros.push(MacroBinding::new(
                mac.slot,
                mac.label.as_str(),
                mac.value,
                targets,
            )?);
        }
        CoreRackSpec::new(instrument, fx_chain, macros)
    }

    /// Projects a [`CoreRackSpec`] into a `0`-byte-drift deterministic `RackTomlDto`.
    pub fn from_core_rack_spec(
        track_id: TrackId,
        spec: &CoreRackSpec,
    ) -> Result<Self, FormatError> {
        spec.validate()?;
        let mut drum_pads = Vec::with_capacity(spec.instrument.drum_pad_samples.len());
        for binding in spec.instrument.drum_pad_samples.values() {
            drum_pads.push(DrumPadTomlDto::from_binding(binding)?);
        }
        let instrument = InstrumentTomlDto::with_sfz_and_drum_pads(
            spec.instrument.kind.wire_id(),
            spec.instrument.preset.as_ref().map(ToString::to_string),
            spec.instrument.sfz.as_ref().map(ToString::to_string),
            spec.instrument.params.clone(),
            drum_pads,
        )?;
        let mut fx_chain = Vec::with_capacity(spec.fx_chain.len());
        for fx in spec.fx_chain.iter() {
            fx_chain.push(FxDeviceTomlDto::new(
                fx.id.clone(),
                fx.kind.wire_id(),
                fx.enabled,
                fx.params.clone(),
            )?);
        }
        let mut macros = Vec::with_capacity(spec.macros.len());
        for mac in spec.macros.iter() {
            let mut targets = Vec::with_capacity(mac.targets.len());
            for t in mac.targets.iter() {
                targets.push(MacroTargetTomlDto::new(
                    t.device.as_str(),
                    t.param.as_ref(),
                    t.min,
                    t.max,
                )?);
            }
            macros.push(MacroSlotTomlDto::new(
                mac.slot,
                mac.label.as_ref(),
                mac.value,
                targets,
            )?);
        }
        Self::new(track_id, instrument, fx_chain, macros)
    }
}

impl TryFrom<RawRackTomlDto> for RackTomlDto {
    type Error = FormatError;

    fn try_from(raw: RawRackTomlDto) -> Result<Self, Self::Error> {
        let mut dto = Self {
            schema_version: raw.schema_version,
            track_id: raw.track_id,
            instrument: raw.instrument,
            fx_chain: raw.fx_chain,
            macros: raw.macros,
        };
        dto.validate_and_normalize()?;
        Ok(dto)
    }
}

// ---------------------------------------------------------------------------
// 4. `assets/manifest.toml` DTOs (Content-Addressed Audio Asset Registry)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Deserialize)]
struct RawAudioAssetTomlDto {
    asset_id: AssetId,
    sha256_hex: String,
    original_name: String,
    relative_path: String,
    sample_rate: u32,
    channels: u8,
    frame_count: u64,
    #[serde(default)]
    estimated_bpm: Option<f64>,
}

/// `[[assets]]` entry in `<name>.isor/assets/manifest.toml`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawAudioAssetTomlDto")]
pub struct AudioAssetTomlDto {
    pub asset_id: AssetId,
    pub sha256_hex: String,
    pub original_name: String,
    pub relative_path: String,
    pub sample_rate: u32,
    pub channels: u8,
    pub frame_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_bpm: Option<f64>,
}

impl AudioAssetTomlDto {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        asset_id: AssetId,
        sha256_hex: impl Into<String>,
        original_name: impl Into<String>,
        relative_path: impl Into<String>,
        sample_rate: u32,
        channels: u8,
        frame_count: u64,
        estimated_bpm: Option<f64>,
    ) -> Result<Self, FormatError> {
        let expected_hex = validate_sha256_asset_id(&asset_id)?;
        let sha256_hex = sha256_hex.into();
        if sha256_hex != expected_hex {
            return Err(FormatError::InvalidAudioAssetHash(sha256_hex));
        }
        let original_name = original_name.into();
        let trimmed_name = original_name.trim();
        if trimmed_name.is_empty() {
            return Err(FormatError::EmptyField {
                field: "assets.original_name",
            });
        }
        let relative_path = relative_path.into();
        validate_relative_isor_path(&relative_path, "assets.relative_path")?;
        let Some(sub_path) = relative_path.strip_prefix("assets/") else {
            return Err(FormatError::InvalidRelativePath {
                field: "assets.relative_path",
                path: relative_path,
            });
        };
        if sub_path.is_empty() {
            return Err(FormatError::InvalidRelativePath {
                field: "assets.relative_path",
                path: relative_path,
            });
        }
        validate_sample_rate("assets.sample_rate", sample_rate)?;
        if channels != 1 && channels != 2 {
            return Err(FormatError::OutOfRange {
                field: "assets.channels",
                value: f64::from(channels),
                min: 1.0,
                max: 2.0,
            });
        }
        if frame_count == 0 {
            return Err(FormatError::OutOfRange {
                field: "assets.frame_count",
                value: 0.0,
                min: 1.0,
                max: u64::MAX as f64,
            });
        }
        let normalized_bpm = match estimated_bpm {
            Some(bpm) => {
                validate_f64_range("assets.estimated_bpm", bpm, MIN_BPM, MAX_BPM)?;
                Some(round_bpm(bpm))
            }
            None => None,
        };
        Ok(Self {
            asset_id,
            sha256_hex,
            original_name: trimmed_name.to_owned(),
            relative_path,
            sample_rate,
            channels,
            frame_count,
            estimated_bpm: normalized_bpm,
        })
    }
}

impl TryFrom<RawAudioAssetTomlDto> for AudioAssetTomlDto {
    type Error = FormatError;

    fn try_from(raw: RawAudioAssetTomlDto) -> Result<Self, Self::Error> {
        Self::new(
            raw.asset_id,
            raw.sha256_hex,
            raw.original_name,
            raw.relative_path,
            raw.sample_rate,
            raw.channels,
            raw.frame_count,
            raw.estimated_bpm,
        )
    }
}

#[derive(Clone, Debug, Deserialize)]
struct RawAssetManifestTomlDto {
    schema_version: u32,
    #[serde(default)]
    assets: Vec<AudioAssetTomlDto>,
}

/// Validated wire DTO for `<name>.isor/assets/manifest.toml`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawAssetManifestTomlDto")]
pub struct AssetManifestTomlDto {
    pub schema_version: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assets: Vec<AudioAssetTomlDto>,
}

impl AssetManifestTomlDto {
    pub fn new(assets: Vec<AudioAssetTomlDto>) -> Result<Self, FormatError> {
        let mut dto = Self {
            schema_version: CURRENT_SCHEMA_VERSION,
            assets,
        };
        dto.validate_and_normalize()?;
        Ok(dto)
    }

    pub fn validate_and_normalize(&mut self) -> Result<(), FormatError> {
        if self.schema_version != CURRENT_SCHEMA_VERSION {
            return Err(FormatError::UnsupportedSchemaVersion {
                found: self.schema_version,
            });
        }
        let mut seen = BTreeSet::new();
        let mut normalized = Vec::with_capacity(self.assets.len());
        for asset in &self.assets {
            let clean = AudioAssetTomlDto::new(
                asset.asset_id.clone(),
                asset.sha256_hex.clone(),
                asset.original_name.clone(),
                asset.relative_path.clone(),
                asset.sample_rate,
                asset.channels,
                asset.frame_count,
                asset.estimated_bpm,
            )?;
            if !seen.insert(clean.asset_id.clone()) {
                return Err(FormatError::DuplicateId {
                    kind: "AssetId",
                    id: clean.asset_id.to_string(),
                });
            }
            normalized.push(clean);
        }
        normalized.sort_by(|a, b| a.asset_id.cmp(&b.asset_id));
        self.assets = normalized;
        Ok(())
    }
}

impl Default for AssetManifestTomlDto {
    fn default() -> Self {
        Self {
            schema_version: CURRENT_SCHEMA_VERSION,
            assets: Vec::new(),
        }
    }
}

impl TryFrom<RawAssetManifestTomlDto> for AssetManifestTomlDto {
    type Error = FormatError;

    fn try_from(raw: RawAssetManifestTomlDto) -> Result<Self, Self::Error> {
        let mut dto = Self {
            schema_version: raw.schema_version,
            assets: raw.assets,
        };
        dto.validate_and_normalize()?;
        Ok(dto)
    }
}
