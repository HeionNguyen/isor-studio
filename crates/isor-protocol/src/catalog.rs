//! Validated local sample catalog, acoustic search, audition, and `IsorDrum` pad-binding DTOs.
//!
//! All public `Deserialize` structs in this module enforce invariants via `#[serde(try_from = "Raw...")]`
//! and preserve backward compatibility through `#[serde(default)]` and `skip_serializing_if`.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use isor_core::{MAX_BPM, MIN_BPM};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::format::{
    FormatError, MAX_GAIN_DB, MIN_GAIN_DB, round_bpm, round_db_f32, validate_f32_range,
    validate_f64_range,
};
use crate::mcp::SampleMatch;
use crate::media::JobId;

/// Number of triggerable pads in `IsorDrum` (`0..16`, corresponding to MIDI `36..=51`).
pub const DRUM_PAD_COUNT: usize = 16;

/// Lowest MIDI note mapped 1-to-1 to `IsorDrum` pad `0` (`C2`).
pub const DRUM_PAD_BASE_MIDI_NOTE: u8 = 36;

/// Default studio pad labels matching `isor-engine`'s 16-pad `StudioDrumKit` (`MIDI 36..=51`).
pub const DEFAULT_DRUM_PAD_LABELS: [&str; DRUM_PAD_COUNT] = [
    "Kick",
    "Rim",
    "Snare",
    "Clap",
    "Tight Snare",
    "Low Tom",
    "Closed HH",
    "Floor Tom",
    "Pedal HH",
    "Mid Tom",
    "Open HH",
    "Hi-Mid Tom",
    "High Tom",
    "Crash",
    "Perc",
    "Ride",
];

/// Default maximum sample results returned for interactive browser queries.
pub const DEFAULT_CATALOG_QUERY_LIMIT: usize = 32;

/// Upper bound on sample results returned for a single catalog query.
pub const MAX_CATALOG_QUERY_LIMIT: usize = 128;

/// Default audition playback gain in dBFS (`0.0 dB` unity).
pub const DEFAULT_AUDITION_GAIN_DB: f32 = 0.0;

/// Spectral centroid threshold (Hz) at or above which a sample is classified as `Bright`.
pub const BRIGHT_CENTROID_HZ_THRESHOLD: f32 = 3_500.0;

/// Spectral centroid threshold (Hz) at or above which a sample is classified as `Warm` (below is `Dark`).
pub const WARM_CENTROID_HZ_THRESHOLD: f32 = 1_200.0;

/// Valid inclusive lower bound for sample spectral centroid in Hz.
pub const MIN_SPECTRAL_CENTROID_HZ: f32 = 0.0;

/// Valid inclusive upper bound for sample spectral centroid in Hz.
pub const MAX_SPECTRAL_CENTROID_HZ: f32 = 96_000.0;

/// Valid inclusive lower bound for sample crest factor in dB.
pub const MIN_CREST_FACTOR_DB: f32 = 0.0;

/// Valid inclusive upper bound for sample crest factor in dB.
pub const MAX_CREST_FACTOR_DB: f32 = 96.0;

/// Valid inclusive lower bound for sample integrated loudness in LUFS.
pub const MIN_SAMPLE_LUFS: f32 = -140.0;

/// Valid inclusive upper bound for sample integrated loudness in LUFS.
pub const MAX_SAMPLE_LUFS: f32 = 12.0;

fn default_true() -> bool {
    true
}

fn default_catalog_query_limit() -> usize {
    DEFAULT_CATALOG_QUERY_LIMIT
}

fn normalize_non_empty(value: String, field: &'static str) -> Result<String, FormatError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(FormatError::EmptyField { field });
    }
    if trimmed.len() == value.len() {
        Ok(value)
    } else {
        Ok(trimmed.to_owned())
    }
}

fn normalize_optional_non_empty(
    value: Option<String>,
    field: &'static str,
) -> Result<Option<String>, FormatError> {
    match value {
        Some(raw) => Ok(Some(normalize_non_empty(raw, field)?)),
        None => Ok(None),
    }
}

