//! Role-scoped `isor-mcp` / `isor-cli` 18-tool schema catalog, `MusicalContextSieve` contracts,
//! interactive `ActionPill` & `QuickChoicePrompt` DTOs, and `MusicalDiffBarState` view models.

use std::collections::BTreeSet;
use std::fmt;
use std::sync::Arc;

use isor_core::{
    BarBeat, ClipId, MAX_BPM, MIN_BPM, PitchClass, RevisionId, ScaleMode, SectionId, TimeSignature,
    TrackId,
};
use schemars::JsonSchema;
use schemars::generate::SchemaSettings;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::catalog::{
    MAX_CREST_FACTOR_DB, MAX_SAMPLE_LUFS, MAX_SPECTRAL_CENTROID_HZ, MIN_CREST_FACTOR_DB,
    MIN_SAMPLE_LUFS, MIN_SPECTRAL_CENTROID_HZ, SampleCategory, SpectralBrightness,
    validate_sha256_hex,
};
use crate::commands::{CrewRole, TurnId};
use crate::format::{
    FormatError, LOW_END_MASKING_MAX_HZ, LOW_END_MASKING_MIN_HZ, MAX_GAIN_DB, MAX_HPF_HZ,
    MAX_MACRO_SLOTS, MAX_RELEASE_MS, MAX_SIDECHAIN_DB, MIN_GAIN_DB, MIN_HPF_HZ, MIN_RELEASE_MS,
    MIN_SIDECHAIN_DB, TRUE_PEAK_WARNING_THRESHOLD_DBTP, round_bpm, round_db_f32, round_norm_f32,
    round_norm_f64, validate_f32_range, validate_f64_range, validate_relative_isor_path,
};
use crate::media::validate_sample_rate;
use crate::rack::{
    MAX_RACK_PARAM_VALUE, MIN_RACK_PARAM_VALUE, MacroBinding, MacroTargetDevice, RackFxSpec,
    RackInstrumentSpec,
};
use crate::score::{
    GridResolution, HumanizeSpec, MAX_MIDI_VELOCITY, MIN_MIDI_VELOCITY, ScoreDiagnostic,
};
use crate::snapshot::{
    AbSlot, ChordEvent, LoopRange, PreviewAcousticUpdate, SessionViewSnapshot, SidechainRoute,
    SongSection, TrackKind,
};
pub use crate::snapshot::{
    AutomationCurveShape, AutomationLaneSnapshot, AutomationPointSpec, SendRoute,
};

/// Canonical header line emitted at the top of every `MusicalContextSieve` markdown block.
pub const SIEVE_HEADER_V1: &str = "<!-- isor-musical-sieve v1 -->";

/// Canonical `MusicalContextSieve` schema version (`1`).
pub const SIEVE_SCHEMA_VERSION: u32 = 1;

/// Minimum allowed token budget on `MusicalSieveQuery`.
pub const SIEVE_MIN_TOKENS_CAP: u32 = 64;

/// Hard upper bound on `MusicalContextSieve` token budget (`<= 400` tokens).
pub const SIEVE_MAX_TOKENS_CAP: u32 = 400;

/// Default sample search limit when omitted (`8`).
pub const DEFAULT_SAMPLE_SEARCH_LIMIT: usize = 8;

/// Maximum sample search limit (`64`).
pub const MAX_SAMPLE_SEARCH_LIMIT: usize = 64;

/// Maximum options allowed in a `QuickChoicePrompt` (`6`).
pub const MAX_QUICK_CHOICE_OPTIONS: usize = 6;

/// Default sidechain ducking release time in milliseconds (`120.0 ms`).
pub const DEFAULT_SIDECHAIN_RELEASE_MS: f32 = 120.0;

fn default_sample_search_limit() -> usize {
    DEFAULT_SAMPLE_SEARCH_LIMIT
}

fn default_true() -> bool {
    true
}

fn default_sieve_max_tokens() -> u32 {
    SIEVE_MAX_TOKENS_CAP
}

fn normalize_non_empty_string(raw: String, field: &'static str) -> Result<String, FormatError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(FormatError::EmptyField { field });
    }
    if trimmed.len() == raw.len() {
        Ok(raw)
    } else {
        Ok(trimmed.to_owned())
    }
}

fn normalize_non_empty_arc_str(
    raw: impl Into<Arc<str>>,
    field: &'static str,
) -> Result<Arc<str>, FormatError> {
    let arc = raw.into();
    let trimmed = arc.trim();
    if trimmed.is_empty() {
        return Err(FormatError::EmptyField { field });
    }
    if trimmed.len() == arc.len() {
        Ok(arc)
    } else {
        Ok(Arc::from(trimmed))
    }
}

fn normalize_optional_string(
    raw: Option<String>,
    field: &'static str,
) -> Result<Option<String>, FormatError> {
    match raw {
        Some(s) => Ok(Some(normalize_non_empty_string(s, field)?)),
        None => Ok(None),
    }
}

fn normalize_optional_arc_str(
    raw: Option<Arc<str>>,
    field: &'static str,
) -> Result<Option<Arc<str>>, FormatError> {
    match raw {
        Some(s) => Ok(Some(normalize_non_empty_arc_str(s, field)?)),
        None => Ok(None),
    }
}

/// Generates a Draft 2020-12 JSON Schema object suitable for `rmcp::model::Tool::input_schema`
/// (`Arc<serde_json::Map<String, serde_json::Value>>`), validating root `"type": "object"` and
/// stripping noisy top-level `"title"` / `"description"` keys.
pub fn draft2020_12_object_schema<T: JsonSchema>() -> Result<Arc<Map<String, Value>>, FormatError> {
    let schema = SchemaSettings::draft2020_12()
        .into_generator()
        .into_root_schema_for::<T>();
    let mut obj = schema
        .as_object()
        .ok_or(FormatError::InvalidJsonSchema(
            "generated schema root is not a JSON object",
        ))?
        .clone();
    if obj.get("type").and_then(Value::as_str) != Some("object") {
        return Err(FormatError::InvalidJsonSchema(
            "MCP tool input_schema requires root type \"object\"",
        ));
    }
    obj.remove("title");
    obj.remove("description");
    Ok(Arc::new(obj))
}

/// Parses a `"<numerator>/<denominator>"` meter string (e.g. `"4/4"`, `"6/8"`) into a [`TimeSignature`].
pub fn parse_time_signature_str(raw: &str) -> Result<TimeSignature, FormatError> {
    let trimmed = raw.trim();
    let Some((num_s, den_s)) = trimmed.split_once('/') else {
        return Err(FormatError::InvalidToolArguments {
            field: "time_sig",
            reason: "expected '<numerator>/<denominator>' meter notation (e.g. '4/4')",
        });
    };
    let numerator: u8 = num_s
        .trim()
        .parse()
        .map_err(|_| FormatError::InvalidToolArguments {
            field: "time_sig",
            reason: "invalid meter numerator",
        })?;
    let denominator: u8 = den_s
        .trim()
        .parse()
        .map_err(|_| FormatError::InvalidToolArguments {
            field: "time_sig",
            reason: "invalid meter denominator",
        })?;
    Ok(TimeSignature::new(numerator, denominator)?)
}

// ---------------------------------------------------------------------------
// 1. Canonical 18 MCP / CLI Tool Identifiers & 4-Role Permission Matrix
// ---------------------------------------------------------------------------

/// Canonical 18 `isor-mcp` / `isor-cli` tool identifiers scoped across the 4 Studio Crew roles.
#[derive(
    Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
pub enum McpToolId {
    #[serde(rename = "session.inspect_range")]
    SessionInspectRange,
    #[serde(rename = "catalog.list_starter_presets")]
    CatalogListStarterPresets,
    #[serde(rename = "session.report_quick_choices")]
    SessionReportQuickChoices,
    #[serde(rename = "session.set_globals")]
    SessionSetGlobals,
    #[serde(rename = "section.upsert_map")]
    SectionUpsertMap,
    #[serde(rename = "chord.set_progression")]
    ChordSetProgression,
    #[serde(rename = "track.manage_roster")]
    TrackManageRoster,
    #[serde(rename = "score.write_clip")]
    ScoreWriteClip,
    #[serde(rename = "score.transform_clip")]
    ScoreTransformClip,
    #[serde(rename = "score.delete_clip")]
    ScoreDeleteClip,
    #[serde(rename = "catalog.search_samples")]
    CatalogSearchSamples,
    #[serde(rename = "catalog.search_plugins")]
    CatalogSearchPlugins,
    #[serde(rename = "rack.configure_chain")]
    RackConfigureChain,
    #[serde(rename = "rack.set_params_and_macros")]
    RackSetParamsAndMacros,
    #[serde(rename = "analysis.bounce_metrics")]
    AnalysisBounceMetrics,
    #[serde(rename = "mixer.set_strips")]
    MixerSetStrips,
    #[serde(rename = "mixer.configure_routing")]
    MixerConfigureRouting,
    #[serde(rename = "mixer.write_automation")]
    MixerWriteAutomation,
}

impl McpToolId {
    /// Complete canonical catalog of all 18 Studio Crew tools in deterministic wire order.
    pub const ALL: [Self; 18] = [
        Self::SessionInspectRange,
        Self::CatalogListStarterPresets,
        Self::SessionReportQuickChoices,
        Self::SessionSetGlobals,
        Self::SectionUpsertMap,
        Self::ChordSetProgression,
        Self::TrackManageRoster,
        Self::ScoreWriteClip,
        Self::ScoreTransformClip,
        Self::ScoreDeleteClip,
        Self::CatalogSearchSamples,
        Self::CatalogSearchPlugins,
        Self::RackConfigureChain,
        Self::RackSetParamsAndMacros,
        Self::AnalysisBounceMetrics,
        Self::MixerSetStrips,
        Self::MixerConfigureRouting,
        Self::MixerWriteAutomation,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SessionInspectRange => "session.inspect_range",
            Self::CatalogListStarterPresets => "catalog.list_starter_presets",
            Self::SessionReportQuickChoices => "session.report_quick_choices",
            Self::SessionSetGlobals => "session.set_globals",
            Self::SectionUpsertMap => "section.upsert_map",
            Self::ChordSetProgression => "chord.set_progression",
            Self::TrackManageRoster => "track.manage_roster",
            Self::ScoreWriteClip => "score.write_clip",
            Self::ScoreTransformClip => "score.transform_clip",
            Self::ScoreDeleteClip => "score.delete_clip",
            Self::CatalogSearchSamples => "catalog.search_samples",
            Self::CatalogSearchPlugins => "catalog.search_plugins",
            Self::RackConfigureChain => "rack.configure_chain",
            Self::RackSetParamsAndMacros => "rack.set_params_and_macros",
            Self::AnalysisBounceMetrics => "analysis.bounce_metrics",
            Self::MixerSetStrips => "mixer.set_strips",
            Self::MixerConfigureRouting => "mixer.configure_routing",
            Self::MixerWriteAutomation => "mixer.write_automation",
        }
    }

    #[must_use]
    pub fn from_wire_name(name: &str) -> Option<Self> {
        match name.trim() {
            "session.inspect_range" => Some(Self::SessionInspectRange),
            "catalog.list_starter_presets" => Some(Self::CatalogListStarterPresets),
            "session.report_quick_choices" => Some(Self::SessionReportQuickChoices),
            "session.set_globals" => Some(Self::SessionSetGlobals),
            "section.upsert_map" => Some(Self::SectionUpsertMap),
            "chord.set_progression" => Some(Self::ChordSetProgression),
            "track.manage_roster" => Some(Self::TrackManageRoster),
            "score.write_clip" => Some(Self::ScoreWriteClip),
            "score.transform_clip" => Some(Self::ScoreTransformClip),
            "score.delete_clip" => Some(Self::ScoreDeleteClip),
            "catalog.search_samples" => Some(Self::CatalogSearchSamples),
            "catalog.search_plugins" => Some(Self::CatalogSearchPlugins),
            "rack.configure_chain" => Some(Self::RackConfigureChain),
            "rack.set_params_and_macros" => Some(Self::RackSetParamsAndMacros),
            "analysis.bounce_metrics" => Some(Self::AnalysisBounceMetrics),
            "mixer.set_strips" => Some(Self::MixerSetStrips),
            "mixer.configure_routing" => Some(Self::MixerConfigureRouting),
            "mixer.write_automation" => Some(Self::MixerWriteAutomation),
            _ => None,
        }
    }

    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::SessionInspectRange => {
                "Inspect sections, chords, score excerpts, and rack/mixer parameters over a bar window."
            }
            Self::CatalogListStarterPresets => {
                "List built-in Core Rack instrument/FX starter presets and groove templates."
            }
            Self::SessionReportQuickChoices => {
                "Emit non-blocking quick-choice chips to the Studio Crew chat UI when user intent needs clarification."
            }
            Self::SessionSetGlobals => {
                "Update global session tempo, time signature, key signature, or Scale-Lock in preview state."
            }
            Self::SectionUpsertMap => {
                "Replace or update the sorted, non-overlapping song section map in preview state."
            }
            Self::ChordSetProgression => {
                "Write a bar-anchored chord progression DSL segment onto the global chord track in preview state."
            }
            Self::TrackManageRoster => {
                "Create, rename, reorder, delete, or set register hints on tracks in preview state."
            }
            Self::ScoreWriteClip => {
                "Compile an IsorScore v1 clip onto a MIDI track in preview state with Scale-Lock diagnostics."
            }
            Self::ScoreTransformClip => {
                "Transpose, quantize, set groove/humanize, scale velocity, or duplicate a MIDI clip in preview state."
            }
            Self::ScoreDeleteClip => "Remove a MIDI clip from a track in preview state.",
            Self::CatalogSearchSamples => {
                "Search indexed local audio samples by query, category, and approximate BPM/key."
            }
            Self::CatalogSearchPlugins => {
                "Search installed CLAP and VST3 instrument or effect plugins and their primary parameters."
            }
            Self::RackConfigureChain => {
                "Configure a track's primary instrument and ordered FX chain in preview state."
            }
            Self::RackSetParamsAndMacros => {
                "Update rack device parameter values and 8-Knob Smart Macro bindings in preview state."
            }
            Self::AnalysisBounceMetrics => {
                "Run an offline bounce over a bar range and report LUFS, True-Peak dBTP, clipping, and low-end masking."
            }
            Self::MixerSetStrips => {
                "Adjust track mixer strip gain, pan, mute, solo, and high-pass filter cutoff in preview state."
            }
            Self::MixerConfigureRouting => {
                "Configure auxiliary bus sends and external sidechain ducking links in preview state."
            }
            Self::MixerWriteAutomation => {
                "Write a validated musical breakpoint automation curve for a track parameter in preview state."
            }
        }
    }

    /// Returns `None` for the 3 shared tools and `Some(role)` for the 15 role-exclusive tools.
    #[must_use]
    pub const fn exclusive_owner(self) -> Option<CrewRole> {
        match self {
            Self::SessionInspectRange
            | Self::CatalogListStarterPresets
            | Self::SessionReportQuickChoices => None,
            Self::SessionSetGlobals
            | Self::SectionUpsertMap
            | Self::ChordSetProgression
            | Self::TrackManageRoster => Some(CrewRole::Producer),
            Self::ScoreWriteClip | Self::ScoreTransformClip | Self::ScoreDeleteClip => {
                Some(CrewRole::Composer)
            }
            Self::CatalogSearchSamples
            | Self::CatalogSearchPlugins
            | Self::RackConfigureChain
            | Self::RackSetParamsAndMacros => Some(CrewRole::Sound),
            Self::AnalysisBounceMetrics
            | Self::MixerSetStrips
            | Self::MixerConfigureRouting
            | Self::MixerWriteAutomation => Some(CrewRole::Mixer),
        }
    }

    /// Returns `true` when invoking the tool does not mutate `preview_state` or preview branch metrics.
    #[must_use]
    pub const fn is_read_only(self) -> bool {
        matches!(
            self,
            Self::SessionInspectRange
                | Self::CatalogListStarterPresets
                | Self::SessionReportQuickChoices
                | Self::CatalogSearchSamples
                | Self::CatalogSearchPlugins
        )
    }

    /// Returns `true` when invoking the tool forks/mutates musical `preview_state` and stages `.isor/` files.
    #[must_use]
    pub const fn mutates_preview_state(self) -> bool {
        !self.is_read_only() && !matches!(self, Self::AnalysisBounceMetrics)
    }

    #[must_use]
    pub const fn is_allowed_for(self, role: CrewRole) -> bool {
        match self.exclusive_owner() {
            None => true,
            Some(owner) => matches!(
                (owner, role),
                (CrewRole::Producer, CrewRole::Producer)
                    | (CrewRole::Composer, CrewRole::Composer)
                    | (CrewRole::Sound, CrewRole::Sound)
                    | (CrewRole::Mixer, CrewRole::Mixer)
            ),
        }
    }

    /// Returns the deterministic ordered tool catalog visible to `role`
    /// (`7` for `Producer`, `6` for `Composer`, `7` for `Sound`, `7` for `Mixer`).
    #[must_use]
    pub fn tools_for_role(role: CrewRole) -> Vec<Self> {
        Self::ALL
            .into_iter()
            .filter(|tool| tool.is_allowed_for(role))
            .collect()
    }

    /// Generates the Draft 2020-12 root `"type": "object"` JSON Schema for this tool's arguments.
    pub fn input_json_schema(self) -> Result<Arc<Map<String, Value>>, FormatError> {
        match self {
            Self::SessionInspectRange => draft2020_12_object_schema::<InspectRangeArgs>(),
            Self::CatalogListStarterPresets => {
                draft2020_12_object_schema::<ListStarterPresetsArgs>()
            }
            Self::SessionReportQuickChoices => {
                draft2020_12_object_schema::<ReportQuickChoicesArgs>()
            }
            Self::SessionSetGlobals => draft2020_12_object_schema::<SessionSetGlobalsArgs>(),
            Self::SectionUpsertMap => draft2020_12_object_schema::<SectionUpsertMapArgs>(),
            Self::ChordSetProgression => draft2020_12_object_schema::<ChordSetProgressionArgs>(),
            Self::TrackManageRoster => draft2020_12_object_schema::<TrackManageRosterArgs>(),
            Self::ScoreWriteClip => draft2020_12_object_schema::<ScoreWriteClipArgs>(),
            Self::ScoreTransformClip => draft2020_12_object_schema::<ScoreTransformClipArgs>(),
            Self::ScoreDeleteClip => draft2020_12_object_schema::<ScoreDeleteClipArgs>(),
            Self::CatalogSearchSamples => draft2020_12_object_schema::<CatalogSearchSamplesArgs>(),
            Self::CatalogSearchPlugins => draft2020_12_object_schema::<CatalogSearchPluginsArgs>(),
            Self::RackConfigureChain => draft2020_12_object_schema::<RackConfigureChainArgs>(),
            Self::RackSetParamsAndMacros => {
                draft2020_12_object_schema::<RackSetParamsAndMacrosArgs>()
            }
            Self::AnalysisBounceMetrics => {
                draft2020_12_object_schema::<AnalysisBounceMetricsArgs>()
            }
            Self::MixerSetStrips => draft2020_12_object_schema::<MixerSetStripsArgs>(),
            Self::MixerConfigureRouting => {
                draft2020_12_object_schema::<MixerConfigureRoutingArgs>()
            }
            Self::MixerWriteAutomation => draft2020_12_object_schema::<MixerWriteAutomationArgs>(),
        }
    }
}

