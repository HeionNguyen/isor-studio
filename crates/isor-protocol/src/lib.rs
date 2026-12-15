//! Shared immutable UI/Backend wire snapshots, `.isor/` TOML DTOs, bounded command/event
//! protocols, lock-free telemetry traits, and `MockStudioBackend` for headless verification.

pub mod catalog;
pub mod commands;
pub mod crew;
pub mod format;
pub mod mcp;
pub mod media;
pub mod midi;
pub mod mock;
pub mod rack;
pub mod score;
pub mod snapshot;
pub mod telemetry;

use std::sync::Arc;

pub use async_channel;
pub use catalog::{
    BRIGHT_CENTROID_HZ_THRESHOLD, CatalogIndexStatus, DEFAULT_AUDITION_GAIN_DB,
    DEFAULT_CATALOG_QUERY_LIMIT, DEFAULT_DRUM_PAD_LABELS, DRUM_PAD_BASE_MIDI_NOTE, DRUM_PAD_COUNT,
    DrumPadBinding, MAX_CATALOG_QUERY_LIMIT, MAX_CREST_FACTOR_DB, MAX_SAMPLE_LUFS,
    MAX_SPECTRAL_CENTROID_HZ, MIN_CREST_FACTOR_DB, MIN_SAMPLE_LUFS, MIN_SPECTRAL_CENTROID_HZ,
    SampleAuditionState, SampleCatalogQuery, SampleCatalogState, SampleCategory, SampleDragPayload,
    SampleFolderSpec, SampleSearchResponse, SpectralBrightness, WARM_CENTROID_HZ_THRESHOLD,
    validate_sha256_hex,
};
pub use commands::{
    BackendEvent, CrewChatRequest, CrewRole, DEFAULT_EVENT_CHANNEL_CAPACITY,
    DEFAULT_MAX_UNDO_DEPTH, ProjectCommand, ProtocolError, TurnId, validate_role_isor_write_path,
};
pub use crew::*;
pub use format::{
    ASSETS_DIR, ASSETS_MANIFEST_FILE, AssetManifestTomlDto, AudioAssetTomlDto, AudioClipTomlDto,
    CACHE_DIR, CURRENT_SCHEMA_VERSION, ChordTrackTomlDto, DrumPadTomlDto, FormatError,
    FxDeviceTomlDto, ISOR_SCHEMA_VERSION, InstrumentTomlDto, KeySignatureTomlDto,
    LOW_END_MASKING_MAX_HZ, LOW_END_MASKING_MIN_HZ, MAX_CEILING_DBTP, MAX_GAIN_DB, MAX_HPF_HZ,
    MAX_MACRO_SLOTS, MAX_RELEASE_MS, MAX_SIDECHAIN_DB, MIN_CEILING_DBTP, MIN_GAIN_DB, MIN_HPF_HZ,
    MIN_RELEASE_MS, MIN_SIDECHAIN_DB, MIXER_TOML_FILE, MacroSlotTomlDto, MacroTargetTomlDto,
    MasterBusTomlDto, MixerStripTomlDto, MixerTomlDto, RACKS_DIR, RackTomlDto, SCORES_DIR,
    SESSION_TOML_FILE, SectionTomlDto, SessionTomlDto, SidechainSourceTomlDto,
    TRUE_PEAK_WARNING_THRESHOLD_DBTP, TrackTomlDto, round_bpm, round_db_f32, round_norm_f32,
    round_norm_f64, validate_relative_isor_path,
};
pub use isor_core::*;
pub use mcp::{
    AcousticMetricsReport, AcousticReport, AcousticWarningKind, AcousticWarningSeverity,
    ActionPill, ActionPillId, ActionPillTarget, AnalysisBounceMetricsArgs,
    CatalogSearchPluginsArgs, CatalogSearchPluginsResult, CatalogSearchSamplesArgs,
    CatalogSearchSamplesResult, ChordSetProgressionArgs, DEFAULT_SAMPLE_SEARCH_LIMIT,
    DEFAULT_SIDECHAIN_RELEASE_MS, InspectRangeArgs, InspectRangeResult, ListStarterPresetsArgs,
    ListStarterPresetsResult, LowEndMaskingAlert, MAX_QUICK_CHOICE_OPTIONS,
    MAX_SAMPLE_SEARCH_LIMIT, McpMutationResult, McpToolId, MixerConfigureRoutingArgs,
    MixerSendSpec, MixerSetStripsArgs, MixerStripPatch, MixerWriteAutomationArgs,
    MusicalContextSieve, MusicalDiffBarState, MusicalSieveQuery, PluginFormatFilter,
    PluginSearchKind, PluginSearchMatch, QuickChoiceOption, QuickChoicePrompt,
    RackConfigureChainArgs, RackParamUpdate, RackSetParamsAndMacrosArgs, ReportQuickChoicesArgs,
    ReportQuickChoicesResult, SIEVE_HEADER_V1, SIEVE_MAX_TOKENS_CAP, SIEVE_MIN_TOKENS_CAP,
    SIEVE_SCHEMA_VERSION, SampleMatch, SampleSearchMatch, ScoreClipTransform,
    ScoreCompileFailureDto, ScoreDeleteClipArgs, ScoreToolDiagnostic, ScoreTransformClipArgs,
    ScoreWriteClipArgs, ScoreWriteClipResult, SectionUpsertMapArgs, SectionUpsertSpec,
    SessionSetGlobalsArgs, SidechainLinkSpec, SieveAcousticAlert, StarterPresetCategory,
    StarterPresetDescriptor, TrackAcousticWarning, TrackManageRosterArgs, TrackPeakMetric,
    TrackRangeInspection, TrackRosterOp, draft2020_12_object_schema, estimate_sieve_tokens,
    parse_chord_progression_dsl, parse_time_signature_str,
};
pub use media::{
    AudioClipSnapshot, CANONICAL_MIPMAP_FACTORS, DecodedAudioBuffer, ExportBarRange, ExportFormat,
    ExportJob, ImportJob, ImportMediaKind, JobId, JobKind, JobProgress, JobStage, JobStatus,
    WavBitDepth, WaveformMipmap, WaveformMipmapLevel, WaveformPeakBucket, format_stem_filename,
    validate_sha256_asset_id,
};
pub use midi::{
    LiveMidiMessage, LiveMidiRecord, LiveMidiSource, MAX_PITCH_BEND, MIN_PITCH_BEND, MidiChannel,
    RtMidiEvent,
};
pub use mock::{MOCK_MAX_TRACK_METERS, MockStudioBackend, MockTelemetry};
pub use rack::{
    CoreFxKind, CoreInstrumentKind, CoreRackSpec, DEFAULT_CORE_MACRO_LABELS, DelaySyncDivision,
    MAX_RACK_PARAM_VALUE, MIN_RACK_PARAM_VALUE, MacroBinding, MacroTargetDevice, MacroTargetRef,
    RESERVED_INSTRUMENT_DEVICE_ID, RackFxKind, RackFxSpec, RackInstrumentKind, RackInstrumentSpec,
    RackParamDescriptor,
};
pub use schemars;
pub use score::{
    CompiledMidiClip, CompiledMidiNote, DEFAULT_MIDI_VELOCITY, GridResolution, HumanizeSpec,
    ISOR_SCORE_V1_HEADER, MAX_MIDI_VELOCITY, MAX_STRUM_MS, MAX_TIMING_JITTER_MS,
    MAX_VELOCITY_JITTER_PCT, MIN_MIDI_VELOCITY, MidiNotePatch, MidiNoteSpec, ScoreClipMode,
    ScoreDiagnostic, ScoreDiagnosticKind, ScoreDiagnosticSeverity, ScoreSpan,
};
pub use serde_json;
pub use snapshot::{
    AbSlot, AutomationCurveShape, AutomationLaneSnapshot, AutomationPointSpec, ChordEvent,
    IntoOptionalText, LoopRange, MasterBusSnapshot, MusicalDiffSummary, PreviewAcousticUpdate,
    SendRoute, SessionViewSnapshot, SidechainRoute, SongSection, TrackKind, TrackSnapshot,
    TransportMeta, topological_sidechain_order, valid_sidechain_sources,
};
pub use telemetry::{
    AtomicTelemetryBank, EngineBridge, EngineTelemetrySnapshot, MAX_TELEMETRY_TRACKS,
    MasterTelemetryMeterView, OfflineRenderBuffer, RealtimeTelemetryReader, StereoPeakRms,
};

/// Asynchronous boundary trait through which GPUI dispatches commands and subscribes to Backend state.
pub trait StudioBackendHandle: Clone + Send + Sync + 'static {
    fn telemetry(&self) -> Arc<dyn RealtimeTelemetryReader>;
    fn send_command(&self, cmd: ProjectCommand) -> Result<(), ProtocolError>;
    fn submit_chat_turn(&self, req: CrewChatRequest) -> Result<TurnId, ProtocolError>;
    fn subscribe_events(&self) -> async_channel::Receiver<BackendEvent>;
}