fn validate_non_empty_path(path: &Path, field: &'static str) -> Result<(), FormatError> {
    if path.as_os_str().is_empty() {
        return Err(FormatError::EmptyField { field });
    }
    if let Some(s) = path.to_str()
        && s.trim().is_empty()
    {
        return Err(FormatError::EmptyField { field });
    }
    Ok(())
}

/// Validates a raw 64-character SHA-256 hex digest and normalizes it to lowercase.
pub fn validate_sha256_hex(raw: &str, field: &'static str) -> Result<String, FormatError> {
    let trimmed = raw.trim();
    if trimmed.len() != 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(FormatError::InvalidToolArguments {
            field,
            reason: "expected 64 hexadecimal SHA-256 characters",
        });
    }
    Ok(trimmed.to_ascii_lowercase())
}

/// Semantic instrument/sound category stored in `isor-catalog` and displayed in the Sample Browser.
#[derive(
    Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum SampleCategory {
    Kick,
    Snare,
    #[serde(rename = "hihat", alias = "hi_hat")]
    HiHat,
    Clap,
    Bass,
    Keys,
    Loop,
    Fx,
    Other,
}

impl SampleCategory {
    /// All canonical sample categories in UI filter display order.
    pub const ALL: [Self; 9] = [
        Self::Kick,
        Self::Snare,
        Self::HiHat,
        Self::Clap,
        Self::Bass,
        Self::Keys,
        Self::Loop,
        Self::Fx,
        Self::Other,
    ];

    /// Canonical lowercase storage/wire tag (`kick`, `snare`, `hihat`, `clap`, `bass`, `keys`, `loop`, `fx`, `other`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Kick => "kick",
            Self::Snare => "snare",
            Self::HiHat => "hihat",
            Self::Clap => "clap",
            Self::Bass => "bass",
            Self::Keys => "keys",
            Self::Loop => "loop",
            Self::Fx => "fx",
            Self::Other => "other",
        }
    }

    /// Human-readable label for GPUI badges and filter pills.
    #[must_use]
    pub const fn display_label(self) -> &'static str {
        match self {
            Self::Kick => "Kick",
            Self::Snare => "Snare",
            Self::HiHat => "Hi-Hat",
            Self::Clap => "Clap",
            Self::Bass => "Bass",
            Self::Keys => "Keys",
            Self::Loop => "Loop",
            Self::Fx => "FX",
            Self::Other => "Other",
        }
    }

    /// Parses common category spellings case-insensitively.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "kick" | "bd" | "bassdrum" | "bass_drum" => Some(Self::Kick),
            "snare" | "sd" | "rim" | "rimshot" => Some(Self::Snare),
            "hihat" | "hi_hat" | "hi-hat" | "hat" | "hh" | "chh" | "ohh" => Some(Self::HiHat),
            "clap" | "cp" | "handclap" => Some(Self::Clap),
            "bass" | "sub" | "sub_bass" | "808" => Some(Self::Bass),
            "keys" | "piano" | "rhodes" | "synth" | "pad" | "chord" | "chords" => Some(Self::Keys),
            "loop" | "loops" | "drum_loop" | "break" | "top_loop" => Some(Self::Loop),
            "fx" | "sfx" | "riser" | "impact" | "sweep" | "foley" => Some(Self::Fx),
            "other" | "perc" | "percussion" | "tom" | "cymbal" | "crash" | "ride" => {
                Some(Self::Other)
            }
            _ => None,
        }
    }
}

/// Coarse timbral brightness bucket derived from a sample's spectral centroid (Hz).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SpectralBrightness {
    Dark,
    Warm,
    Bright,
}