impl fmt::Display for McpToolId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

// ---------------------------------------------------------------------------
// 2. ActionPill, QuickChoicePrompt & MusicalDiffBarState (Zone 4 UI Contracts)
// ---------------------------------------------------------------------------

/// Non-zero monotonic identifier for an interactive Studio Crew [`ActionPill`].
#[derive(
    Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(try_from = "u64", into = "u64")]
pub struct ActionPillId(u64);

impl ActionPillId {
    pub const FIRST: Self = Self(1);

    pub const fn new(value: u64) -> Result<Self, FormatError> {
        if value == 0 {
            return Err(FormatError::OutOfRange {
                field: "action_pill.id",
                value: 0.0,
                min: 1.0,
                max: u64::MAX as f64,
            });
        }
        Ok(Self(value))
    }

    #[must_use]
    pub const fn as_u64(self) -> u64 {
        self.0
    }

    #[must_use]
    pub const fn next(self) -> Self {
        Self(self.0.saturating_add(1))
    }

    #[must_use]
    pub fn debug_selector(self) -> String {
        format!("action-pill-{}", self.0)
    }
}

impl TryFrom<u64> for ActionPillId {
    type Error = FormatError;

    fn try_from(value: u64) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<ActionPillId> for u64 {
    fn from(id: ActionPillId) -> Self {
        id.0
    }
}

impl fmt::Display for ActionPillId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
struct RawActionPillTarget {
    #[serde(default)]
    bar_range: Option<LoopRange>,
    #[serde(default)]
    track_id: Option<TrackId>,
    #[serde(default)]
    clip_id: Option<ClipId>,
}

/// Audition jump target attached to an [`ActionPill`] (`bar_range`, `track_id`, `clip_id`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawActionPillTarget")]
pub struct ActionPillTarget {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bar_range: Option<LoopRange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_id: Option<TrackId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clip_id: Option<ClipId>,
}

impl ActionPillTarget {
    pub fn new(
        bar_range: Option<LoopRange>,
        track_id: Option<TrackId>,
        clip_id: Option<ClipId>,
    ) -> Result<Self, FormatError> {
        if let Some(lr) = bar_range {
            lr.validate()?;
        }
        if clip_id.is_some() && track_id.is_none() {
            return Err(FormatError::InvalidToolArguments {
                field: "action_pill.target.clip_id",
                reason: "clip_id target requires an accompanying track_id",
            });
        }
        Ok(Self {
            bar_range,
            track_id,
            clip_id,
        })
    }

    #[must_use]
    pub fn with_bar_range(mut self, bar_range: LoopRange) -> Self {
        self.bar_range = Some(bar_range);
        self
    }

    #[must_use]
    pub fn with_track(mut self, track_id: TrackId) -> Self {
        self.track_id = Some(track_id);
        self
    }

    #[must_use]
    pub fn with_clip(mut self, track_id: TrackId, clip_id: ClipId) -> Self {
        self.track_id = Some(track_id);
        self.clip_id = Some(clip_id);
        self
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        let _ = Self::new(self.bar_range, self.track_id.clone(), self.clip_id.clone())?;
        Ok(())
    }
}

impl TryFrom<RawActionPillTarget> for ActionPillTarget {
    type Error = FormatError;