impl SpectralBrightness {
    /// Classifies a spectral centroid frequency (Hz) into `Dark`, `Warm`, or `Bright`.
    #[must_use]
    pub fn from_centroid_hz(centroid_hz: f32) -> Self {
        if !centroid_hz.is_finite() || centroid_hz < WARM_CENTROID_HZ_THRESHOLD {
            Self::Dark
        } else if centroid_hz < BRIGHT_CENTROID_HZ_THRESHOLD {
            Self::Warm
        } else {
            Self::Bright
        }
    }

    /// Short display label for Sample Browser badges.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Dark => "Dark",
            Self::Warm => "Warm",
            Self::Bright => "Bright",
        }
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawSampleFolderSpec {
    folder_id: String,
    path: PathBuf,
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default)]
    indexed_count: u64,
    #[serde(default)]
    last_scanned_epoch_ms: Option<u64>,
}

/// User-configured local directory indexed by `isor-catalog`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawSampleFolderSpec")]
pub struct SampleFolderSpec {
    pub folder_id: String,
    pub path: PathBuf,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub indexed_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_scanned_epoch_ms: Option<u64>,
}

impl SampleFolderSpec {
    pub fn new(
        folder_id: impl Into<String>,
        path: PathBuf,
        enabled: bool,
        indexed_count: u64,
        last_scanned_epoch_ms: Option<u64>,
    ) -> Result<Self, FormatError> {
        let folder_id = normalize_non_empty(folder_id.into(), "sample_folder.folder_id")?;
        validate_non_empty_path(&path, "sample_folder.path")?;
        Ok(Self {
            folder_id,
            path,
            enabled,
            indexed_count,
            last_scanned_epoch_ms,
        })
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        let _ = Self::new(
            self.folder_id.clone(),
            self.path.clone(),
            self.enabled,
            self.indexed_count,
            self.last_scanned_epoch_ms,
        )?;
        Ok(())
    }
}

impl TryFrom<RawSampleFolderSpec> for SampleFolderSpec {
    type Error = FormatError;

    fn try_from(raw: RawSampleFolderSpec) -> Result<Self, Self::Error> {
        Self::new(
            raw.folder_id,
            raw.path,
            raw.enabled,
            raw.indexed_count,
            raw.last_scanned_epoch_ms,
        )
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawCatalogIndexStatus {
    #[serde(default)]
    is_scanning: bool,
    #[serde(default)]
    active_job_id: Option<JobId>,
    #[serde(default)]
    scanned_files: u64,
    #[serde(default)]
    total_files: u64,
    #[serde(default)]
    indexed_samples: u64,
    #[serde(default)]
    error_count: u64,
    #[serde(default)]
    last_error: Option<Arc<str>>,
}

/// Snapshot of background sample indexing progress and totals.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawCatalogIndexStatus")]
pub struct CatalogIndexStatus {
    #[serde(default)]
    pub is_scanning: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_job_id: Option<JobId>,
    #[serde(default)]
    pub scanned_files: u64,
    #[serde(default)]
    pub total_files: u64,
    #[serde(default)]
    pub indexed_samples: u64,
    #[serde(default)]
    pub error_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<Arc<str>>,
}

impl CatalogIndexStatus {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        is_scanning: bool,
        active_job_id: Option<JobId>,
        scanned_files: u64,
        total_files: u64,
        indexed_samples: u64,
        error_count: u64,
        last_error: Option<Arc<str>>,
    ) -> Result<Self, FormatError> {
        let normalized_error = match last_error {
            Some(msg) => {
                let trimmed = msg.trim();
                if trimmed.is_empty() {
                    return Err(FormatError::EmptyField {
                        field: "catalog_index_status.last_error",
                    });
                }
                if trimmed.len() == msg.len() {
                    Some(msg)
                } else {
                    Some(Arc::from(trimmed))
                }
            }
            None => None,
        };
        Ok(Self {
            is_scanning,
            active_job_id,
            scanned_files,
            total_files,
            indexed_samples,
            error_count,
            last_error: normalized_error,
        })
    }

    /// Returns progress fraction in `0.0..=1.0` for UI progress bar rendering.
    #[must_use]
    pub fn fraction(&self) -> f32 {
        if self.total_files == 0 {
            if self.is_scanning { 0.0 } else { 1.0 }
        } else {
            ((self.scanned_files as f64) / (self.total_files as f64)).clamp(0.0, 1.0) as f32
        }
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        let _ = Self::new(
            self.is_scanning,
            self.active_job_id,
            self.scanned_files,
            self.total_files,
            self.indexed_samples,
            self.error_count,
            self.last_error.clone(),
        )?;
        Ok(())
    }
}

impl TryFrom<RawCatalogIndexStatus> for CatalogIndexStatus {
    type Error = FormatError;

    fn try_from(raw: RawCatalogIndexStatus) -> Result<Self, Self::Error> {
        Self::new(
            raw.is_scanning,
            raw.active_job_id,
            raw.scanned_files,
            raw.total_files,
            raw.indexed_samples,
            raw.error_count,
            raw.last_error,
        )
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawSampleCatalogState {
    #[serde(default)]
    folders: Vec<SampleFolderSpec>,
    #[serde(default)]
    status: CatalogIndexStatus,
}

/// Complete immutable snapshot of configured sample folders and background scan status.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawSampleCatalogState")]
pub struct SampleCatalogState {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub folders: Vec<SampleFolderSpec>,
    #[serde(default)]
    pub status: CatalogIndexStatus,
}

impl SampleCatalogState {
    pub fn new(
        folders: Vec<SampleFolderSpec>,
        status: CatalogIndexStatus,
    ) -> Result<Self, FormatError> {
        status.validate()?;
        let mut seen_ids = BTreeSet::new();
        for folder in &folders {
            folder.validate()?;
            if !seen_ids.insert(folder.folder_id.as_str()) {
                return Err(FormatError::DuplicateId {
                    kind: "SampleFolderSpec",
                    id: folder.folder_id.clone(),
                });
            }
        }
        Ok(Self { folders, status })
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        let _ = Self::new(self.folders.clone(), self.status.clone())?;
        Ok(())
    }
}

impl TryFrom<RawSampleCatalogState> for SampleCatalogState {
    type Error = FormatError;

    fn try_from(raw: RawSampleCatalogState) -> Result<Self, Self::Error> {
        Self::new(raw.folders, raw.status)
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawSampleCatalogQuery {
    #[serde(default)]
    query: String,
    #[serde(default)]
    category: Option<SampleCategory>,
    #[serde(default)]
    target_bpm: Option<f64>,
    #[serde(default)]
    target_key: Option<String>,
    #[serde(default = "default_catalog_query_limit")]
    limit: usize,
}

/// Interactive or programmatic query against the local semantic sample catalog.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawSampleCatalogQuery")]
pub struct SampleCatalogQuery {
    #[serde(default)]
    pub query: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<SampleCategory>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_bpm: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_key: Option<String>,
    #[serde(default = "default_catalog_query_limit")]
    pub limit: usize,
}

impl Default for SampleCatalogQuery {
    fn default() -> Self {
        Self {
            query: String::new(),
            category: None,
            target_bpm: None,
            target_key: None,
            limit: DEFAULT_CATALOG_QUERY_LIMIT,
        }
    }
}

impl SampleCatalogQuery {
    pub fn new(
        query: impl Into<String>,
        category: Option<SampleCategory>,
        target_bpm: Option<f64>,
        target_key: Option<String>,
        limit: usize,
    ) -> Result<Self, FormatError> {
        let query = query.into().trim().to_owned();
        let target_bpm = match target_bpm {
            Some(bpm) => {
                validate_f64_range("sample_catalog_query.target_bpm", bpm, MIN_BPM, MAX_BPM)?;
                Some(round_bpm(bpm))
            }
            None => None,
        };
        let target_key =
            normalize_optional_non_empty(target_key, "sample_catalog_query.target_key")?;
        if !(1..=MAX_CATALOG_QUERY_LIMIT).contains(&limit) {
            return Err(FormatError::OutOfRange {
                field: "sample_catalog_query.limit",
                value: limit as f64,
                min: 1.0,
                max: MAX_CATALOG_QUERY_LIMIT as f64,
            });
        }
        Ok(Self {
            query,
            category,
            target_bpm,
            target_key,
            limit,
        })
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        let _ = Self::new(
            self.query.clone(),
            self.category,
            self.target_bpm,
            self.target_key.clone(),
            self.limit,
        )?;
        Ok(())
    }
}

impl TryFrom<RawSampleCatalogQuery> for SampleCatalogQuery {
    type Error = FormatError;

    fn try_from(raw: RawSampleCatalogQuery) -> Result<Self, Self::Error> {
        Self::new(
            raw.query,
            raw.category,
            raw.target_bpm,
            raw.target_key,
            raw.limit,
        )
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawSampleSearchResponse {
    query: SampleCatalogQuery,
    #[serde(default)]
    matches: Vec<SampleMatch>,
    #[serde(default)]
    elapsed_us: u64,
}

/// Ranked sample search results emitted via `BackendEvent::SampleSearchResults`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawSampleSearchResponse")]
pub struct SampleSearchResponse {
    pub query: SampleCatalogQuery,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matches: Vec<SampleMatch>,
    #[serde(default)]
    pub elapsed_us: u64,
}

impl SampleSearchResponse {
    pub fn new(
        query: SampleCatalogQuery,
        matches: Vec<SampleMatch>,
        elapsed_us: u64,
    ) -> Result<Self, FormatError> {
        query.validate()?;
        Ok(Self {
            query,
            matches,
            elapsed_us,
        })
    }
}

impl TryFrom<RawSampleSearchResponse> for SampleSearchResponse {
    type Error = FormatError;

    fn try_from(raw: RawSampleSearchResponse) -> Result<Self, Self::Error> {
        Self::new(raw.query, raw.matches, raw.elapsed_us)
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawSampleAuditionState {
    is_playing: bool,
    #[serde(default)]
    sample_id: Option<String>,
    #[serde(default)]
    path: Option<PathBuf>,
    #[serde(default)]
    label: Option<Arc<str>>,
    #[serde(default)]
    gain_db: f32,
}

/// Current state of one-shot sample audition playback published via `BackendEvent::SampleAuditionStateChanged`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawSampleAuditionState")]
pub struct SampleAuditionState {
    pub is_playing: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<Arc<str>>,
    #[serde(default)]
    pub gain_db: f32,
}

impl Default for SampleAuditionState {
    fn default() -> Self {
        Self::stopped()
    }
}

impl SampleAuditionState {
    #[must_use]
    pub fn stopped() -> Self {
        Self {
            is_playing: false,
            sample_id: None,
            path: None,
            label: None,
            gain_db: DEFAULT_AUDITION_GAIN_DB,
        }
    }

    pub fn playing(
        sample_id: Option<String>,
        path: PathBuf,
        label: Option<Arc<str>>,
        gain_db: f32,
    ) -> Result<Self, FormatError> {
        validate_non_empty_path(&path, "sample_audition.path")?;
        validate_f32_range("sample_audition.gain_db", gain_db, MIN_GAIN_DB, MAX_GAIN_DB)?;
        let sample_id = normalize_optional_non_empty(sample_id, "sample_audition.sample_id")?;
        let label = match label {
            Some(l) => {
                let trimmed = l.trim();
                if trimmed.is_empty() {
                    return Err(FormatError::EmptyField {
                        field: "sample_audition.label",
                    });
                }
                if trimmed.len() == l.len() {
                    Some(l)
                } else {
                    Some(Arc::from(trimmed))
                }
            }
            None => path
                .file_stem()
                .and_then(|s| s.to_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(Arc::from),
        };
        Ok(Self {
            is_playing: true,
            sample_id,
            path: Some(path),
            label,
            gain_db: round_db_f32(gain_db),
        })
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        validate_f32_range(
            "sample_audition.gain_db",
            self.gain_db,
            MIN_GAIN_DB,
            MAX_GAIN_DB,
        )?;
        if self.is_playing {
            let Some(ref path) = self.path else {
                return Err(FormatError::EmptyField {
                    field: "sample_audition.path",
                });
            };
            validate_non_empty_path(path, "sample_audition.path")?;
        }
        if let Some(ref sid) = self.sample_id
            && sid.trim().is_empty()
        {
            return Err(FormatError::EmptyField {
                field: "sample_audition.sample_id",
            });
        }
        if let Some(ref lbl) = self.label
            && lbl.trim().is_empty()
        {
            return Err(FormatError::EmptyField {
                field: "sample_audition.label",
            });
        }
        Ok(())
    }
}

impl TryFrom<RawSampleAuditionState> for SampleAuditionState {
    type Error = FormatError;

    fn try_from(raw: RawSampleAuditionState) -> Result<Self, Self::Error> {
        validate_f32_range(
            "sample_audition.gain_db",
            raw.gain_db,
            MIN_GAIN_DB,
            MAX_GAIN_DB,
        )?;
        if raw.is_playing {
            let Some(path) = raw.path else {
                return Err(FormatError::EmptyField {
                    field: "sample_audition.path",
                });
            };
            Self::playing(raw.sample_id, path, raw.label, raw.gain_db)
        } else {
            let sample_id =
                normalize_optional_non_empty(raw.sample_id, "sample_audition.sample_id")?;
            if let Some(ref path) = raw.path {
                validate_non_empty_path(path, "sample_audition.path")?;
            }
            let label = match raw.label {
                Some(l) => {
                    let trimmed = l.trim();
                    if trimmed.is_empty() {
                        return Err(FormatError::EmptyField {
                            field: "sample_audition.label",
                        });
                    }
                    if trimmed.len() == l.len() {
                        Some(l)
                    } else {
                        Some(Arc::from(trimmed))
                    }
                }
                None => None,
            };
            Ok(Self {
                is_playing: false,
                sample_id,
                path: raw.path,
                label,
                gain_db: round_db_f32(raw.gain_db),
            })
        }
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawDrumPadBinding {
    pad_index: u8,
    sample_path: Arc<str>,
    #[serde(default)]
    sample_name: Option<Arc<str>>,
    #[serde(default)]
    sample_sha256: Option<Arc<str>>,
}

/// Custom user audio sample mapped onto one of `IsorDrum`'s 16 pads (`0..16`, MIDI `36..=51`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawDrumPadBinding")]
pub struct DrumPadBinding {
    pub pad_index: u8,
    pub sample_path: Arc<str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_name: Option<Arc<str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_sha256: Option<Arc<str>>,
}

impl DrumPadBinding {
    pub fn new(
        pad_index: u8,
        sample_path: impl Into<Arc<str>>,
        sample_name: Option<Arc<str>>,
        sample_sha256: Option<Arc<str>>,
    ) -> Result<Self, FormatError> {
        if usize::from(pad_index) >= DRUM_PAD_COUNT {
            return Err(FormatError::OutOfRange {
                field: "drum_pad.pad_index",
                value: f64::from(pad_index),
                min: 0.0,
                max: (DRUM_PAD_COUNT - 1) as f64,
            });
        }
        let raw_path = sample_path.into();
        let trimmed_path = raw_path.trim();
        if trimmed_path.is_empty() {
            return Err(FormatError::EmptyField {
                field: "drum_pad.sample_path",
            });
        }
        let sample_path: Arc<str> = if trimmed_path.len() == raw_path.len() {
            raw_path
        } else {
            Arc::from(trimmed_path)
        };
        let sample_name = match sample_name {
            Some(name) => {
                let trimmed = name.trim();
                if trimmed.is_empty() {
                    return Err(FormatError::EmptyField {
                        field: "drum_pad.sample_name",
                    });
                }
                if trimmed.len() == name.len() {
                    Some(name)
                } else {
                    Some(Arc::from(trimmed))
                }
            }
            None => None,
        };
        let sample_sha256 = match sample_sha256 {
            Some(hash) => {
                let normalized = validate_sha256_hex(hash.as_ref(), "drum_pad.sample_sha256")?;
                Some(Arc::from(normalized))
            }
            None => None,
        };
        Ok(Self {
            pad_index,
            sample_path,
            sample_name,
            sample_sha256,
        })
    }

    /// MIDI note triggered by this pad (`36..=51`).
    #[must_use]
    pub const fn midi_note(&self) -> u8 {
        DRUM_PAD_BASE_MIDI_NOTE + self.pad_index
    }

    /// Display label for UI pads (explicit `sample_name` or file stem fallback).
    #[must_use]
    pub fn display_name(&self) -> &str {
        if let Some(ref name) = self.sample_name {
            return name.as_ref();
        }
        Path::new(self.sample_path.as_ref())
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(self.sample_path.as_ref())
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        let _ = Self::new(
            self.pad_index,
            self.sample_path.clone(),
            self.sample_name.clone(),
            self.sample_sha256.clone(),
        )?;
        Ok(())
    }
}

impl TryFrom<RawDrumPadBinding> for DrumPadBinding {
    type Error = FormatError;

    fn try_from(raw: RawDrumPadBinding) -> Result<Self, Self::Error> {
        Self::new(
            raw.pad_index,
            raw.sample_path,
            raw.sample_name,
            raw.sample_sha256,
        )
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawSampleDragPayload {
    sample_id: String,
    name: Arc<str>,
    path: PathBuf,
    #[serde(default)]
    sha256: Option<Arc<str>>,
    #[serde(default)]
    category: Option<SampleCategory>,
}

/// Shared GPUI drag-and-drop payload carried from the Sample Browser to `IsorDrum` pads.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawSampleDragPayload")]
pub struct SampleDragPayload {
    pub sample_id: String,
    pub name: Arc<str>,
    pub path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<Arc<str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<SampleCategory>,
}

impl SampleDragPayload {
    pub fn new(
        sample_id: impl Into<String>,
        name: impl Into<Arc<str>>,
        path: PathBuf,
        sha256: Option<Arc<str>>,
        category: Option<SampleCategory>,
    ) -> Result<Self, FormatError> {
        let sample_id = normalize_non_empty(sample_id.into(), "sample_drag.sample_id")?;
        let raw_name = name.into();
        let trimmed_name = raw_name.trim();
        if trimmed_name.is_empty() {
            return Err(FormatError::EmptyField {
                field: "sample_drag.name",
            });
        }
        let name: Arc<str> = if trimmed_name.len() == raw_name.len() {
            raw_name
        } else {
            Arc::from(trimmed_name)
        };
        validate_non_empty_path(&path, "sample_drag.path")?;
        let sha256 = match sha256 {
            Some(h) => Some(Arc::from(validate_sha256_hex(
                h.as_ref(),
                "sample_drag.sha256",
            )?)),
            None => None,
        };
        Ok(Self {
            sample_id,
            name,
            path,
            sha256,
            category,
        })
    }

    /// Builds a [`SampleDragPayload`] directly from a [`SampleMatch`].
    pub fn from_sample_match(sample: &SampleMatch) -> Result<Self, FormatError> {
        Self::new(
            sample.sample_id.clone(),
            Arc::<str>::from(sample.name.as_str()),
            PathBuf::from(&sample.path),
            sample.sha256.as_deref().map(Arc::from),
            sample.category.as_deref().and_then(SampleCategory::parse),
        )
    }
}

impl TryFrom<RawSampleDragPayload> for SampleDragPayload {
    type Error = FormatError;

    fn try_from(raw: RawSampleDragPayload) -> Result<Self, Self::Error> {
        Self::new(raw.sample_id, raw.name, raw.path, raw.sha256, raw.category)
    }
}