    fn try_from(raw: RawActionPillTarget) -> Result<Self, Self::Error> {
        Self::new(raw.bar_range, raw.track_id, raw.clip_id)
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawActionPill {
    id: ActionPillId,
    #[serde(default)]
    turn_id: Option<TurnId>,
    role: CrewRole,
    tool: McpToolId,
    summary: Arc<str>,
    #[serde(default)]
    target: ActionPillTarget,
    #[serde(default)]
    preview_revision: Option<RevisionId>,
}

/// Interactive chat-feed mutation card clicking to select target track/clip and loop target bars.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawActionPill")]
pub struct ActionPill {
    pub id: ActionPillId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<TurnId>,
    pub role: CrewRole,
    pub tool: McpToolId,
    pub summary: Arc<str>,
    pub target: ActionPillTarget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_revision: Option<RevisionId>,
}

impl ActionPill {
    pub fn new(
        id: ActionPillId,
        turn_id: Option<TurnId>,
        role: CrewRole,
        tool: McpToolId,
        summary: impl Into<Arc<str>>,
        target: ActionPillTarget,
        preview_revision: Option<RevisionId>,
    ) -> Result<Self, FormatError> {
        let summary = normalize_non_empty_arc_str(summary, "action_pill.summary")?;
        if !tool.is_allowed_for(role) {
            return Err(FormatError::InvalidToolArguments {
                field: "action_pill.tool",
                reason: "tool is not permitted for the specified Studio Crew role",
            });
        }
        target.validate()?;
        Ok(Self {
            id,
            turn_id,
            role,
            tool,
            summary,
            target,
            preview_revision,
        })
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        let _ = Self::new(
            self.id,
            self.turn_id,
            self.role,
            self.tool,
            Arc::clone(&self.summary),
            self.target.clone(),
            self.preview_revision,
        )?;
        Ok(())
    }
}

impl TryFrom<RawActionPill> for ActionPill {
    type Error = FormatError;

    fn try_from(raw: RawActionPill) -> Result<Self, Self::Error> {
        Self::new(
            raw.id,
            raw.turn_id,
            raw.role,
            raw.tool,
            raw.summary,
            raw.target,
            raw.preview_revision,
        )
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawQuickChoiceOption {
    /// Stable option identifier (non-empty).
    id: Arc<str>,
    /// User-facing button label (non-empty).
    label: Arc<str>,
    /// Optional concise subtitle explaining the musical trade-off.
    #[serde(default)]
    description: Option<Arc<str>>,
}

/// Single clickable option chip inside a non-blocking [`QuickChoicePrompt`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawQuickChoiceOption")]
pub struct QuickChoiceOption {
    pub id: Arc<str>,
    pub label: Arc<str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<Arc<str>>,
}

impl QuickChoiceOption {
    pub fn new(
        id: impl Into<Arc<str>>,
        label: impl Into<Arc<str>>,
        description: Option<Arc<str>>,
    ) -> Result<Self, FormatError> {
        let id = normalize_non_empty_arc_str(id, "quick_choice.option.id")?;
        let label = normalize_non_empty_arc_str(label, "quick_choice.option.label")?;
        let description =
            normalize_optional_arc_str(description, "quick_choice.option.description")?;
        Ok(Self {
            id,
            label,
            description,
        })
    }

    #[must_use]
    pub fn debug_selector(&self) -> String {
        format!("quick-choice-option-{}", self.id)
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        let _ = Self::new(
            Arc::clone(&self.id),
            Arc::clone(&self.label),
            self.description.clone(),
        )?;
        Ok(())
    }
}

impl TryFrom<RawQuickChoiceOption> for QuickChoiceOption {
    type Error = FormatError;

    fn try_from(raw: RawQuickChoiceOption) -> Result<Self, Self::Error> {
        Self::new(raw.id, raw.label, raw.description)
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawQuickChoicePrompt {
    #[serde(default)]
    turn_id: Option<TurnId>,
    role: CrewRole,
    question: Arc<str>,
    options: Vec<QuickChoiceOption>,
}

/// Non-blocking clarification prompt rendered as clickable chips in Zone 4 Studio Crew Chat.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawQuickChoicePrompt")]
pub struct QuickChoicePrompt {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<TurnId>,
    pub role: CrewRole,
    pub question: Arc<str>,
    pub options: Arc<[QuickChoiceOption]>,
}

impl QuickChoicePrompt {
    pub fn new(
        turn_id: Option<TurnId>,
        role: CrewRole,
        question: impl Into<Arc<str>>,
        options: Vec<QuickChoiceOption>,
    ) -> Result<Self, FormatError> {
        let question = normalize_non_empty_arc_str(question, "quick_choice.question")?;
        if options.is_empty() || options.len() > MAX_QUICK_CHOICE_OPTIONS {
            return Err(FormatError::OutOfRange {
                field: "quick_choice.options.len",
                value: options.len() as f64,
                min: 1.0,
                max: MAX_QUICK_CHOICE_OPTIONS as f64,
            });
        }
        let mut seen_ids = BTreeSet::new();
        for opt in &options {
            opt.validate()?;
            if !seen_ids.insert(opt.id.to_string()) {
                return Err(FormatError::DuplicateId {
                    kind: "QuickChoiceOption.id",
                    id: opt.id.to_string(),
                });
            }
        }
        Ok(Self {
            turn_id,
            role,
            question,
            options: Arc::from(options),
        })
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        let _ = Self::new(
            self.turn_id,
            self.role,
            Arc::clone(&self.question),
            self.options.to_vec(),
        )?;
        Ok(())
    }
}

impl TryFrom<RawQuickChoicePrompt> for QuickChoicePrompt {
    type Error = FormatError;

    fn try_from(raw: RawQuickChoicePrompt) -> Result<Self, Self::Error> {
        Self::new(raw.turn_id, raw.role, raw.question, raw.options)
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawMusicalDiffBarState {
    visible: bool,
    active_ab_slot: AbSlot,
    undo_redo_locked: bool,
    summary: Arc<str>,
    #[serde(default)]
    base_revision: Option<RevisionId>,
    #[serde(default)]
    preview_revision: Option<RevisionId>,
    #[serde(default)]
    integrated_lufs: Option<f32>,
    #[serde(default)]
    true_peak_dbtp: Option<f32>,
    #[serde(default)]
    clipped_samples: u64,
    #[serde(default)]
    has_peak_warning: bool,
    #[serde(default)]
    base_integrated_lufs: Option<f32>,
    #[serde(default)]
    base_true_peak_dbtp: Option<f32>,
    #[serde(default)]
    lufs_delta: Option<f32>,
    #[serde(default)]
    true_peak_delta_dbtp: Option<f32>,
    #[serde(default)]
    low_end_masking_count: u32,
    #[serde(default)]
    low_end_masking_summary: Option<Arc<str>>,
    #[serde(default)]
    has_low_end_masking_warning: bool,
    #[serde(default)]
    clipping_tracks: Vec<TrackId>,
    #[serde(default)]
    masking_tracks: Vec<TrackId>,
}

/// Derived view-model for the Sticky Musical Diff A/B Bar in Zone 4 (`isor-chat-ui` / `isor-workspace`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawMusicalDiffBarState")]
pub struct MusicalDiffBarState {
    pub visible: bool,
    pub active_ab_slot: AbSlot,
    pub undo_redo_locked: bool,
    pub summary: Arc<str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_revision: Option<RevisionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_revision: Option<RevisionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integrated_lufs: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub true_peak_dbtp: Option<f32>,
    pub clipped_samples: u64,
    pub has_peak_warning: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_integrated_lufs: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_true_peak_dbtp: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lufs_delta: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub true_peak_delta_dbtp: Option<f32>,
    #[serde(default)]
    pub low_end_masking_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub low_end_masking_summary: Option<Arc<str>>,
    #[serde(default)]
    pub has_low_end_masking_warning: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub clipping_tracks: Vec<TrackId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub masking_tracks: Vec<TrackId>,
}

impl MusicalDiffBarState {
    #[must_use]
    pub fn from_snapshot(snapshot: &SessionViewSnapshot) -> Self {
        if !snapshot.has_pending_preview {
            return Self {
                visible: false,
                active_ab_slot: snapshot.active_ab_slot,
                undo_redo_locked: false,
                summary: Arc::from(""),
                base_revision: None,
                preview_revision: None,
                integrated_lufs: None,
                true_peak_dbtp: None,
                clipped_samples: 0,
                has_peak_warning: false,
                base_integrated_lufs: None,
                base_true_peak_dbtp: None,
                lufs_delta: None,
                true_peak_delta_dbtp: None,
                low_end_masking_count: 0,
                low_end_masking_summary: None,
                has_low_end_masking_warning: false,
                clipping_tracks: Vec::new(),
                masking_tracks: Vec::new(),
            };
        }

        match snapshot.pending_diff {
            Some(ref diff) => Self {
                visible: true,
                active_ab_slot: snapshot.active_ab_slot,
                undo_redo_locked: true,
                summary: Arc::clone(&diff.summary),
                base_revision: Some(diff.base_revision),
                preview_revision: Some(diff.preview_revision),
                integrated_lufs: diff.integrated_lufs,
                true_peak_dbtp: diff.true_peak_dbtp,
                clipped_samples: diff.clipped_samples,
                has_peak_warning: diff.has_peak_warning(),
                base_integrated_lufs: diff.base_integrated_lufs,
                base_true_peak_dbtp: diff.base_true_peak_dbtp,
                lufs_delta: diff.lufs_delta(),
                true_peak_delta_dbtp: diff.true_peak_delta_dbtp(),
                low_end_masking_count: diff.low_end_masking_count,
                low_end_masking_summary: diff.low_end_masking_summary.clone(),
                has_low_end_masking_warning: diff.has_low_end_masking(),
                clipping_tracks: diff.clipping_tracks.clone(),
                masking_tracks: diff.masking_tracks.clone(),
            },
            None => Self {
                visible: true,
                active_ab_slot: snapshot.active_ab_slot,
                undo_redo_locked: true,
                summary: Arc::from("Pending preview"),
                base_revision: None,
                preview_revision: Some(snapshot.revision_id),
                integrated_lufs: None,
                true_peak_dbtp: None,
                clipped_samples: 0,
                has_peak_warning: false,
                base_integrated_lufs: None,
                base_true_peak_dbtp: None,
                lufs_delta: None,
                true_peak_delta_dbtp: None,
                low_end_masking_count: 0,
                low_end_masking_summary: None,
                has_low_end_masking_warning: false,
                clipping_tracks: Vec::new(),
                masking_tracks: Vec::new(),
            },
        }
    }
}

impl TryFrom<RawMusicalDiffBarState> for MusicalDiffBarState {
    type Error = FormatError;

    fn try_from(raw: RawMusicalDiffBarState) -> Result<Self, Self::Error> {
        if raw.visible && raw.summary.trim().is_empty() {
            return Err(FormatError::EmptyField {
                field: "musical_diff_bar.summary",
            });
        }
        if raw.undo_redo_locked != raw.visible {
            return Err(FormatError::InvalidToolArguments {
                field: "musical_diff_bar.undo_redo_locked",
                reason: "undo_redo_locked must match visible (has_pending_preview)",
            });
        }
        let integrated_lufs = match raw.integrated_lufs {
            Some(lufs) => {
                validate_f32_range("musical_diff_bar.integrated_lufs", lufs, -200.0, 48.0)?;
                Some(round_db_f32(lufs))
            }
            None => None,
        };
        let true_peak_dbtp = match raw.true_peak_dbtp {
            Some(tp) => {
                validate_f32_range("musical_diff_bar.true_peak_dbtp", tp, -200.0, 48.0)?;
                Some(round_db_f32(tp))
            }
            None => None,
        };
        let base_integrated_lufs = match raw.base_integrated_lufs {
            Some(lufs) => {
                validate_f32_range("musical_diff_bar.base_integrated_lufs", lufs, -200.0, 48.0)?;
                Some(round_db_f32(lufs))
            }
            None => None,
        };
        let base_true_peak_dbtp = match raw.base_true_peak_dbtp {
            Some(tp) => {
                validate_f32_range("musical_diff_bar.base_true_peak_dbtp", tp, -200.0, 48.0)?;
                Some(round_db_f32(tp))
            }
            None => None,
        };
        let lufs_delta = match (integrated_lufs, base_integrated_lufs) {
            (Some(preview), Some(base)) => Some(round_db_f32(preview - base)),
            _ => None,
        };
        let true_peak_delta_dbtp = match (true_peak_dbtp, base_true_peak_dbtp) {
            (Some(preview), Some(base)) => Some(round_db_f32(preview - base)),
            _ => None,
        };
        let mut seen_clip = BTreeSet::new();
        let clipping_tracks: Vec<TrackId> = raw
            .clipping_tracks
            .into_iter()
            .filter(|id| seen_clip.insert(id.clone()))
            .collect();
        let mut seen_mask = BTreeSet::new();
        let masking_tracks: Vec<TrackId> = raw
            .masking_tracks
            .into_iter()
            .filter(|id| seen_mask.insert(id.clone()))
            .collect();
        let low_end_masking_summary = raw.low_end_masking_summary.and_then(|s| {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else if trimmed.len() == s.len() {
                Some(s)
            } else {
                Some(Arc::from(trimmed))
            }
        });
        let computed_warning = raw.clipped_samples > 0
            || true_peak_dbtp.is_some_and(|tp| tp > TRUE_PEAK_WARNING_THRESHOLD_DBTP)
            || !clipping_tracks.is_empty();
        let computed_masking = raw.low_end_masking_count > 0 || !masking_tracks.is_empty();
        let _ = (
            raw.has_peak_warning,
            raw.has_low_end_masking_warning,
            raw.lufs_delta,
            raw.true_peak_delta_dbtp,
        );
        Ok(Self {
            visible: raw.visible,
            active_ab_slot: raw.active_ab_slot,
            undo_redo_locked: raw.undo_redo_locked,
            summary: raw.summary,
            base_revision: raw.base_revision,
            preview_revision: raw.preview_revision,
            integrated_lufs,
            true_peak_dbtp,
            clipped_samples: raw.clipped_samples,
            has_peak_warning: computed_warning,
            base_integrated_lufs,
            base_true_peak_dbtp,
            lufs_delta,
            true_peak_delta_dbtp,
            low_end_masking_count: raw.low_end_masking_count,
            low_end_masking_summary,
            has_low_end_masking_warning: computed_masking,
            clipping_tracks,
            masking_tracks,
        })
    }
}

// ---------------------------------------------------------------------------
// 3. MusicalContextSieve (`< 20ms` / `< 5ms` on 32 tracks, `<= 400` tokens)
// ---------------------------------------------------------------------------

/// Deterministic, zero-allocation conservative upper-bound token estimator for
/// `MusicalContextSieve` markdown blocks.
///
/// Combines UTF-8 byte density (`bytes / 4`) with lexical identifier (`5` bytes/token) and
/// punctuation/operator (`2` bytes/token) runs so `estimated_tokens <= max_tokens` is strictly
/// monotonic and verifiable without external BPE tokenizer binaries.
#[must_use]
pub fn estimate_sieve_tokens(text: &str) -> u32 {
    if text.is_empty() {
        return 0;
    }
    let bytes = text.as_bytes();
    let byte_est = bytes.len().div_ceil(4);

    let mut run_tokens: usize = 0;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b.is_ascii_alphanumeric() || b == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            run_tokens = run_tokens.saturating_add((i - start).div_ceil(5));
        } else {
            let start = i;
            i += 1;
            while i < bytes.len()
                && !bytes[i].is_ascii_whitespace()
                && !(bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_')
            {
                i += 1;
            }
            run_tokens = run_tokens.saturating_add((i - start).div_ceil(2));
        }
    }

    byte_est.max(run_tokens).min(u32::MAX as usize) as u32
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawSieveAcousticAlert {
    kind: String,
    #[serde(default)]
    band_hz: Option<(u32, u32)>,
    tracks: Vec<TrackId>,
    #[serde(default)]
    bars: Option<(u32, u32)>,
    suggestion: String,
}

/// Acoustic alert entry summarized in the `[ACOUSTIC_ALERTS]` section of [`MusicalContextSieve`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawSieveAcousticAlert")]
pub struct SieveAcousticAlert {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub band_hz: Option<(u32, u32)>,
    pub tracks: Vec<TrackId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bars: Option<(u32, u32)>,
    pub suggestion: String,
}

impl SieveAcousticAlert {
    pub fn new(
        kind: impl Into<String>,
        band_hz: Option<(u32, u32)>,
        tracks: Vec<TrackId>,
        bars: Option<(u32, u32)>,
        suggestion: impl Into<String>,
    ) -> Result<Self, FormatError> {
        let kind = normalize_non_empty_string(kind.into(), "sieve.alert.kind")?;
        let suggestion = normalize_non_empty_string(suggestion.into(), "sieve.alert.suggestion")?;
        if tracks.is_empty() {
            return Err(FormatError::EmptyField {
                field: "sieve.alert.tracks",
            });
        }
        if let Some((lo, hi)) = band_hz
            && (lo == 0 || hi <= lo)
        {
            return Err(FormatError::OutOfRange {
                field: "sieve.alert.band_hz",
                value: f64::from(hi),
                min: f64::from(lo).max(1.0) + 1.0,
                max: f64::from(u32::MAX),
            });
        }
        if let Some((start, end)) = bars
            && (start == 0 || end <= start)
        {
            return Err(FormatError::OutOfRange {
                field: "sieve.alert.bars",
                value: f64::from(end),
                min: f64::from(start).max(1.0) + 1.0,
                max: f64::from(u32::MAX),
            });
        }
        Ok(Self {
            kind,
            band_hz,
            tracks,
            bars,
            suggestion,
        })
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        let _ = Self::new(
            self.kind.clone(),
            self.band_hz,
            self.tracks.clone(),
            self.bars,
            self.suggestion.clone(),
        )?;
        Ok(())
    }
}

impl TryFrom<RawSieveAcousticAlert> for SieveAcousticAlert {
    type Error = FormatError;

    fn try_from(raw: RawSieveAcousticAlert) -> Result<Self, Self::Error> {
        Self::new(raw.kind, raw.band_hz, raw.tracks, raw.bars, raw.suggestion)
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawMusicalSieveQuery {
    #[serde(default)]
    focus_bars: Option<LoopRange>,
    #[serde(default)]
    selected_tracks: Vec<TrackId>,
    #[serde(default)]
    acoustic_alerts: Vec<SieveAcousticAlert>,
    #[serde(default = "default_sieve_max_tokens")]
    #[schemars(range(min = 64, max = 400))]
    max_tokens: u32,
}

/// Focus parameters for building a deterministic [`MusicalContextSieve`] (`max_tokens` in `64..=400`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawMusicalSieveQuery")]
pub struct MusicalSieveQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus_bars: Option<LoopRange>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub selected_tracks: Vec<TrackId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub acoustic_alerts: Vec<SieveAcousticAlert>,
    pub max_tokens: u32,
}

impl MusicalSieveQuery {
    pub fn new(
        focus_bars: Option<LoopRange>,
        selected_tracks: Vec<TrackId>,
        acoustic_alerts: Vec<SieveAcousticAlert>,
        max_tokens: u32,
    ) -> Result<Self, FormatError> {
        if let Some(lr) = focus_bars {
            lr.validate()?;
        }
        for alert in &acoustic_alerts {
            alert.validate()?;
        }
        if !(SIEVE_MIN_TOKENS_CAP..=SIEVE_MAX_TOKENS_CAP).contains(&max_tokens) {
            return Err(FormatError::OutOfRange {
                field: "sieve_query.max_tokens",
                value: f64::from(max_tokens),
                min: f64::from(SIEVE_MIN_TOKENS_CAP),
                max: f64::from(SIEVE_MAX_TOKENS_CAP),
            });
        }
        Ok(Self {
            focus_bars,
            selected_tracks,
            acoustic_alerts,
            max_tokens,
        })
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        let _ = Self::new(
            self.focus_bars,
            self.selected_tracks.clone(),
            self.acoustic_alerts.clone(),
            self.max_tokens,
        )?;
        Ok(())
    }
}

impl Default for MusicalSieveQuery {
    fn default() -> Self {
        Self {
            focus_bars: None,
            selected_tracks: Vec::new(),
            acoustic_alerts: Vec::new(),
            max_tokens: SIEVE_MAX_TOKENS_CAP,
        }
    }
}

impl TryFrom<RawMusicalSieveQuery> for MusicalSieveQuery {
    type Error = FormatError;

    fn try_from(raw: RawMusicalSieveQuery) -> Result<Self, Self::Error> {
        Self::new(
            raw.focus_bars,
            raw.selected_tracks,
            raw.acoustic_alerts,
            raw.max_tokens,
        )
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawMusicalContextSieve {
    schema_version: u32,
    revision_id: RevisionId,
    focus_bars: LoopRange,
    #[serde(default)]
    selected_tracks: Vec<TrackId>,
    included_track_count: u32,
    truncated_track_count: u32,
    #[schemars(range(min = 1, max = 400))]
    estimated_tokens: u32,
    markdown: String,
}

/// Deterministic `<20ms` (`<5ms` on 32 tracks), `<= 400`-token musical context block prepended to ACP turns.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawMusicalContextSieve")]
pub struct MusicalContextSieve {
    pub schema_version: u32,
    pub revision_id: RevisionId,
    pub focus_bars: LoopRange,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub selected_tracks: Vec<TrackId>,
    pub included_track_count: u32,
    pub truncated_track_count: u32,
    pub estimated_tokens: u32,
    pub markdown: String,
}

impl MusicalContextSieve {
    pub fn new(
        revision_id: RevisionId,
        focus_bars: LoopRange,
        selected_tracks: Vec<TrackId>,
        included_track_count: u32,
        truncated_track_count: u32,
        markdown: impl Into<String>,
    ) -> Result<Self, FormatError> {
        focus_bars.validate()?;
        let markdown = markdown.into();
        if !markdown.starts_with(SIEVE_HEADER_V1) {
            return Err(FormatError::InvalidMusicalSieve(
                "sieve markdown must start with '<!-- isor-musical-sieve v1 -->'",
            ));
        }
        let estimated_tokens = estimate_sieve_tokens(&markdown);
        if estimated_tokens > SIEVE_MAX_TOKENS_CAP {
            return Err(FormatError::OutOfRange {
                field: "sieve.estimated_tokens",
                value: f64::from(estimated_tokens),
                min: 1.0,
                max: f64::from(SIEVE_MAX_TOKENS_CAP),
            });
        }
        Ok(Self {
            schema_version: SIEVE_SCHEMA_VERSION,
            revision_id,
            focus_bars,
            selected_tracks,
            included_track_count,
            truncated_track_count,
            estimated_tokens,
            markdown,
        })
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        if self.schema_version != SIEVE_SCHEMA_VERSION {
            return Err(FormatError::UnsupportedSchemaVersion {
                found: self.schema_version,
            });
        }
        self.focus_bars.validate()?;
        if !self.markdown.starts_with(SIEVE_HEADER_V1) {
            return Err(FormatError::InvalidMusicalSieve(
                "sieve markdown must start with '<!-- isor-musical-sieve v1 -->'",
            ));
        }
        let actual_tokens = estimate_sieve_tokens(&self.markdown);
        if self.estimated_tokens == 0
            || self.estimated_tokens > SIEVE_MAX_TOKENS_CAP
            || actual_tokens > SIEVE_MAX_TOKENS_CAP
        {
            return Err(FormatError::OutOfRange {
                field: "sieve.estimated_tokens",
                value: f64::from(self.estimated_tokens.max(actual_tokens)),
                min: 1.0,
                max: f64::from(SIEVE_MAX_TOKENS_CAP),
            });
        }
        Ok(())
    }
}

impl TryFrom<RawMusicalContextSieve> for MusicalContextSieve {
    type Error = FormatError;

    fn try_from(raw: RawMusicalContextSieve) -> Result<Self, Self::Error> {
        let sieve = Self {
            schema_version: raw.schema_version,
            revision_id: raw.revision_id,
            focus_bars: raw.focus_bars,
            selected_tracks: raw.selected_tracks,
            included_track_count: raw.included_track_count,
            truncated_track_count: raw.truncated_track_count,
            estimated_tokens: raw.estimated_tokens,
            markdown: raw.markdown,
        };
        sieve.validate()?;
        Ok(sieve)
    }
}

// ---------------------------------------------------------------------------
// 4. SharedMutationResult & All 18 Typed Tool Input / Output Contracts
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawMcpMutationResult {
    tool: McpToolId,
    role: CrewRole,
    preview_revision: RevisionId,
    summary: String,
    action_pill: ActionPill,
    #[serde(default)]
    staged_file: Option<String>,
}

/// Standard structured acknowledgment returned by mutating Studio Crew MCP tools.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawMcpMutationResult")]
pub struct McpMutationResult {
    pub tool: McpToolId,
    pub role: CrewRole,
    pub preview_revision: RevisionId,
    pub summary: String,
    pub action_pill: ActionPill,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staged_file: Option<String>,
}

impl McpMutationResult {
    pub fn new(
        tool: McpToolId,
        role: CrewRole,
        preview_revision: RevisionId,
        summary: impl Into<String>,
        action_pill: ActionPill,
        staged_file: Option<String>,
    ) -> Result<Self, FormatError> {
        if !tool.is_allowed_for(role) {
            return Err(FormatError::InvalidToolArguments {
                field: "mutation.tool",
                reason: "tool is not permitted for the specified Studio Crew role",
            });
        }
        let summary = normalize_non_empty_string(summary.into(), "mutation.summary")?;
        action_pill.validate()?;
        if let Some(ref rel) = staged_file {
            validate_relative_isor_path(rel, "mutation.staged_file")?;
            if !role.can_write_isor_path(rel) {
                return Err(FormatError::InvalidToolArguments {
                    field: "mutation.staged_file",
                    reason: "staged_file violates disjoint role .isor/ path ownership",
                });
            }
        }
        Ok(Self {
            tool,
            role,
            preview_revision,
            summary,
            action_pill,
            staged_file,
        })
    }
}

impl TryFrom<RawMcpMutationResult> for McpMutationResult {
    type Error = FormatError;

    fn try_from(raw: RawMcpMutationResult) -> Result<Self, Self::Error> {
        Self::new(
            raw.tool,
            raw.role,
            raw.preview_revision,
            raw.summary,
            raw.action_pill,
            raw.staged_file,
        )
    }
}

// --- Tool 1: `session.inspect_range` ---

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawInspectRangeArgs {
    /// Inclusive 1-indexed start bar (`>= 1`).
    #[schemars(range(min = 1))]
    bar_start: u32,
    /// Exclusive 1-indexed end bar (`> bar_start`).
    #[schemars(range(min = 2))]
    bar_end: u32,
    /// Optional subset of track IDs to inspect (inspects all tracks when omitted).
    #[serde(default)]
    track_ids: Option<Vec<TrackId>>,
}

/// Input parameters for `session.inspect_range`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawInspectRangeArgs")]
pub struct InspectRangeArgs {
    pub bar_start: u32,
    pub bar_end: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_ids: Option<Vec<TrackId>>,
}

impl InspectRangeArgs {
    pub fn new(
        bar_start: u32,
        bar_end: u32,
        track_ids: Option<Vec<TrackId>>,
    ) -> Result<Self, FormatError> {
        if bar_start == 0 || bar_end <= bar_start {
            return Err(FormatError::OutOfRange {
                field: "inspect_range.bar_end",
                value: f64::from(bar_end),
                min: f64::from(bar_start).max(1.0) + 1.0,
                max: f64::from(u32::MAX),
            });
        }
        Ok(Self {
            bar_start,
            bar_end,
            track_ids,
        })
    }
}

impl TryFrom<RawInspectRangeArgs> for InspectRangeArgs {
    type Error = FormatError;

    fn try_from(raw: RawInspectRangeArgs) -> Result<Self, Self::Error> {
        Self::new(raw.bar_start, raw.bar_end, raw.track_ids)
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawTrackRangeInspection {
    track_id: TrackId,
    name: String,
    kind: TrackKind,
    #[serde(default)]
    register_hint: Option<String>,
    gain_db: f32,
    pan: f32,
    mute: bool,
    solo: bool,
    #[serde(default)]
    hpf_hz: Option<f32>,
    #[serde(default)]
    instrument_kind: Option<String>,
    #[serde(default)]
    fx_kinds: Vec<String>,
    #[serde(default)]
    score_excerpt: Option<String>,
    #[serde(default)]
    midi_clip_count: u32,
    #[serde(default)]
    audio_clip_count: u32,
}

/// Per-track slice summary returned inside [`InspectRangeResult`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawTrackRangeInspection")]
pub struct TrackRangeInspection {
    pub track_id: TrackId,
    pub name: String,
    pub kind: TrackKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub register_hint: Option<String>,
    pub gain_db: f32,
    pub pan: f32,
    pub mute: bool,
    pub solo: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hpf_hz: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instrument_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fx_kinds: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score_excerpt: Option<String>,
    pub midi_clip_count: u32,
    pub audio_clip_count: u32,
}

impl TryFrom<RawTrackRangeInspection> for TrackRangeInspection {
    type Error = FormatError;

    fn try_from(raw: RawTrackRangeInspection) -> Result<Self, Self::Error> {
        let name = normalize_non_empty_string(raw.name, "inspect_range.track.name")?;
        validate_f32_range(
            "inspect_range.track.gain_db",
            raw.gain_db,
            MIN_GAIN_DB,
            MAX_GAIN_DB,
        )?;
        validate_f32_range("inspect_range.track.pan", raw.pan, -1.0, 1.0)?;
        let hpf_hz = match raw.hpf_hz {
            Some(hz) => {
                validate_f32_range("inspect_range.track.hpf_hz", hz, MIN_HPF_HZ, MAX_HPF_HZ)?;
                Some(round_db_f32(hz))
            }
            None => None,
        };
        Ok(Self {
            track_id: raw.track_id,
            name,
            kind: raw.kind,
            register_hint: normalize_optional_string(
                raw.register_hint,
                "inspect_range.track.register_hint",
            )?,
            gain_db: round_db_f32(raw.gain_db),
            pan: round_db_f32(raw.pan),
            mute: raw.mute,
            solo: raw.solo,
            hpf_hz,
            instrument_kind: normalize_optional_string(
                raw.instrument_kind,
                "inspect_range.track.instrument_kind",
            )?,
            fx_kinds: raw.fx_kinds,
            score_excerpt: raw.score_excerpt,
            midi_clip_count: raw.midi_clip_count,
            audio_clip_count: raw.audio_clip_count,
        })
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawInspectRangeResult {
    revision_id: RevisionId,
    has_pending_preview: bool,
    bpm: f64,
    time_signature: String,
    key_signature: String,
    scale_lock: bool,
    #[serde(default)]
    sections: Vec<SongSection>,
    #[serde(default)]
    chords: Vec<String>,
    #[serde(default)]
    tracks: Vec<TrackRangeInspection>,
}

/// Structured output returned by `session.inspect_range`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawInspectRangeResult")]
pub struct InspectRangeResult {
    pub revision_id: RevisionId,
    pub has_pending_preview: bool,
    pub bpm: f64,
    pub time_signature: String,
    pub key_signature: String,
    pub scale_lock: bool,
    pub sections: Vec<SongSection>,
    pub chords: Vec<String>,
    pub tracks: Vec<TrackRangeInspection>,
}

impl TryFrom<RawInspectRangeResult> for InspectRangeResult {
    type Error = FormatError;

    fn try_from(raw: RawInspectRangeResult) -> Result<Self, Self::Error> {
        validate_f64_range("inspect_range.bpm", raw.bpm, MIN_BPM, MAX_BPM)?;
        let time_signature =
            normalize_non_empty_string(raw.time_signature, "inspect_range.time_signature")?;
        let key_signature =
            normalize_non_empty_string(raw.key_signature, "inspect_range.key_signature")?;
        Ok(Self {
            revision_id: raw.revision_id,
            has_pending_preview: raw.has_pending_preview,
            bpm: round_bpm(raw.bpm),
            time_signature,
            key_signature,
            scale_lock: raw.scale_lock,
            sections: raw.sections,
            chords: raw.chords,
            tracks: raw.tracks,
        })
    }
}

// --- Tool 2: `catalog.list_starter_presets` ---

/// Filter category for `catalog.list_starter_presets`.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StarterPresetCategory {
    #[default]
    All,
    Instrument,
    Fx,
    Groove,
}

#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
struct RawListStarterPresetsArgs {
    /// Optional preset category filter (`all`, `instrument`, `fx`, `groove`).
    #[serde(default)]
    category: Option<StarterPresetCategory>,
}

/// Input parameters for `catalog.list_starter_presets`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawListStarterPresetsArgs")]
pub struct ListStarterPresetsArgs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<StarterPresetCategory>,
}

impl TryFrom<RawListStarterPresetsArgs> for ListStarterPresetsArgs {
    type Error = FormatError;

    fn try_from(raw: RawListStarterPresetsArgs) -> Result<Self, Self::Error> {
        Ok(Self {
            category: raw.category,
        })
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawStarterPresetDescriptor {
    id: String,
    name: String,
    category: StarterPresetCategory,
    #[serde(default)]
    device_wire_id: Option<String>,
    description: String,
}

/// Built-in Core Rack or groove starter preset entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawStarterPresetDescriptor")]
pub struct StarterPresetDescriptor {
    pub id: String,
    pub name: String,
    pub category: StarterPresetCategory,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_wire_id: Option<String>,
    pub description: String,
}

impl StarterPresetDescriptor {
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        category: StarterPresetCategory,
        device_wire_id: Option<String>,
        description: impl Into<String>,
    ) -> Result<Self, FormatError> {
        Ok(Self {
            id: normalize_non_empty_string(id.into(), "starter_preset.id")?,
            name: normalize_non_empty_string(name.into(), "starter_preset.name")?,
            category,
            device_wire_id: normalize_optional_string(
                device_wire_id,
                "starter_preset.device_wire_id",
            )?,
            description: normalize_non_empty_string(
                description.into(),
                "starter_preset.description",
            )?,
        })
    }
}

impl TryFrom<RawStarterPresetDescriptor> for StarterPresetDescriptor {
    type Error = FormatError;

    fn try_from(raw: RawStarterPresetDescriptor) -> Result<Self, Self::Error> {
        Self::new(
            raw.id,
            raw.name,
            raw.category,
            raw.device_wire_id,
            raw.description,
        )
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawListStarterPresetsResult {
    #[serde(default)]
    presets: Vec<StarterPresetDescriptor>,
}

/// Structured output returned by `catalog.list_starter_presets`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawListStarterPresetsResult")]
pub struct ListStarterPresetsResult {
    pub presets: Vec<StarterPresetDescriptor>,
}

impl TryFrom<RawListStarterPresetsResult> for ListStarterPresetsResult {
    type Error = FormatError;

    fn try_from(raw: RawListStarterPresetsResult) -> Result<Self, Self::Error> {
        Ok(Self {
            presets: raw.presets,
        })
    }
}

// --- Tool 3: `session.report_quick_choices` ---

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawReportQuickChoicesArgs {
    /// Concise clarification question for the user.
    question: String,
    /// `1..=6` clickable option chips with unique `id`s.
    options: Vec<QuickChoiceOption>,
}

/// Input parameters for `session.report_quick_choices`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawReportQuickChoicesArgs")]
pub struct ReportQuickChoicesArgs {
    pub question: String,
    pub options: Vec<QuickChoiceOption>,
}

impl ReportQuickChoicesArgs {
    pub fn new(
        question: impl Into<String>,
        options: Vec<QuickChoiceOption>,
    ) -> Result<Self, FormatError> {
        let question =
            normalize_non_empty_string(question.into(), "report_quick_choices.question")?;
        let _ =
            QuickChoicePrompt::new(None, CrewRole::Producer, question.as_str(), options.clone())?;
        Ok(Self { question, options })
    }

    pub fn into_prompt(
        self,
        turn_id: Option<TurnId>,
        role: CrewRole,
    ) -> Result<QuickChoicePrompt, FormatError> {
        QuickChoicePrompt::new(turn_id, role, self.question, self.options)
    }
}

impl TryFrom<RawReportQuickChoicesArgs> for ReportQuickChoicesArgs {
    type Error = FormatError;

    fn try_from(raw: RawReportQuickChoicesArgs) -> Result<Self, Self::Error> {
        Self::new(raw.question, raw.options)
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawReportQuickChoicesResult {
    delivered: bool,
    prompt: QuickChoicePrompt,
}

/// Structured output returned by `session.report_quick_choices`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawReportQuickChoicesResult")]
pub struct ReportQuickChoicesResult {
    pub delivered: bool,
    pub prompt: QuickChoicePrompt,
}

impl TryFrom<RawReportQuickChoicesResult> for ReportQuickChoicesResult {
    type Error = FormatError;

    fn try_from(raw: RawReportQuickChoicesResult) -> Result<Self, Self::Error> {
        raw.prompt.validate()?;
        Ok(Self {
            delivered: raw.delivered,
            prompt: raw.prompt,
        })
    }
}

// --- Tool 4: `session.set_globals` (`@producer`) ---

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawSessionSetGlobalsArgs {
    /// Session tempo in BPM (`1.0..=999.0`).
    #[serde(default)]
    #[schemars(range(min = 1.0, max = 999.0))]
    bpm: Option<f64>,
    /// Musical meter signature formatted as `"<numerator>/<denominator>"` (e.g. `"4/4"`, `"6/8"`).
    #[serde(default)]
    time_sig: Option<String>,
    /// Musical key root pitch class (e.g. `"C"`, `"F#"`, `"Bb"`).
    #[serde(default)]
    key_root: Option<String>,
    /// Tonal or modal scale template.
    #[serde(default)]
    scale_mode: Option<ScaleMode>,
    /// Enable or disable Scale-Lock enforcement on tonal MIDI clips.
    #[serde(default)]
    scale_lock: Option<bool>,
}

/// Input parameters for `session.set_globals` (`@producer` exclusive).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawSessionSetGlobalsArgs")]
pub struct SessionSetGlobalsArgs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bpm: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_sig: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scale_mode: Option<ScaleMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scale_lock: Option<bool>,
}

impl SessionSetGlobalsArgs {
    pub fn new(
        bpm: Option<f64>,
        time_sig: Option<String>,
        key_root: Option<String>,
        scale_mode: Option<ScaleMode>,
        scale_lock: Option<bool>,
    ) -> Result<Self, FormatError> {
        if bpm.is_none()
            && time_sig.is_none()
            && key_root.is_none()
            && scale_mode.is_none()
            && scale_lock.is_none()
        {
            return Err(FormatError::InvalidToolArguments {
                field: "session.set_globals",
                reason: "at least one global parameter must be specified",
            });
        }
        let normalized_bpm = match bpm {
            Some(b) => {
                validate_f64_range("session.set_globals.bpm", b, MIN_BPM, MAX_BPM)?;
                Some(round_bpm(b))
            }
            None => None,
        };
        let normalized_ts = match time_sig {
            Some(raw) => {
                let ts = parse_time_signature_str(&raw)?;
                Some(ts.to_string())
            }
            None => None,
        };
        let normalized_root = match key_root {
            Some(raw) => {
                let trimmed = raw.trim();
                let _ = PitchClass::parse(trimmed)?;
                Some(trimmed.to_owned())
            }
            None => None,
        };
        Ok(Self {
            bpm: normalized_bpm,
            time_sig: normalized_ts,
            key_root: normalized_root,
            scale_mode,
            scale_lock,
        })
    }

    pub fn parsed_time_signature(&self) -> Result<Option<TimeSignature>, FormatError> {
        match self.time_sig {
            Some(ref raw) => Ok(Some(parse_time_signature_str(raw)?)),
            None => Ok(None),
        }
    }

    pub fn parsed_key_root(&self) -> Result<Option<PitchClass>, FormatError> {
        match self.key_root {
            Some(ref raw) => Ok(Some(PitchClass::parse(raw)?)),
            None => Ok(None),
        }
    }
}

impl TryFrom<RawSessionSetGlobalsArgs> for SessionSetGlobalsArgs {
    type Error = FormatError;

    fn try_from(raw: RawSessionSetGlobalsArgs) -> Result<Self, Self::Error> {
        Self::new(
            raw.bpm,
            raw.time_sig,
            raw.key_root,
            raw.scale_mode,
            raw.scale_lock,
        )
    }
}

// --- Tool 5: `section.upsert_map` (`@producer`) ---

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawSectionUpsertSpec {
    id: SectionId,
    name: String,
    #[schemars(range(min = 1))]
    bar_start: u32,
    #[schemars(range(min = 1))]
    length_bars: u32,
    #[serde(default)]
    energy_hint: Option<String>,
    #[serde(default)]
    color: Option<String>,
}

/// Arrangement section specification inside [`SectionUpsertMapArgs`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawSectionUpsertSpec")]
pub struct SectionUpsertSpec {
    pub id: SectionId,
    pub name: String,
    pub bar_start: u32,
    pub length_bars: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub energy_hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
}

impl SectionUpsertSpec {
    pub fn new(
        id: SectionId,
        name: impl Into<String>,
        bar_start: u32,
        length_bars: u32,
        energy_hint: Option<String>,
        color: Option<String>,
    ) -> Result<Self, FormatError> {
        let name = normalize_non_empty_string(name.into(), "section.name")?;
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
        let energy_hint = normalize_optional_string(energy_hint, "section.energy_hint")?;
        let color = normalize_optional_string(color, "section.color")?;
        Ok(Self {
            id,
            name,
            bar_start,
            length_bars,
            energy_hint,
            color,
        })
    }

    #[must_use]
    pub fn end_bar_exclusive(&self) -> u64 {
        u64::from(self.bar_start) + u64::from(self.length_bars)
    }

    pub fn to_song_section(&self, default_color: &str) -> Result<SongSection, FormatError> {
        let resolved_color = self.color.as_deref().unwrap_or(default_color);
        SongSection::new(
            self.id.clone(),
            self.name.as_str(),
            self.bar_start,
            self.length_bars,
            resolved_color,
        )?
        .with_energy_hint(self.energy_hint.as_ref())
    }
}

impl TryFrom<RawSectionUpsertSpec> for SectionUpsertSpec {
    type Error = FormatError;

    fn try_from(raw: RawSectionUpsertSpec) -> Result<Self, Self::Error> {
        Self::new(
            raw.id,
            raw.name,
            raw.bar_start,
            raw.length_bars,
            raw.energy_hint,
            raw.color,
        )
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawSectionUpsertMapArgs {
    /// Non-empty, non-overlapping arrangement section definitions.
    sections: Vec<SectionUpsertSpec>,
}

/// Input parameters for `section.upsert_map` (`@producer` exclusive).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawSectionUpsertMapArgs")]
pub struct SectionUpsertMapArgs {
    pub sections: Vec<SectionUpsertSpec>,
}

impl SectionUpsertMapArgs {
    pub fn new(mut sections: Vec<SectionUpsertSpec>) -> Result<Self, FormatError> {
        if sections.is_empty() {
            return Err(FormatError::EmptyField {
                field: "section.upsert_map.sections",
            });
        }
        let mut seen_ids = BTreeSet::new();
        for sec in &sections {
            if !seen_ids.insert(sec.id.clone()) {
                return Err(FormatError::DuplicateId {
                    kind: "SectionId",
                    id: sec.id.to_string(),
                });
            }
        }
        sections.sort_by_key(|s| s.bar_start);
        for pair in sections.windows(2) {
            if pair[0].end_bar_exclusive() > u64::from(pair[1].bar_start) {
                return Err(FormatError::OverlappingSections {
                    first: pair[0].id.to_string(),
                    second: pair[1].id.to_string(),
                    bar: pair[1].bar_start,
                });
            }
        }
        Ok(Self { sections })
    }
}

impl TryFrom<RawSectionUpsertMapArgs> for SectionUpsertMapArgs {
    type Error = FormatError;

    fn try_from(raw: RawSectionUpsertMapArgs) -> Result<Self, Self::Error> {
        Self::new(raw.sections)
    }
}

// --- Tool 6: `chord.set_progression` (`@producer`) ---

fn validate_chord_symbol_token(symbol: &str, raw_dsl: &str) -> Result<(), FormatError> {
    let bytes = symbol.as_bytes();
    if bytes.is_empty() || symbol.chars().any(char::is_whitespace) {
        return Err(FormatError::InvalidChordEvent {
            raw: raw_dsl.to_owned(),
            reason: "chord symbol must be a single non-empty token",
        });
    }
    let valid_head = matches!(bytes[0], b'A'..=b'G') || symbol == "N.C.";
    if !valid_head {
        return Err(FormatError::InvalidChordEvent {
            raw: raw_dsl.to_owned(),
            reason: "chord symbol must start with an uppercase pitch root A..=G (or N.C.)",
        });
    }
    Ok(())
}

fn validate_chord_progression_dsl_syntax(bar_start: u32, dsl: &str) -> Result<u32, FormatError> {
    if bar_start == 0 {
        return Err(FormatError::OutOfRange {
            field: "chord.bar_start",
            value: 0.0,
            min: 1.0,
            max: f64::from(u32::MAX),
        });
    }
    let trimmed = dsl.trim();
    if trimmed.is_empty() {
        return Err(FormatError::EmptyField {
            field: "chord.chords_dsl",
        });
    }

    let mut cur_bar = bar_start;

    for raw_seg in trimmed.split('|') {
        let seg = raw_seg.trim();
        if seg.is_empty() {
            return Err(FormatError::InvalidChordEvent {
                raw: dsl.to_owned(),
                reason: "empty chord segment between '|' separators",
            });
        }

        if let Some((sym_part, bars_part)) = seg.split_once(':') {
            let symbol = sym_part.trim();
            validate_chord_symbol_token(symbol, dsl)?;
            let bars: u32 =
                bars_part
                    .trim()
                    .parse()
                    .map_err(|_| FormatError::InvalidChordEvent {
                        raw: dsl.to_owned(),
                        reason: "invalid integer bar duration after ':'",
                    })?;
            if bars == 0 {
                return Err(FormatError::InvalidChordEvent {
                    raw: dsl.to_owned(),
                    reason: "chord bar duration after ':' must be >= 1",
                });
            }
            cur_bar = cur_bar.checked_add(bars).ok_or(FormatError::OutOfRange {
                field: "chord.end_bar",
                value: f64::from(u32::MAX),
                min: 1.0,
                max: f64::from(u32::MAX),
            })?;
        } else {
            let tokens: Vec<&str> = seg.split_whitespace().collect();
            if !(1..=32).contains(&tokens.len()) {
                return Err(FormatError::InvalidChordEvent {
                    raw: dsl.to_owned(),
                    reason: "sub-bar chord count must be in 1..=32",
                });
            }
            for tok in &tokens {
                validate_chord_symbol_token(tok, dsl)?;
            }
            cur_bar = cur_bar.checked_add(1).ok_or(FormatError::OutOfRange {
                field: "chord.end_bar",
                value: f64::from(u32::MAX),
                min: 1.0,
                max: f64::from(u32::MAX),
            })?;
        }
    }

    Ok(cur_bar)
}

/// Deterministic parser for `chord.set_progression` DSL strings such as
/// `"Fm9:2 | Cm7:2 | DbMaj7:2 | C7alt:2"` (where `:<bars>` defaults to `1` bar).
///
/// Returns `(end_bar_exclusive, events)`.
pub fn parse_chord_progression_dsl(
    bar_start: u32,
    dsl: &str,
    beats_per_bar: u8,
) -> Result<(u32, Vec<ChordEvent>), FormatError> {
    if bar_start == 0 {
        return Err(FormatError::OutOfRange {
            field: "chord.bar_start",
            value: 0.0,
            min: 1.0,
            max: f64::from(u32::MAX),
        });
    }
    if beats_per_bar == 0 || beats_per_bar > 32 {
        return Err(FormatError::OutOfRange {
            field: "chord.beats_per_bar",
            value: f64::from(beats_per_bar),
            min: 1.0,
            max: 32.0,
        });
    }
    let _ = validate_chord_progression_dsl_syntax(bar_start, dsl)?;
    let trimmed = dsl.trim();

    let mut cur_bar = bar_start;
    let mut events = Vec::new();

    for raw_seg in trimmed.split('|') {
        let seg = raw_seg.trim();
        if let Some((sym_part, bars_part)) = seg.split_once(':') {
            let symbol = sym_part.trim();
            let bars: u32 =
                bars_part
                    .trim()
                    .parse()
                    .map_err(|_| FormatError::InvalidChordEvent {
                        raw: dsl.to_owned(),
                        reason: "invalid integer bar duration after ':'",
                    })?;
            events.push(ChordEvent::new(BarBeat::new(cur_bar, 1, 0), symbol)?);
            cur_bar = cur_bar.checked_add(bars).ok_or(FormatError::OutOfRange {
                field: "chord.end_bar",
                value: f64::from(u32::MAX),
                min: 1.0,
                max: f64::from(u32::MAX),
            })?;
        } else {
            let tokens: Vec<&str> = seg.split_whitespace().collect();
            if tokens.len() == 1 {
                events.push(ChordEvent::new(BarBeat::new(cur_bar, 1, 0), tokens[0])?);
                cur_bar = cur_bar.checked_add(1).ok_or(FormatError::OutOfRange {
                    field: "chord.end_bar",
                    value: f64::from(u32::MAX),
                    min: 1.0,
                    max: f64::from(u32::MAX),
                })?;
            } else {
                let bpb = usize::from(beats_per_bar);
                if !bpb.is_multiple_of(tokens.len()) {
                    return Err(FormatError::InvalidChordEvent {
                        raw: dsl.to_owned(),
                        reason: "sub-bar chord count must evenly divide beats_per_bar",
                    });
                }
                let step = (bpb / tokens.len()) as u8;
                for (idx, tok) in tokens.iter().enumerate() {
                    let beat = 1_u8.saturating_add((idx as u8).saturating_mul(step));
                    events.push(ChordEvent::new(BarBeat::new(cur_bar, beat, 0), *tok)?);
                }
                cur_bar = cur_bar.checked_add(1).ok_or(FormatError::OutOfRange {
                    field: "chord.end_bar",
                    value: f64::from(u32::MAX),
                    min: 1.0,
                    max: f64::from(u32::MAX),
                })?;
            }
        }
    }

    Ok((cur_bar, events))
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawChordSetProgressionArgs {
    /// 1-indexed bar where the progression starts (`>= 1`).
    #[schemars(range(min = 1))]
    bar_start: u32,
    /// Pipe-separated progression DSL, e.g. `"Fm9:2 | Cm7:2 | DbMaj7:2 | C7alt:2"`.
    chords_dsl: String,
}

/// Input parameters for `chord.set_progression` (`@producer` exclusive).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawChordSetProgressionArgs")]
pub struct ChordSetProgressionArgs {
    pub bar_start: u32,
    pub chords_dsl: String,
}

impl ChordSetProgressionArgs {
    pub fn new(bar_start: u32, chords_dsl: impl Into<String>) -> Result<Self, FormatError> {
        let chords_dsl = normalize_non_empty_string(chords_dsl.into(), "chord.chords_dsl")?;
        let _ = validate_chord_progression_dsl_syntax(bar_start, &chords_dsl)?;
        Ok(Self {
            bar_start,
            chords_dsl,
        })
    }

    pub fn parse_events(&self, beats_per_bar: u8) -> Result<(u32, Vec<ChordEvent>), FormatError> {
        parse_chord_progression_dsl(self.bar_start, &self.chords_dsl, beats_per_bar)
    }
}

impl TryFrom<RawChordSetProgressionArgs> for ChordSetProgressionArgs {
    type Error = FormatError;

    fn try_from(raw: RawChordSetProgressionArgs) -> Result<Self, Self::Error> {
        Self::new(raw.bar_start, raw.chords_dsl)
    }
}

// --- Tool 7: `track.manage_roster` (`@producer`) ---

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case")]
enum RawTrackRosterOp {
    CreateTrack {
        track_id: TrackId,
        name: String,
        kind: TrackKind,
        #[serde(default)]
        register_hint: Option<String>,
    },
    RenameTrack {
        track_id: TrackId,
        name: String,
    },
    ReorderTrack {
        track_id: TrackId,
        target_index: usize,
    },
    DeleteTrack {
        track_id: TrackId,
    },
    SetRegisterHint {
        track_id: TrackId,
        #[serde(default)]
        register_hint: Option<String>,
    },
}

/// Tagged track roster mutation inside [`TrackManageRosterArgs`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case", try_from = "RawTrackRosterOp")]
pub enum TrackRosterOp {
    CreateTrack {
        track_id: TrackId,
        name: String,
        kind: TrackKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        register_hint: Option<String>,
    },
    RenameTrack {
        track_id: TrackId,
        name: String,
    },
    ReorderTrack {
        track_id: TrackId,
        target_index: usize,
    },
    DeleteTrack {
        track_id: TrackId,
    },
    SetRegisterHint {
        track_id: TrackId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        register_hint: Option<String>,
    },
}

impl TrackRosterOp {
    pub fn validate(&self) -> Result<(), FormatError> {
        match self {
            Self::CreateTrack {
                name,
                register_hint,
                ..
            } => {
                if name.trim().is_empty() {
                    return Err(FormatError::EmptyField {
                        field: "track.create_track.name",
                    });
                }
                if let Some(h) = register_hint
                    && h.trim().is_empty()
                {
                    return Err(FormatError::EmptyField {
                        field: "track.create_track.register_hint",
                    });
                }
                Ok(())
            }
            Self::RenameTrack { name, .. } => {
                if name.trim().is_empty() {
                    return Err(FormatError::EmptyField {
                        field: "track.rename_track.name",
                    });
                }
                Ok(())
            }
            Self::SetRegisterHint { register_hint, .. } => {
                if let Some(h) = register_hint
                    && h.trim().is_empty()
                {
                    return Err(FormatError::EmptyField {
                        field: "track.set_register_hint.register_hint",
                    });
                }
                Ok(())
            }
            Self::ReorderTrack { .. } | Self::DeleteTrack { .. } => Ok(()),
        }
    }
}

impl TryFrom<RawTrackRosterOp> for TrackRosterOp {
    type Error = FormatError;

    fn try_from(raw: RawTrackRosterOp) -> Result<Self, Self::Error> {
        let op = match raw {
            RawTrackRosterOp::CreateTrack {
                track_id,
                name,
                kind,
                register_hint,
            } => Self::CreateTrack {
                track_id,
                name: normalize_non_empty_string(name, "track.create_track.name")?,
                kind,
                register_hint: normalize_optional_string(
                    register_hint,
                    "track.create_track.register_hint",
                )?,
            },
            RawTrackRosterOp::RenameTrack { track_id, name } => Self::RenameTrack {
                track_id,
                name: normalize_non_empty_string(name, "track.rename_track.name")?,
            },
            RawTrackRosterOp::ReorderTrack {
                track_id,
                target_index,
            } => Self::ReorderTrack {
                track_id,
                target_index,
            },
            RawTrackRosterOp::DeleteTrack { track_id } => Self::DeleteTrack { track_id },
            RawTrackRosterOp::SetRegisterHint {
                track_id,
                register_hint,
            } => Self::SetRegisterHint {
                track_id,
                register_hint: normalize_optional_string(
                    register_hint,
                    "track.set_register_hint.register_hint",
                )?,
            },
        };
        op.validate()?;
        Ok(op)
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawTrackManageRosterArgs {
    /// Ordered non-empty batch of track roster operations.
    ops: Vec<TrackRosterOp>,
}

/// Input parameters for `track.manage_roster` (`@producer` exclusive).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawTrackManageRosterArgs")]
pub struct TrackManageRosterArgs {
    pub ops: Vec<TrackRosterOp>,
}

impl TrackManageRosterArgs {
    pub fn new(ops: Vec<TrackRosterOp>) -> Result<Self, FormatError> {
        if ops.is_empty() {
            return Err(FormatError::EmptyField {
                field: "track.manage_roster.ops",
            });
        }
        for op in &ops {
            op.validate()?;
        }
        Ok(Self { ops })
    }
}

impl TryFrom<RawTrackManageRosterArgs> for TrackManageRosterArgs {
    type Error = FormatError;

    fn try_from(raw: RawTrackManageRosterArgs) -> Result<Self, Self::Error> {
        Self::new(raw.ops)
    }
}

// --- Tool 8: `score.write_clip` (`@composer`) ---

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawScoreWriteClipArgs {
    track_id: TrackId,
    clip_id: ClipId,
    #[schemars(range(min = 1))]
    bar_start: u32,
    #[schemars(range(min = 1))]
    length_bars: u32,
    isor_score_dsl: String,
}

/// Input parameters for `score.write_clip` (`@composer` exclusive).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawScoreWriteClipArgs")]
pub struct ScoreWriteClipArgs {
    pub track_id: TrackId,
    pub clip_id: ClipId,
    pub bar_start: u32,
    pub length_bars: u32,
    pub isor_score_dsl: String,
}

impl ScoreWriteClipArgs {
    pub fn new(
        track_id: TrackId,
        clip_id: ClipId,
        bar_start: u32,
        length_bars: u32,
        isor_score_dsl: impl Into<String>,
    ) -> Result<Self, FormatError> {
        if bar_start == 0
            || length_bars == 0
            || u64::from(bar_start).saturating_add(u64::from(length_bars)) - 1 > u64::from(u32::MAX)
        {
            return Err(FormatError::InvalidClipSpan {
                id: clip_id.to_string(),
                bar_start,
                length_bars,
                loop_bars: None,
            });
        }
        let isor_score_dsl = isor_score_dsl.into();
        if isor_score_dsl.trim().is_empty() {
            return Err(FormatError::EmptyField {
                field: "score.write_clip.isor_score_dsl",
            });
        }
        Ok(Self {
            track_id,
            clip_id,
            bar_start,
            length_bars,
            isor_score_dsl,
        })
    }
}

impl TryFrom<RawScoreWriteClipArgs> for ScoreWriteClipArgs {
    type Error = FormatError;

    fn try_from(raw: RawScoreWriteClipArgs) -> Result<Self, Self::Error> {
        Self::new(
            raw.track_id,
            raw.clip_id,
            raw.bar_start,
            raw.length_bars,
            raw.isor_score_dsl,
        )
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawScoreToolDiagnostic {
    #[schemars(range(min = 1))]
    line: u32,
    #[schemars(range(min = 1))]
    column: u32,
    message: String,
    #[serde(default)]
    suggested_pitch: Option<String>,
}

/// 1-indexed line/column compiler or Scale-Lock diagnostic returned to `@composer`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawScoreToolDiagnostic")]
pub struct ScoreToolDiagnostic {
    pub line: u32,
    pub column: u32,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested_pitch: Option<String>,
}

impl ScoreToolDiagnostic {
    pub fn new(
        line: u32,
        column: u32,
        message: impl Into<String>,
        suggested_pitch: Option<String>,
    ) -> Result<Self, FormatError> {
        if line == 0 || column == 0 {
            return Err(FormatError::InvalidScoreSpan {
                line,
                column,
                length: 1,
            });
        }
        let message = normalize_non_empty_string(message.into(), "score.diagnostic.message")?;
        let suggested_pitch =
            normalize_optional_string(suggested_pitch, "score.diagnostic.suggested_pitch")?;
        Ok(Self {
            line,
            column,
            message,
            suggested_pitch,
        })
    }

    #[must_use]
    pub fn from_score_diagnostic(diag: &ScoreDiagnostic) -> Self {
        Self {
            line: diag.span.line.max(1),
            column: diag.span.column.max(1),
            message: diag.message.to_string(),
            suggested_pitch: diag.suggested_pitch.map(|p| p.to_string()),
        }
    }
}

impl From<&ScoreDiagnostic> for ScoreToolDiagnostic {
    fn from(diag: &ScoreDiagnostic) -> Self {
        Self::from_score_diagnostic(diag)
    }
}

impl TryFrom<RawScoreToolDiagnostic> for ScoreToolDiagnostic {
    type Error = FormatError;

    fn try_from(raw: RawScoreToolDiagnostic) -> Result<Self, Self::Error> {
        Self::new(raw.line, raw.column, raw.message, raw.suggested_pitch)
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawScoreWriteClipResult {
    mutation: McpMutationResult,
    track_id: TrackId,
    clip_id: ClipId,
    #[schemars(range(min = 1))]
    bar_start: u32,
    #[schemars(range(min = 1))]
    length_bars: u32,
    compiled_note_count: u32,
    #[serde(default)]
    warnings: Vec<ScoreToolDiagnostic>,
}

/// Structured success payload returned by `score.write_clip`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawScoreWriteClipResult")]
pub struct ScoreWriteClipResult {
    pub mutation: McpMutationResult,
    pub track_id: TrackId,
    pub clip_id: ClipId,
    pub bar_start: u32,
    pub length_bars: u32,
    pub compiled_note_count: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<ScoreToolDiagnostic>,
}

impl TryFrom<RawScoreWriteClipResult> for ScoreWriteClipResult {
    type Error = FormatError;

    fn try_from(raw: RawScoreWriteClipResult) -> Result<Self, Self::Error> {
        if raw.bar_start == 0 || raw.length_bars == 0 {
            return Err(FormatError::InvalidClipSpan {
                id: raw.clip_id.to_string(),
                bar_start: raw.bar_start,
                length_bars: raw.length_bars,
                loop_bars: None,
            });
        }
        Ok(Self {
            mutation: raw.mutation,
            track_id: raw.track_id,
            clip_id: raw.clip_id,
            bar_start: raw.bar_start,
            length_bars: raw.length_bars,
            compiled_note_count: raw.compiled_note_count,
            warnings: raw.warnings,
        })
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawScoreCompileFailureDto {
    track_id: TrackId,
    clip_id: ClipId,
    diagnostics: Vec<ScoreToolDiagnostic>,
}

/// Structured error payload returned via `CallToolResult::structured_error` when `score.write_clip`
/// fails syntax or Scale-Lock compilation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawScoreCompileFailureDto")]
pub struct ScoreCompileFailureDto {
    pub track_id: TrackId,
    pub clip_id: ClipId,
    pub diagnostics: Vec<ScoreToolDiagnostic>,
}

impl ScoreCompileFailureDto {
    pub fn new(
        track_id: TrackId,
        clip_id: ClipId,
        diagnostics: Vec<ScoreToolDiagnostic>,
    ) -> Result<Self, FormatError> {
        if diagnostics.is_empty() {
            return Err(FormatError::EmptyField {
                field: "score.compile_failure.diagnostics",
            });
        }
        Ok(Self {
            track_id,
            clip_id,
            diagnostics,
        })
    }

    pub fn from_score_diagnostics(
        track_id: TrackId,
        clip_id: ClipId,
        diagnostics: &[ScoreDiagnostic],
    ) -> Result<Self, FormatError> {
        let mapped = diagnostics
            .iter()
            .map(ScoreToolDiagnostic::from_score_diagnostic)
            .collect();
        Self::new(track_id, clip_id, mapped)
    }
}

impl TryFrom<RawScoreCompileFailureDto> for ScoreCompileFailureDto {
    type Error = FormatError;

    fn try_from(raw: RawScoreCompileFailureDto) -> Result<Self, Self::Error> {
        Self::new(raw.track_id, raw.clip_id, raw.diagnostics)
    }
}

// --- Tool 9: `score.transform_clip` (`@composer`) ---

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum RawScoreClipTransform {
    Transpose {
        #[schemars(range(min = -127, max = 127))]
        semitones: i16,
    },
    Quantize {
        resolution: GridResolution,
        #[schemars(range(min = 0.0, max = 1.0))]
        strength: f32,
    },
    SetGroove {
        #[serde(default)]
        groove: Option<String>,
        #[serde(default)]
        humanize: HumanizeSpec,
    },
    VelocityScale {
        #[schemars(range(min = 0.01, max = 10.0))]
        factor: f32,
        #[serde(default)]
        #[schemars(range(min = 1, max = 127))]
        min_velocity: Option<u8>,
        #[serde(default)]
        #[schemars(range(min = 1, max = 127))]
        max_velocity: Option<u8>,
    },
    DuplicateBars {
        #[schemars(range(min = 1))]
        target_bar_start: u32,
        #[serde(default)]
        new_clip_id: Option<ClipId>,
    },
}

/// Tagged symbolic clip transformation inside [`ScoreTransformClipArgs`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    try_from = "RawScoreClipTransform"
)]
pub enum ScoreClipTransform {
    Transpose {
        semitones: i16,
    },
    Quantize {
        resolution: GridResolution,
        strength: f32,
    },
    SetGroove {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        groove: Option<String>,
        humanize: HumanizeSpec,
    },
    VelocityScale {
        factor: f32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min_velocity: Option<u8>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_velocity: Option<u8>,
    },
    DuplicateBars {
        target_bar_start: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        new_clip_id: Option<ClipId>,
    },
}

impl ScoreClipTransform {
    pub fn validate(&self) -> Result<(), FormatError> {
        match self {
            Self::Transpose { semitones } => {
                if !(-127..=127).contains(semitones) {
                    return Err(FormatError::OutOfRange {
                        field: "score.transform.semitones",
                        value: f64::from(*semitones),
                        min: -127.0,
                        max: 127.0,
                    });
                }
                Ok(())
            }
            Self::Quantize { strength, .. } => {
                validate_f32_range("score.transform.strength", *strength, 0.0, 1.0)
            }
            Self::SetGroove { groove, humanize } => {
                if let Some(g) = groove
                    && g.trim().is_empty()
                {
                    return Err(FormatError::EmptyField {
                        field: "score.transform.groove",
                    });
                }
                humanize.validate()
            }
            Self::VelocityScale {
                factor,
                min_velocity,
                max_velocity,
            } => {
                validate_f32_range("score.transform.factor", *factor, 0.01, 10.0)?;
                if let Some(min_v) = min_velocity
                    && (*min_v < MIN_MIDI_VELOCITY || *min_v > MAX_MIDI_VELOCITY)
                {
                    return Err(FormatError::InvalidMidiVelocity(*min_v));
                }
                if let Some(max_v) = max_velocity
                    && (*max_v < MIN_MIDI_VELOCITY || *max_v > MAX_MIDI_VELOCITY)
                {
                    return Err(FormatError::InvalidMidiVelocity(*max_v));
                }
                if let (Some(min_v), Some(max_v)) = (min_velocity, max_velocity)
                    && min_v > max_v
                {
                    return Err(FormatError::OutOfRange {
                        field: "score.transform.min_velocity",
                        value: f64::from(*min_v),
                        min: f64::from(MIN_MIDI_VELOCITY),
                        max: f64::from(*max_v),
                    });
                }
                Ok(())
            }
            Self::DuplicateBars {
                target_bar_start, ..
            } => {
                if *target_bar_start == 0 {
                    return Err(FormatError::OutOfRange {
                        field: "score.transform.target_bar_start",
                        value: 0.0,
                        min: 1.0,
                        max: f64::from(u32::MAX),
                    });
                }
                Ok(())
            }
        }
    }
}

impl TryFrom<RawScoreClipTransform> for ScoreClipTransform {
    type Error = FormatError;

    fn try_from(raw: RawScoreClipTransform) -> Result<Self, Self::Error> {
        let tx = match raw {
            RawScoreClipTransform::Transpose { semitones } => Self::Transpose { semitones },
            RawScoreClipTransform::Quantize {
                resolution,
                strength,
            } => Self::Quantize {
                resolution,
                strength: round_norm_f32(strength),
            },
            RawScoreClipTransform::SetGroove { groove, humanize } => Self::SetGroove {
                groove: normalize_optional_string(groove, "score.transform.groove")?,
                humanize,
            },
            RawScoreClipTransform::VelocityScale {
                factor,
                min_velocity,
                max_velocity,
            } => Self::VelocityScale {
                factor: round_norm_f32(factor),
                min_velocity,
                max_velocity,
            },
            RawScoreClipTransform::DuplicateBars {
                target_bar_start,
                new_clip_id,
            } => Self::DuplicateBars {
                target_bar_start,
                new_clip_id,
            },
        };
        tx.validate()?;
        Ok(tx)
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawScoreTransformClipArgs {
    track_id: TrackId,
    clip_id: ClipId,
    transform: ScoreClipTransform,
}

/// Input parameters for `score.transform_clip` (`@composer` exclusive).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawScoreTransformClipArgs")]
pub struct ScoreTransformClipArgs {
    pub track_id: TrackId,
    pub clip_id: ClipId,
    pub transform: ScoreClipTransform,
}

impl ScoreTransformClipArgs {
    pub fn new(
        track_id: TrackId,
        clip_id: ClipId,
        transform: ScoreClipTransform,
    ) -> Result<Self, FormatError> {
        transform.validate()?;
        Ok(Self {
            track_id,
            clip_id,
            transform,
        })
    }
}

impl TryFrom<RawScoreTransformClipArgs> for ScoreTransformClipArgs {
    type Error = FormatError;

    fn try_from(raw: RawScoreTransformClipArgs) -> Result<Self, Self::Error> {
        Self::new(raw.track_id, raw.clip_id, raw.transform)
    }
}

// --- Tool 10: `score.delete_clip` (`@composer`) ---

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawScoreDeleteClipArgs {
    track_id: TrackId,
    clip_id: ClipId,
}

/// Input parameters for `score.delete_clip` (`@composer` exclusive).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawScoreDeleteClipArgs")]
pub struct ScoreDeleteClipArgs {
    pub track_id: TrackId,
    pub clip_id: ClipId,
}

impl ScoreDeleteClipArgs {
    #[must_use]
    pub const fn new(track_id: TrackId, clip_id: ClipId) -> Self {
        Self { track_id, clip_id }
    }
}

impl TryFrom<RawScoreDeleteClipArgs> for ScoreDeleteClipArgs {
    type Error = FormatError;

    fn try_from(raw: RawScoreDeleteClipArgs) -> Result<Self, Self::Error> {
        Ok(Self::new(raw.track_id, raw.clip_id))
    }
}

// --- Tool 11: `catalog.search_samples` (`@sound`) ---

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawCatalogSearchSamplesArgs {
    /// Full-text search query (non-empty).
    query: String,
    /// Optional sample category filter (e.g. `"drums"`, `"keys"`, `"fx"`).
    #[serde(default)]
    category: Option<String>,
    /// Optional target BPM for tempo-proximity ranking.
    #[serde(default)]
    #[schemars(range(min = 1.0, max = 999.0))]
    target_bpm: Option<f64>,
    /// Optional target musical key for harmonic-proximity ranking.
    #[serde(default)]
    target_key: Option<String>,
    /// Maximum matches to return (`1..=64`, default `8`).
    #[serde(default = "default_sample_search_limit")]
    #[schemars(range(min = 1, max = 64))]
    limit: usize,
}

/// Input parameters for `catalog.search_samples` (`@sound` exclusive).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawCatalogSearchSamplesArgs")]
pub struct CatalogSearchSamplesArgs {
    pub query: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_bpm: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_key: Option<String>,
    pub limit: usize,
}

impl CatalogSearchSamplesArgs {
    pub fn new(
        query: impl Into<String>,
        category: Option<String>,
        target_bpm: Option<f64>,
        target_key: Option<String>,
        limit: usize,
    ) -> Result<Self, FormatError> {
        let query = normalize_non_empty_string(query.into(), "catalog.search_samples.query")?;
        let category = normalize_optional_string(category, "catalog.search_samples.category")?;
        let target_bpm = match target_bpm {
            Some(b) => {
                validate_f64_range("catalog.search_samples.target_bpm", b, MIN_BPM, MAX_BPM)?;
                Some(round_bpm(b))
            }
            None => None,
        };
        let target_key =
            normalize_optional_string(target_key, "catalog.search_samples.target_key")?;
        if !(1..=MAX_SAMPLE_SEARCH_LIMIT).contains(&limit) {
            return Err(FormatError::OutOfRange {
                field: "catalog.search_samples.limit",
                value: limit as f64,
                min: 1.0,
                max: MAX_SAMPLE_SEARCH_LIMIT as f64,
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
}

impl TryFrom<RawCatalogSearchSamplesArgs> for CatalogSearchSamplesArgs {
    type Error = FormatError;

    fn try_from(raw: RawCatalogSearchSamplesArgs) -> Result<Self, Self::Error> {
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
struct RawSampleSearchMatch {
    sample_id: String,
    name: String,
    path: String,
    #[serde(default)]
    category: Option<String>,
    #[serde(default)]
    bpm: Option<f64>,
    #[serde(default)]
    key: Option<String>,
    score: f32,
    #[serde(default)]
    sha256: Option<String>,
    #[serde(default)]
    duration_ms: Option<u32>,
    #[serde(default)]
    sample_rate: Option<u32>,
    #[serde(default)]
    integrated_lufs: Option<f32>,
    #[serde(default)]
    spectral_centroid_hz: Option<f32>,
    #[serde(default)]
    crest_factor_db: Option<f32>,
    #[serde(default)]
    root_midi_note: Option<u8>,
    #[serde(default)]
    tags: Vec<String>,
}

/// Ranked local audio sample match returned inside [`CatalogSearchSamplesResult`] and
/// [`crate::SampleSearchResponse`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawSampleSearchMatch")]
pub struct SampleSearchMatch {
    pub sample_id: String,
    pub name: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bpm: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    pub score: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_rate: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integrated_lufs: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spectral_centroid_hz: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crest_factor_db: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_midi_note: Option<u8>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
}

/// Canonical Slice 09 alias for [`SampleSearchMatch`].
pub type SampleMatch = SampleSearchMatch;

impl SampleSearchMatch {
    /// Constructs a validated [`SampleSearchMatch`] without optional acoustic metadata.
    pub fn new(
        sample_id: impl Into<String>,
        name: impl Into<String>,
        path: impl Into<String>,
        category: Option<String>,
        bpm: Option<f64>,
        key: Option<String>,
        score: f32,
    ) -> Result<Self, FormatError> {
        Self::try_from(RawSampleSearchMatch {
            sample_id: sample_id.into(),
            name: name.into(),
            path: path.into(),
            category,
            bpm,
            key,
            score,
            sha256: None,
            duration_ms: None,
            sample_rate: None,
            integrated_lufs: None,
            spectral_centroid_hz: None,
            crest_factor_db: None,
            root_midi_note: None,
            tags: Vec::new(),
        })
    }

    /// Constructs a validated [`SampleSearchMatch`] populated with full acoustic metadata.
    #[allow(clippy::too_many_arguments)]
    pub fn with_acoustics(
        sample_id: impl Into<String>,
        name: impl Into<String>,
        path: impl Into<String>,
        category: Option<String>,
        bpm: Option<f64>,
        key: Option<String>,
        score: f32,
        sha256: Option<String>,
        duration_ms: Option<u32>,
        sample_rate: Option<u32>,
        integrated_lufs: Option<f32>,
        spectral_centroid_hz: Option<f32>,
        crest_factor_db: Option<f32>,
        root_midi_note: Option<u8>,
        tags: Vec<String>,
    ) -> Result<Self, FormatError> {
        Self::try_from(RawSampleSearchMatch {
            sample_id: sample_id.into(),
            name: name.into(),
            path: path.into(),
            category,
            bpm,
            key,
            score,
            sha256,
            duration_ms,
            sample_rate,
            integrated_lufs,
            spectral_centroid_hz,
            crest_factor_db,
            root_midi_note,
            tags,
        })
    }

    /// Parses the category tag into a strongly typed [`SampleCategory`], defaulting to [`SampleCategory::Other`].
    #[must_use]
    pub fn parsed_category(&self) -> SampleCategory {
        self.category
            .as_deref()
            .and_then(SampleCategory::parse)
            .unwrap_or(SampleCategory::Other)
    }

    /// Classifies timbral brightness (`Dark`, `Warm`, `Bright`) when `spectral_centroid_hz` is available.
    #[must_use]
    pub fn spectral_brightness(&self) -> Option<SpectralBrightness> {
        self.spectral_centroid_hz
            .map(SpectralBrightness::from_centroid_hz)
    }
}

impl TryFrom<RawSampleSearchMatch> for SampleSearchMatch {
    type Error = FormatError;

    fn try_from(raw: RawSampleSearchMatch) -> Result<Self, Self::Error> {
        validate_f32_range("sample_match.score", raw.score, 0.0, 1_000_000.0)?;
        let bpm = match raw.bpm {
            Some(b) => {
                validate_f64_range("sample_match.bpm", b, MIN_BPM, MAX_BPM)?;
                Some(round_bpm(b))
            }
            None => None,
        };
        let sha256 = match raw.sha256 {
            Some(ref h) => Some(validate_sha256_hex(h, "sample_match.sha256")?),
            None => None,
        };
        let sample_rate = match raw.sample_rate {
            Some(sr) => {
                validate_sample_rate("sample_match.sample_rate", sr)?;
                Some(sr)
            }
            None => None,
        };
        let integrated_lufs = match raw.integrated_lufs {
            Some(lufs) => {
                validate_f32_range(
                    "sample_match.integrated_lufs",
                    lufs,
                    MIN_SAMPLE_LUFS,
                    MAX_SAMPLE_LUFS,
                )?;
                Some(round_db_f32(lufs))
            }
            None => None,
        };
        let spectral_centroid_hz = match raw.spectral_centroid_hz {
            Some(hz) => {
                validate_f32_range(
                    "sample_match.spectral_centroid_hz",
                    hz,
                    MIN_SPECTRAL_CENTROID_HZ,
                    MAX_SPECTRAL_CENTROID_HZ,
                )?;
                Some(round_db_f32(hz))
            }
            None => None,
        };
        let crest_factor_db = match raw.crest_factor_db {
            Some(crest) => {
                validate_f32_range(
                    "sample_match.crest_factor_db",
                    crest,
                    MIN_CREST_FACTOR_DB,
                    MAX_CREST_FACTOR_DB,
                )?;
                Some(round_db_f32(crest))
            }
            None => None,
        };
        let root_midi_note = match raw.root_midi_note {
            Some(note) if note > 127 => {
                return Err(FormatError::OutOfRange {
                    field: "sample_match.root_midi_note",
                    value: f64::from(note),
                    min: 0.0,
                    max: 127.0,
                });
            }
            other => other,
        };
        let mut seen_tags = BTreeSet::new();
        let mut tags = Vec::with_capacity(raw.tags.len());
        for raw_tag in raw.tags {
            let trimmed = raw_tag.trim();
            if trimmed.is_empty() {
                continue;
            }
            let lower = trimmed.to_ascii_lowercase();
            if seen_tags.insert(lower.clone()) {
                tags.push(lower);
            }
        }
        Ok(Self {
            sample_id: normalize_non_empty_string(raw.sample_id, "sample_match.sample_id")?,
            name: normalize_non_empty_string(raw.name, "sample_match.name")?,
            path: normalize_non_empty_string(raw.path, "sample_match.path")?,
            category: normalize_optional_string(raw.category, "sample_match.category")?,
            bpm,
            key: normalize_optional_string(raw.key, "sample_match.key")?,
            score: round_norm_f32(raw.score),
            sha256,
            duration_ms: raw.duration_ms,
            sample_rate,
            integrated_lufs,
            spectral_centroid_hz,
            crest_factor_db,
            root_midi_note,
            tags,
        })
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawCatalogSearchSamplesResult {
    #[serde(default)]
    matches: Vec<SampleSearchMatch>,
}

/// Structured output returned by `catalog.search_samples`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawCatalogSearchSamplesResult")]
pub struct CatalogSearchSamplesResult {
    pub matches: Vec<SampleSearchMatch>,
}

impl TryFrom<RawCatalogSearchSamplesResult> for CatalogSearchSamplesResult {
    type Error = FormatError;

    fn try_from(raw: RawCatalogSearchSamplesResult) -> Result<Self, Self::Error> {
        Ok(Self {
            matches: raw.matches,
        })
    }
}

// --- Tool 12: `catalog.search_plugins` (`@sound`) ---

/// Signal role filter for `catalog.search_plugins`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PluginSearchKind {
    Instrument,
    Effect,
}

/// Binary format filter for `catalog.search_plugins`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PluginFormatFilter {
    Clap,
    Vst3,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawCatalogSearchPluginsArgs {
    /// Plugin search query string (non-empty; pass `"*"` to match all).
    query: String,
    /// Plugin signal domain (`instrument` or `effect`).
    kind: PluginSearchKind,
    /// Optional plugin binary format filter (`clap` or `vst3`).
    #[serde(default)]
    format: Option<PluginFormatFilter>,
}

/// Input parameters for `catalog.search_plugins` (`@sound` exclusive).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawCatalogSearchPluginsArgs")]
pub struct CatalogSearchPluginsArgs {
    pub query: String,
    pub kind: PluginSearchKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<PluginFormatFilter>,
}

impl CatalogSearchPluginsArgs {
    pub fn new(
        query: impl Into<String>,
        kind: PluginSearchKind,
        format: Option<PluginFormatFilter>,
    ) -> Result<Self, FormatError> {
        let query = normalize_non_empty_string(query.into(), "catalog.search_plugins.query")?;
        Ok(Self {
            query,
            kind,
            format,
        })
    }
}

impl TryFrom<RawCatalogSearchPluginsArgs> for CatalogSearchPluginsArgs {
    type Error = FormatError;

    fn try_from(raw: RawCatalogSearchPluginsArgs) -> Result<Self, Self::Error> {
        Self::new(raw.query, raw.kind, raw.format)
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawPluginSearchMatch {
    wire_id: String,
    name: String,
    vendor: String,
    kind: PluginSearchKind,
    format: PluginFormatFilter,
    #[serde(default)]
    key_params: Vec<String>,
}

/// Installed third-party CLAP/VST3 plugin descriptor returned inside [`CatalogSearchPluginsResult`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawPluginSearchMatch")]
pub struct PluginSearchMatch {
    pub wire_id: String,
    pub name: String,
    pub vendor: String,
    pub kind: PluginSearchKind,
    pub format: PluginFormatFilter,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub key_params: Vec<String>,
}

impl TryFrom<RawPluginSearchMatch> for PluginSearchMatch {
    type Error = FormatError;

    fn try_from(raw: RawPluginSearchMatch) -> Result<Self, Self::Error> {
        Ok(Self {
            wire_id: normalize_non_empty_string(raw.wire_id, "plugin_match.wire_id")?,
            name: normalize_non_empty_string(raw.name, "plugin_match.name")?,
            vendor: raw.vendor.trim().to_owned(),
            kind: raw.kind,
            format: raw.format,
            key_params: raw.key_params,
        })
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawCatalogSearchPluginsResult {
    #[serde(default)]
    matches: Vec<PluginSearchMatch>,
}

/// Structured output returned by `catalog.search_plugins`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawCatalogSearchPluginsResult")]
pub struct CatalogSearchPluginsResult {
    pub matches: Vec<PluginSearchMatch>,
}

impl TryFrom<RawCatalogSearchPluginsResult> for CatalogSearchPluginsResult {
    type Error = FormatError;

    fn try_from(raw: RawCatalogSearchPluginsResult) -> Result<Self, Self::Error> {
        Ok(Self {
            matches: raw.matches,
        })
    }
}

// --- Tool 13: `rack.configure_chain` (`@sound`) ---

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawRackConfigureChainArgs {
    track_id: TrackId,
    instrument_spec: RackInstrumentSpec,
    #[serde(default)]
    fx_chain_specs: Vec<RackFxSpec>,
}

/// Input parameters for `rack.configure_chain` (`@sound` exclusive).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawRackConfigureChainArgs")]
pub struct RackConfigureChainArgs {
    pub track_id: TrackId,
    pub instrument_spec: RackInstrumentSpec,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fx_chain_specs: Vec<RackFxSpec>,
}

impl RackConfigureChainArgs {
    pub fn new(
        track_id: TrackId,
        instrument_spec: RackInstrumentSpec,
        fx_chain_specs: Vec<RackFxSpec>,
    ) -> Result<Self, FormatError> {
        instrument_spec.validate()?;
        let mut seen_fx_ids = BTreeSet::new();
        for fx in &fx_chain_specs {
            fx.validate()?;
            if !seen_fx_ids.insert(fx.id.clone()) {
                return Err(FormatError::DuplicateId {
                    kind: "DeviceId",
                    id: fx.id.to_string(),
                });
            }
        }
        Ok(Self {
            track_id,
            instrument_spec,
            fx_chain_specs,
        })
    }
}

impl TryFrom<RawRackConfigureChainArgs> for RackConfigureChainArgs {
    type Error = FormatError;

    fn try_from(raw: RawRackConfigureChainArgs) -> Result<Self, Self::Error> {
        Self::new(raw.track_id, raw.instrument_spec, raw.fx_chain_specs)
    }
}

// --- Tool 14: `rack.set_params_and_macros` (`@sound`) ---

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawRackParamUpdate {
    device: MacroTargetDevice,
    param: String,
    value: f64,
}

/// Single rack device parameter update inside [`RackSetParamsAndMacrosArgs`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawRackParamUpdate")]
pub struct RackParamUpdate {
    pub device: MacroTargetDevice,
    pub param: String,
    pub value: f64,
}

impl RackParamUpdate {
    pub fn new(
        device: MacroTargetDevice,
        param: impl Into<String>,
        value: f64,
    ) -> Result<Self, FormatError> {
        device.validate()?;
        let param = normalize_non_empty_string(param.into(), "rack.param_update.param")?;
        validate_f64_range(
            "rack.param_update.value",
            value,
            MIN_RACK_PARAM_VALUE,
            MAX_RACK_PARAM_VALUE,
        )?;
        Ok(Self {
            device,
            param,
            value: round_norm_f64(value),
        })
    }
}

impl TryFrom<RawRackParamUpdate> for RackParamUpdate {
    type Error = FormatError;

    fn try_from(raw: RawRackParamUpdate) -> Result<Self, Self::Error> {
        Self::new(raw.device, raw.param, raw.value)
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawRackSetParamsAndMacrosArgs {
    track_id: TrackId,
    #[serde(default)]
    param_updates: Vec<RackParamUpdate>,
    #[serde(default)]
    macro_bindings: Vec<MacroBinding>,
}

/// Input parameters for `rack.set_params_and_macros` (`@sound` exclusive).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawRackSetParamsAndMacrosArgs")]
pub struct RackSetParamsAndMacrosArgs {
    pub track_id: TrackId,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub param_updates: Vec<RackParamUpdate>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub macro_bindings: Vec<MacroBinding>,
}

impl RackSetParamsAndMacrosArgs {
    pub fn new(
        track_id: TrackId,
        param_updates: Vec<RackParamUpdate>,
        macro_bindings: Vec<MacroBinding>,
    ) -> Result<Self, FormatError> {
        if param_updates.is_empty() && macro_bindings.is_empty() {
            return Err(FormatError::InvalidToolArguments {
                field: "rack.set_params_and_macros",
                reason: "at least one of param_updates or macro_bindings must be non-empty",
            });
        }
        if macro_bindings.len() > usize::from(MAX_MACRO_SLOTS) {
            return Err(FormatError::OutOfRange {
                field: "rack.macro_bindings.len",
                value: macro_bindings.len() as f64,
                min: 0.0,
                max: f64::from(MAX_MACRO_SLOTS),
            });
        }
        let mut seen_slots = BTreeSet::new();
        for binding in &macro_bindings {
            binding.validate()?;
            if !seen_slots.insert(binding.slot) {
                return Err(FormatError::InvalidMacroSlot(binding.slot));
            }
        }
        Ok(Self {
            track_id,
            param_updates,
            macro_bindings,
        })
    }
}

impl TryFrom<RawRackSetParamsAndMacrosArgs> for RackSetParamsAndMacrosArgs {
    type Error = FormatError;

    fn try_from(raw: RawRackSetParamsAndMacrosArgs) -> Result<Self, Self::Error> {
        Self::new(raw.track_id, raw.param_updates, raw.macro_bindings)
    }
}

// --- Tool 15: `analysis.bounce_metrics` (`@mixer`) ---

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawAnalysisBounceMetricsArgs {
    #[schemars(range(min = 1))]
    bar_start: u32,
    #[schemars(range(min = 2))]
    bar_end: u32,
    #[serde(default = "default_true")]
    include_per_track: bool,
}

/// Input parameters for `analysis.bounce_metrics` (`@mixer` exclusive).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawAnalysisBounceMetricsArgs")]
pub struct AnalysisBounceMetricsArgs {
    pub bar_start: u32,
    pub bar_end: u32,
    pub include_per_track: bool,
}

impl AnalysisBounceMetricsArgs {
    pub fn new(bar_start: u32, bar_end: u32, include_per_track: bool) -> Result<Self, FormatError> {
        if bar_start == 0 || bar_end <= bar_start {
            return Err(FormatError::OutOfRange {
                field: "analysis.bounce_metrics.bar_end",
                value: f64::from(bar_end),
                min: f64::from(bar_start).max(1.0) + 1.0,
                max: f64::from(u32::MAX),
            });
        }
        Ok(Self {
            bar_start,
            bar_end,
            include_per_track,
        })
    }
}

impl TryFrom<RawAnalysisBounceMetricsArgs> for AnalysisBounceMetricsArgs {
    type Error = FormatError;

    fn try_from(raw: RawAnalysisBounceMetricsArgs) -> Result<Self, Self::Error> {
        Self::new(raw.bar_start, raw.bar_end, raw.include_per_track)
    }
}

/// Severity level for structured per-track acoustic diagnostics.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AcousticWarningSeverity {
    Info,
    Warning,
    Critical,
}

/// Category for structured per-track acoustic diagnostics.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AcousticWarningKind {
    Clipping,
    TruePeakOver,
    LowEndMasking,
    HotTrack,
    SilentTrack,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawTrackAcousticWarning {
    track_id: TrackId,
    kind: AcousticWarningKind,
    severity: AcousticWarningSeverity,
    detail: String,
}

/// Validated per-track acoustic warning derived from [`AcousticMetricsReport`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawTrackAcousticWarning")]
pub struct TrackAcousticWarning {
    pub track_id: TrackId,
    pub kind: AcousticWarningKind,
    pub severity: AcousticWarningSeverity,
    pub detail: String,
}

impl TrackAcousticWarning {
    pub fn new(
        track_id: TrackId,
        kind: AcousticWarningKind,
        severity: AcousticWarningSeverity,
        detail: impl Into<String>,
    ) -> Result<Self, FormatError> {
        let detail = normalize_non_empty_string(detail.into(), "analysis.warning.detail")?;
        Ok(Self {
            track_id,
            kind,
            severity,
            detail,
        })
    }
}

impl TryFrom<RawTrackAcousticWarning> for TrackAcousticWarning {
    type Error = FormatError;

    fn try_from(raw: RawTrackAcousticWarning) -> Result<Self, Self::Error> {
        Self::new(raw.track_id, raw.kind, raw.severity, raw.detail)
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawTrackPeakMetric {
    track_id: TrackId,
    peak_dbfs: f32,
    rms_dbfs: f32,
    #[serde(default)]
    true_peak_dbtp: Option<f32>,
    #[serde(default)]
    clipped_samples: u64,
}

/// Per-track peak, RMS, true-peak, and clipping loudness measurement inside [`AcousticMetricsReport`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawTrackPeakMetric")]
pub struct TrackPeakMetric {
    pub track_id: TrackId,
    pub peak_dbfs: f32,
    pub rms_dbfs: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub true_peak_dbtp: Option<f32>,
    #[serde(default)]
    pub clipped_samples: u64,
}

impl TrackPeakMetric {
    pub fn new(track_id: TrackId, peak_dbfs: f32, rms_dbfs: f32) -> Result<Self, FormatError> {
        Self::new_detailed(track_id, peak_dbfs, rms_dbfs, None, 0)
    }

    pub fn new_detailed(
        track_id: TrackId,
        peak_dbfs: f32,
        rms_dbfs: f32,
        true_peak_dbtp: Option<f32>,
        clipped_samples: u64,
    ) -> Result<Self, FormatError> {
        validate_f32_range("analysis.track_peak_dbfs", peak_dbfs, -200.0, 48.0)?;
        validate_f32_range("analysis.track_rms_dbfs", rms_dbfs, -200.0, 48.0)?;
        let normalized_tp = match true_peak_dbtp {
            Some(tp) => {
                validate_f32_range("analysis.track_true_peak_dbtp", tp, -200.0, 48.0)?;
                Some(round_db_f32(tp))
            }
            None => None,
        };
        Ok(Self {
            track_id,
            peak_dbfs: round_db_f32(peak_dbfs),
            rms_dbfs: round_db_f32(rms_dbfs),
            true_peak_dbtp: normalized_tp,
            clipped_samples,
        })
    }

    pub fn with_true_peak(
        mut self,
        true_peak_dbtp: Option<f32>,
        clipped_samples: u64,
    ) -> Result<Self, FormatError> {
        self.true_peak_dbtp = match true_peak_dbtp {
            Some(tp) => {
                validate_f32_range("analysis.track_true_peak_dbtp", tp, -200.0, 48.0)?;
                Some(round_db_f32(tp))
            }
            None => None,
        };
        self.clipped_samples = clipped_samples;
        Ok(self)
    }

    /// Returns `true` when this track has clipped samples or exceeds `-0.3 dBTP`.
    #[must_use]
    pub fn is_clipping(&self) -> bool {
        self.clipped_samples > 0
            || self
                .true_peak_dbtp
                .map_or(self.peak_dbfs > TRUE_PEAK_WARNING_THRESHOLD_DBTP, |tp| {
                    tp > TRUE_PEAK_WARNING_THRESHOLD_DBTP
                })
    }
}

impl TryFrom<RawTrackPeakMetric> for TrackPeakMetric {
    type Error = FormatError;

    fn try_from(raw: RawTrackPeakMetric) -> Result<Self, Self::Error> {
        Self::new_detailed(
            raw.track_id,
            raw.peak_dbfs,
            raw.rms_dbfs,
            raw.true_peak_dbtp,
            raw.clipped_samples,
        )
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawLowEndMaskingAlert {
    track_a: TrackId,
    track_b: TrackId,
    band_hz: (u32, u32),
    #[schemars(range(min = 1))]
    bar_start: u32,
    #[schemars(range(min = 2))]
    bar_end: u32,
    suggestion: String,
    #[serde(default)]
    peak_clash_hz: Option<f32>,
    #[serde(default)]
    overlap_db: Option<f32>,
}

/// Low-frequency collision alert between two tracks inside [`AcousticMetricsReport`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawLowEndMaskingAlert")]
pub struct LowEndMaskingAlert {
    pub track_a: TrackId,
    pub track_b: TrackId,
    pub band_hz: (u32, u32),
    pub bar_start: u32,
    pub bar_end: u32,
    pub suggestion: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_clash_hz: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overlap_db: Option<f32>,
}

impl LowEndMaskingAlert {
    pub fn new(
        track_a: TrackId,
        track_b: TrackId,
        band_hz: (u32, u32),
        bar_start: u32,
        bar_end: u32,
        suggestion: impl Into<String>,
    ) -> Result<Self, FormatError> {
        if track_a == track_b {
            return Err(FormatError::DuplicateId {
                kind: "LowEndMaskingAlert.track",
                id: track_a.to_string(),
            });
        }
        if band_hz.0 == 0 || band_hz.1 <= band_hz.0 {
            return Err(FormatError::OutOfRange {
                field: "analysis.masking.band_hz",
                value: f64::from(band_hz.1),
                min: f64::from(band_hz.0).max(1.0) + 1.0,
                max: 20_000.0,
            });
        }
        if bar_start == 0 || bar_end <= bar_start {
            return Err(FormatError::OutOfRange {
                field: "analysis.masking.bar_end",
                value: f64::from(bar_end),
                min: f64::from(bar_start).max(1.0) + 1.0,
                max: f64::from(u32::MAX),
            });
        }
        let suggestion =
            normalize_non_empty_string(suggestion.into(), "analysis.masking.suggestion")?;
        Ok(Self {
            track_a,
            track_b,
            band_hz,
            bar_start,
            bar_end,
            suggestion,
            peak_clash_hz: None,
            overlap_db: None,
        })
    }

    pub fn with_spectral_details(
        mut self,
        peak_clash_hz: Option<f32>,
        overlap_db: Option<f32>,
    ) -> Result<Self, FormatError> {
        self.peak_clash_hz = match peak_clash_hz {
            Some(hz) => {
                validate_f32_range(
                    "analysis.masking.peak_clash_hz",
                    hz,
                    LOW_END_MASKING_MIN_HZ as f32,
                    LOW_END_MASKING_MAX_HZ as f32,
                )?;
                Some(round_db_f32(hz))
            }
            None => None,
        };
        self.overlap_db = match overlap_db {
            Some(db) => {
                validate_f32_range("analysis.masking.overlap_db", db, -200.0, 48.0)?;
                Some(round_db_f32(db))
            }
            None => None,
        };
        Ok(self)
    }
}

impl TryFrom<RawLowEndMaskingAlert> for LowEndMaskingAlert {
    type Error = FormatError;

    fn try_from(raw: RawLowEndMaskingAlert) -> Result<Self, Self::Error> {
        Self::new(
            raw.track_a,
            raw.track_b,
            raw.band_hz,
            raw.bar_start,
            raw.bar_end,
            raw.suggestion,
        )?
        .with_spectral_details(raw.peak_clash_hz, raw.overlap_db)
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawAcousticMetricsReport {
    #[schemars(range(min = 1))]
    bar_start: u32,
    #[schemars(range(min = 2))]
    bar_end: u32,
    integrated_lufs: f32,
    short_term_max_lufs: f32,
    true_peak_dbtp: f32,
    clipped_samples: u64,
    #[serde(default)]
    track_peaks_db: Vec<TrackPeakMetric>,
    #[serde(default)]
    low_end_masking_pairs: Vec<LowEndMaskingAlert>,
}

/// Structured acoustic measurement report returned by `analysis.bounce_metrics`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawAcousticMetricsReport")]
pub struct AcousticMetricsReport {
    pub bar_start: u32,
    pub bar_end: u32,
    pub integrated_lufs: f32,
    pub short_term_max_lufs: f32,
    pub true_peak_dbtp: f32,
    pub clipped_samples: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub track_peaks_db: Vec<TrackPeakMetric>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub low_end_masking_pairs: Vec<LowEndMaskingAlert>,
}

/// Canonical unified alias for [`AcousticMetricsReport`] across acoustic analysis and MCP layers.
pub type AcousticReport = AcousticMetricsReport;

impl AcousticMetricsReport {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        bar_start: u32,
        bar_end: u32,
        integrated_lufs: f32,
        short_term_max_lufs: f32,
        true_peak_dbtp: f32,
        clipped_samples: u64,
        track_peaks_db: Vec<TrackPeakMetric>,
        low_end_masking_pairs: Vec<LowEndMaskingAlert>,
    ) -> Result<Self, FormatError> {
        if bar_start == 0 || bar_end <= bar_start {
            return Err(FormatError::OutOfRange {
                field: "analysis.report.bar_end",
                value: f64::from(bar_end),
                min: f64::from(bar_start).max(1.0) + 1.0,
                max: f64::from(u32::MAX),
            });
        }
        validate_f32_range("analysis.integrated_lufs", integrated_lufs, -200.0, 48.0)?;
        validate_f32_range(
            "analysis.short_term_max_lufs",
            short_term_max_lufs,
            -200.0,
            48.0,
        )?;
        validate_f32_range("analysis.true_peak_dbtp", true_peak_dbtp, -200.0, 48.0)?;
        Ok(Self {
            bar_start,
            bar_end,
            integrated_lufs: round_db_f32(integrated_lufs),
            short_term_max_lufs: round_db_f32(short_term_max_lufs),
            true_peak_dbtp: round_db_f32(true_peak_dbtp),
            clipped_samples,
            track_peaks_db,
            low_end_masking_pairs,
        })
    }

    /// Returns `true` when master samples clipped or true peak exceeds `-0.3 dBTP`.
    #[must_use]
    pub fn has_peak_warning(&self) -> bool {
        self.clipped_samples > 0 || self.true_peak_dbtp > TRUE_PEAK_WARNING_THRESHOLD_DBTP
    }

    /// Returns `true` when any low-end masking pairs (`40..=160 Hz`) were detected.
    #[must_use]
    pub fn has_low_end_masking(&self) -> bool {
        !self.low_end_masking_pairs.is_empty()
    }

    /// Returns deduplicated `TrackId`s for every track exceeding clipping/true-peak thresholds.
    #[must_use]
    pub fn clipping_track_ids(&self) -> Vec<TrackId> {
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for metric in &self.track_peaks_db {
            if metric.is_clipping() && seen.insert(metric.track_id.clone()) {
                out.push(metric.track_id.clone());
            }
        }
        out
    }

    /// Returns deduplicated `TrackId`s participating in any low-end masking alert (`40..=160 Hz`).
    #[must_use]
    pub fn masking_track_ids(&self) -> Vec<TrackId> {
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for alert in &self.low_end_masking_pairs {
            if seen.insert(alert.track_a.clone()) {
                out.push(alert.track_a.clone());
            }
            if seen.insert(alert.track_b.clone()) {
                out.push(alert.track_b.clone());
            }
        }
        out
    }

    /// Derives deterministic per-track acoustic warnings for Mixer Console badges and diagnostics.
    #[must_use]
    pub fn track_warnings(&self) -> Vec<TrackAcousticWarning> {
        let mut warnings = Vec::new();
        for metric in &self.track_peaks_db {
            if metric.clipped_samples > 0 {
                let tp = metric.true_peak_dbtp.unwrap_or(metric.peak_dbfs);
                if let Ok(warn) = TrackAcousticWarning::new(
                    metric.track_id.clone(),
                    AcousticWarningKind::Clipping,
                    AcousticWarningSeverity::Critical,
                    format!("{tp:+.1} dBTP · {} clipped", metric.clipped_samples),
                ) {
                    warnings.push(warn);
                }
            } else if metric.is_clipping() {
                let tp = metric.true_peak_dbtp.unwrap_or(metric.peak_dbfs);
                if let Ok(warn) = TrackAcousticWarning::new(
                    metric.track_id.clone(),
                    AcousticWarningKind::TruePeakOver,
                    AcousticWarningSeverity::Critical,
                    format!("{tp:+.1} dBTP (> {TRUE_PEAK_WARNING_THRESHOLD_DBTP:.1} dBTP)"),
                ) {
                    warnings.push(warn);
                }
            }
        }
        for alert in &self.low_end_masking_pairs {
            let hz_label = alert.peak_clash_hz.map_or_else(
                || format!("{}-{}Hz", alert.band_hz.0, alert.band_hz.1),
                |hz| format!("{hz:.0}Hz"),
            );
            for (this_trk, other_trk) in [
                (&alert.track_a, &alert.track_b),
                (&alert.track_b, &alert.track_a),
            ] {
                if let Ok(warn) = TrackAcousticWarning::new(
                    this_trk.clone(),
                    AcousticWarningKind::LowEndMasking,
                    AcousticWarningSeverity::Warning,
                    format!("Low-end clash with {other_trk} @ {hz_label}"),
                ) {
                    warnings.push(warn);
                }
            }
        }
        warnings
    }
}

impl PreviewAcousticUpdate {
    /// Derives a validated [`PreviewAcousticUpdate`] from a Preview B [`AcousticMetricsReport`]
    /// and an optional Original A baseline [`AcousticMetricsReport`] over the same bar window.
    pub fn from_reports(
        preview: &AcousticMetricsReport,
        base: Option<&AcousticMetricsReport>,
    ) -> Result<Self, FormatError> {
        let low_end_masking_count =
            u32::try_from(preview.low_end_masking_pairs.len()).unwrap_or(u32::MAX);
        let low_end_masking_summary = preview.low_end_masking_pairs.first().map(|first| {
            let freq_tag = first.peak_clash_hz.map_or_else(
                || format!("{}-{}Hz", first.band_hz.0, first.band_hz.1),
                |hz| format!("{hz:.0}Hz"),
            );
            if preview.low_end_masking_pairs.len() == 1 {
                Arc::from(format!(
                    "{} <-> {} @ {freq_tag}",
                    first.track_a, first.track_b
                ))
            } else {
                Arc::from(format!(
                    "{} pairs ({} <-> {} @ {freq_tag}, ...)",
                    preview.low_end_masking_pairs.len(),
                    first.track_a,
                    first.track_b
                ))
            }
        });
        Self {
            integrated_lufs: Some(preview.integrated_lufs),
            true_peak_dbtp: Some(preview.true_peak_dbtp),
            clipped_samples: preview.clipped_samples,
            base_integrated_lufs: base.map(|b| b.integrated_lufs),
            base_true_peak_dbtp: base.map(|b| b.true_peak_dbtp),
            low_end_masking_count,
            low_end_masking_summary,
            clipping_tracks: preview.clipping_track_ids(),
            masking_tracks: preview.masking_track_ids(),
        }
        .normalized()
    }
}

impl TryFrom<RawAcousticMetricsReport> for AcousticMetricsReport {
    type Error = FormatError;

    fn try_from(raw: RawAcousticMetricsReport) -> Result<Self, Self::Error> {
        Self::new(
            raw.bar_start,
            raw.bar_end,
            raw.integrated_lufs,
            raw.short_term_max_lufs,
            raw.true_peak_dbtp,
            raw.clipped_samples,
            raw.track_peaks_db,
            raw.low_end_masking_pairs,
        )
    }
}

// --- Tool 16: `mixer.set_strips` (`@mixer`) ---

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawMixerStripPatch {
    track_id: TrackId,
    #[serde(default)]
    #[schemars(range(min = -96.0, max = 24.0))]
    gain_db: Option<f32>,
    #[serde(default)]
    #[schemars(range(min = -1.0, max = 1.0))]
    pan: Option<f32>,
    #[serde(default)]
    mute: Option<bool>,
    #[serde(default)]
    solo: Option<bool>,
    #[serde(default)]
    #[schemars(range(min = 10.0, max = 20000.0))]
    hpf_hz: Option<f32>,
    #[serde(default)]
    clear_hpf: bool,
}

/// Partial update to a single track's mixer strip inside [`MixerSetStripsArgs`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawMixerStripPatch")]
pub struct MixerStripPatch {
    pub track_id: TrackId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gain_db: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pan: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mute: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub solo: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hpf_hz: Option<f32>,
    #[serde(default)]
    pub clear_hpf: bool,
}

impl MixerStripPatch {
    pub fn new(
        track_id: TrackId,
        gain_db: Option<f32>,
        pan: Option<f32>,
        mute: Option<bool>,
        solo: Option<bool>,
        hpf_hz: Option<f32>,
        clear_hpf: bool,
    ) -> Result<Self, FormatError> {
        if hpf_hz.is_some() && clear_hpf {
            return Err(FormatError::InvalidToolArguments {
                field: "mixer.strip.hpf_hz",
                reason: "cannot specify both hpf_hz and clear_hpf = true",
            });
        }
        if gain_db.is_none()
            && pan.is_none()
            && mute.is_none()
            && solo.is_none()
            && hpf_hz.is_none()
            && !clear_hpf
        {
            return Err(FormatError::InvalidToolArguments {
                field: "mixer.strip",
                reason: "at least one strip parameter must be modified",
            });
        }
        let gain_db = match gain_db {
            Some(g) => {
                validate_f32_range("mixer.strip.gain_db", g, MIN_GAIN_DB, MAX_GAIN_DB)?;
                Some(round_db_f32(g))
            }
            None => None,
        };
        let pan = match pan {
            Some(p) => {
                validate_f32_range("mixer.strip.pan", p, -1.0, 1.0)?;
                Some(round_db_f32(p))
            }
            None => None,
        };
        let hpf_hz = match hpf_hz {
            Some(hz) => {
                validate_f32_range("mixer.strip.hpf_hz", hz, MIN_HPF_HZ, MAX_HPF_HZ)?;
                Some(round_db_f32(hz))
            }
            None => None,
        };
        Ok(Self {
            track_id,
            gain_db,
            pan,
            mute,
            solo,
            hpf_hz,
            clear_hpf,
        })
    }
}

impl TryFrom<RawMixerStripPatch> for MixerStripPatch {
    type Error = FormatError;

    fn try_from(raw: RawMixerStripPatch) -> Result<Self, Self::Error> {
        Self::new(
            raw.track_id,
            raw.gain_db,
            raw.pan,
            raw.mute,
            raw.solo,
            raw.hpf_hz,
            raw.clear_hpf,
        )
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawMixerSetStripsArgs {
    updates: Vec<MixerStripPatch>,
}

/// Input parameters for `mixer.set_strips` (`@mixer` exclusive).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawMixerSetStripsArgs")]
pub struct MixerSetStripsArgs {
    pub updates: Vec<MixerStripPatch>,
}

impl MixerSetStripsArgs {
    pub fn new(updates: Vec<MixerStripPatch>) -> Result<Self, FormatError> {
        if updates.is_empty() {
            return Err(FormatError::EmptyField {
                field: "mixer.set_strips.updates",
            });
        }
        Ok(Self { updates })
    }
}

impl TryFrom<RawMixerSetStripsArgs> for MixerSetStripsArgs {
    type Error = FormatError;

    fn try_from(raw: RawMixerSetStripsArgs) -> Result<Self, Self::Error> {
        Self::new(raw.updates)
    }
}

// --- Tool 17: `mixer.configure_routing` (`@mixer`) ---

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawMixerSendSpec {
    source_track: TrackId,
    bus_track: TrackId,
    #[schemars(range(min = -96.0, max = 24.0))]
    level_db: f32,
    #[serde(default)]
    pre_fader: bool,
}

/// Auxiliary send routing entry inside [`MixerConfigureRoutingArgs`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawMixerSendSpec")]
pub struct MixerSendSpec {
    pub source_track: TrackId,
    pub bus_track: TrackId,
    pub level_db: f32,
    pub pre_fader: bool,
}

impl MixerSendSpec {
    pub fn new(
        source_track: TrackId,
        bus_track: TrackId,
        level_db: f32,
        pre_fader: bool,
    ) -> Result<Self, FormatError> {
        if source_track == bus_track {
            return Err(FormatError::SelfSend(source_track.to_string()));
        }
        validate_f32_range("mixer.send.level_db", level_db, MIN_GAIN_DB, MAX_GAIN_DB)?;
        Ok(Self {
            source_track,
            bus_track,
            level_db: round_db_f32(level_db),
            pre_fader,
        })
    }

    pub fn to_send_route(&self) -> Result<SendRoute, FormatError> {
        SendRoute::new_for_source(
            &self.source_track,
            self.bus_track.clone(),
            self.level_db,
            self.pre_fader,
        )
    }
}

impl TryFrom<RawMixerSendSpec> for MixerSendSpec {
    type Error = FormatError;

    fn try_from(raw: RawMixerSendSpec) -> Result<Self, Self::Error> {
        Self::new(raw.source_track, raw.bus_track, raw.level_db, raw.pre_fader)
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawSidechainLinkSpec {
    source_track: TrackId,
    target_track: TrackId,
    #[schemars(range(min = -60.0, max = 24.0))]
    amount_db: f32,
    #[serde(default)]
    #[schemars(range(min = 1.0, max = 5000.0))]
    release_ms: Option<f32>,
}

/// Sidechain ducking link inside [`MixerConfigureRoutingArgs`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawSidechainLinkSpec")]
pub struct SidechainLinkSpec {
    pub source_track: TrackId,
    pub target_track: TrackId,
    pub amount_db: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_ms: Option<f32>,
}

impl SidechainLinkSpec {
    pub fn new(
        source_track: TrackId,
        target_track: TrackId,
        amount_db: f32,
        release_ms: Option<f32>,
    ) -> Result<Self, FormatError> {
        if source_track == target_track {
            return Err(FormatError::SelfSidechain(target_track.to_string()));
        }
        validate_f32_range(
            "mixer.sidechain.amount_db",
            amount_db,
            MIN_SIDECHAIN_DB,
            MAX_SIDECHAIN_DB,
        )?;
        let release_ms = match release_ms {
            Some(ms) => {
                validate_f32_range(
                    "mixer.sidechain.release_ms",
                    ms,
                    MIN_RELEASE_MS,
                    MAX_RELEASE_MS,
                )?;
                Some(round_db_f32(ms))
            }
            None => None,
        };
        Ok(Self {
            source_track,
            target_track,
            amount_db: round_db_f32(amount_db),
            release_ms,
        })
    }

    #[must_use]
    pub fn resolved_release_ms(&self) -> f32 {
        self.release_ms.unwrap_or(DEFAULT_SIDECHAIN_RELEASE_MS)
    }

    pub fn to_sidechain_route(&self) -> Result<SidechainRoute, FormatError> {
        SidechainRoute::new(
            self.source_track.clone(),
            self.amount_db,
            self.resolved_release_ms(),
        )
    }
}

impl TryFrom<RawSidechainLinkSpec> for SidechainLinkSpec {
    type Error = FormatError;

    fn try_from(raw: RawSidechainLinkSpec) -> Result<Self, Self::Error> {
        Self::new(
            raw.source_track,
            raw.target_track,
            raw.amount_db,
            raw.release_ms,
        )
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawMixerConfigureRoutingArgs {
    #[serde(default)]
    sends: Vec<MixerSendSpec>,
    #[serde(default)]
    sidechain_links: Vec<SidechainLinkSpec>,
}

/// Input parameters for `mixer.configure_routing` (`@mixer` exclusive).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawMixerConfigureRoutingArgs")]
pub struct MixerConfigureRoutingArgs {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sends: Vec<MixerSendSpec>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sidechain_links: Vec<SidechainLinkSpec>,
}

impl MixerConfigureRoutingArgs {
    pub fn new(
        sends: Vec<MixerSendSpec>,
        sidechain_links: Vec<SidechainLinkSpec>,
    ) -> Result<Self, FormatError> {
        if sends.is_empty() && sidechain_links.is_empty() {
            return Err(FormatError::InvalidToolArguments {
                field: "mixer.configure_routing",
                reason: "at least one of sends or sidechain_links must be non-empty",
            });
        }
        Ok(Self {
            sends,
            sidechain_links,
        })
    }
}

impl TryFrom<RawMixerConfigureRoutingArgs> for MixerConfigureRoutingArgs {
    type Error = FormatError;

    fn try_from(raw: RawMixerConfigureRoutingArgs) -> Result<Self, Self::Error> {
        Self::new(raw.sends, raw.sidechain_links)
    }
}

// --- Tool 18: `mixer.write_automation` (`@mixer`) ---

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawMixerWriteAutomationArgs {
    track_id: TrackId,
    target_param: String,
    curve_points: Vec<AutomationPointSpec>,
}

/// Input parameters for `mixer.write_automation` (`@mixer` exclusive).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawMixerWriteAutomationArgs")]
pub struct MixerWriteAutomationArgs {
    pub track_id: TrackId,
    pub target_param: String,
    pub curve_points: Vec<AutomationPointSpec>,
}

impl MixerWriteAutomationArgs {
    pub fn new(
        track_id: TrackId,
        target_param: impl Into<String>,
        curve_points: Vec<AutomationPointSpec>,
    ) -> Result<Self, FormatError> {
        let target_param =
            normalize_non_empty_string(target_param.into(), "mixer.automation.target_param")?;
        let lane = AutomationLaneSnapshot::new(target_param.as_str(), curve_points)?;
        Ok(Self {
            track_id,
            target_param,
            curve_points: lane.points.to_vec(),
        })
    }

    pub fn to_lane_snapshot(&self) -> Result<AutomationLaneSnapshot, FormatError> {
        AutomationLaneSnapshot::new(self.target_param.as_str(), self.curve_points.clone())
    }
}

impl TryFrom<RawMixerWriteAutomationArgs> for MixerWriteAutomationArgs {
    type Error = FormatError;

    fn try_from(raw: RawMixerWriteAutomationArgs) -> Result<Self, Self::Error> {
        Self::new(raw.track_id, raw.target_param, raw.curve_points)
    }
}
