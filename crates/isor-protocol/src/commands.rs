use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;

use isor_core::{
    BarBeat, ClipId, CoreError, DeviceId, NoteId, SamplePos, Scale, SectionId, TimeSignature,
    TrackId,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::catalog::{
    SampleAuditionState, SampleCatalogQuery, SampleCatalogState, SampleSearchResponse,
};
use crate::crew::{AcpHarnessKind, CrewTurnEvent, QuickChoiceReply};
use crate::format::{
    FormatError, MIXER_TOML_FILE, RACKS_DIR, SCORES_DIR, SESSION_TOML_FILE,
    validate_relative_isor_path,
};
use crate::mcp::{ActionPill, QuickChoicePrompt};
use crate::media::{AudioClipSnapshot, ExportJob, ImportJob, JobId, JobProgress};
use crate::midi::{LiveMidiMessage, LiveMidiSource};
use crate::rack::{CoreRackSpec, MacroBinding, RackFxSpec, RackInstrumentSpec};
use crate::score::{CompiledMidiClip, HumanizeSpec, MidiNotePatch, MidiNoteSpec, ScoreDiagnostic};
use crate::snapshot::{
    AbSlot, AutomationLaneSnapshot, ChordEvent, LoopRange, SendRoute, SessionViewSnapshot,
    SidechainRoute, SongSection, TrackKind,
};

/// Default bounded capacity for `BackendEvent` subscriber channels.
pub const DEFAULT_EVENT_CHANNEL_CAPACITY: usize = 64;

/// Default bounded capacity for `Undo` history entries in session stores.
pub const DEFAULT_MAX_UNDO_DEPTH: usize = 256;

/// Typed errors across `StudioBackendHandle` command, persistence, and event boundaries.
#[derive(Clone, Debug, PartialEq, Error)]
pub enum ProtocolError {
    #[error(transparent)]
    Core(#[from] CoreError),

    #[error(transparent)]
    Format(#[from] FormatError),

    #[error("backend command channel is closed")]
    ChannelClosed,

    #[error("backend event queue is full (capacity {capacity})")]
    ChannelFull { capacity: usize },

    #[error("invalid project command: {0}")]
    InvalidCommand(String),

    #[error("entity not found: {kind} '{id}'")]
    NotFound { kind: &'static str, id: String },

    #[error("persistence I/O error: {0}")]
    Persistence(String),

    #[error("studio backend unavailable: {0}")]
    BackendUnavailable(String),

    #[error("score compilation failed with {} diagnostic(s): {}", diagnostics.len(), first_diagnostic_summary(diagnostics))]
    ScoreCompilation { diagnostics: Arc<[ScoreDiagnostic]> },

    #[error("permission denied for {role} on '{target}': {reason}")]
    PermissionDenied {
        role: CrewRole,
        target: String,
        reason: String,
    },
}

fn first_diagnostic_summary(diagnostics: &[ScoreDiagnostic]) -> String {
    match diagnostics.first() {
        Some(d) => format!("{} ({})", d.message, d.span),
        None => "unknown score error".to_owned(),
    }
}

/// Monotonic identifier for a Studio Crew chat orchestration turn.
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
pub struct TurnId(pub u64);

impl TurnId {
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

impl fmt::Display for TurnId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "turn-{}", self.0)
    }
}

/// 4-bot Studio Crew role identifiers.
#[derive(
    Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum CrewRole {
    Producer,
    Composer,
    Sound,
    Mixer,
}

impl CrewRole {
    pub const ALL: [Self; 4] = [Self::Producer, Self::Composer, Self::Sound, Self::Mixer];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Producer => "producer",
            Self::Composer => "composer",
            Self::Sound => "sound",
            Self::Mixer => "mixer",
        }
    }

    #[must_use]
    pub const fn mention_tag(self) -> &'static str {
        match self {
            Self::Producer => "@producer",
            Self::Composer => "@composer",
            Self::Sound => "@sound",
            Self::Mixer => "@mixer",
        }
    }

    pub fn parse_role(raw: &str) -> Result<Self, FormatError> {
        let trimmed = raw.trim();
        let unprefixed = trimmed.strip_prefix('@').unwrap_or(trimmed);
        match unprefixed.to_ascii_lowercase().as_str() {
            "producer" => Ok(Self::Producer),
            "composer" => Ok(Self::Composer),
            "sound" => Ok(Self::Sound),
            "mixer" => Ok(Self::Mixer),
            _ => Err(FormatError::UnknownCrewRole(raw.to_owned())),
        }
    }

    #[must_use]
    pub const fn owned_isor_glob(self) -> &'static str {
        match self {
            Self::Producer => "session.toml",
            Self::Composer => "scores/*.score",
            Self::Sound => "racks/*.rack.toml",
            Self::Mixer => "mixer.toml",
        }
    }

    #[must_use]
    pub fn can_write_isor_path(self, rel_path: &str) -> bool {
        validate_role_isor_write_path(self, rel_path).is_ok()
    }
}

impl fmt::Display for CrewRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for CrewRole {
    type Err = FormatError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_role(s)
    }
}

/// Validates disjoint runtime `.isor/` file ownership across the 4 Studio Crew roles (`AGENTS.md` §4.4).
///
/// 1. Enforces [`validate_relative_isor_path`] first (rejecting `..`, leading `/`, `\`, NUL, and empty segments).
/// 2. Enforces exact role file boundaries:
///    - `@producer`: `"session.toml"`
///    - `@composer`: `"scores/<stem>.score"` (non-empty `<stem>`, no nested subdirectories)
///    - `@sound`: `"racks/<stem>.rack.toml"` (non-empty `<stem>`, no nested subdirectories)
///    - `@mixer`: `"mixer.toml"`
pub fn validate_role_isor_write_path(role: CrewRole, rel_path: &str) -> Result<(), ProtocolError> {
    validate_relative_isor_path(rel_path, "isor_write_path")?;

    let allowed = match role {
        CrewRole::Producer => rel_path == SESSION_TOML_FILE,
        CrewRole::Composer => rel_path
            .strip_prefix(SCORES_DIR)
            .and_then(|rest| rest.strip_prefix('/'))
            .and_then(|file| file.strip_suffix(".score"))
            .is_some_and(|stem| !stem.is_empty() && !stem.contains('/')),
        CrewRole::Sound => rel_path
            .strip_prefix(RACKS_DIR)
            .and_then(|rest| rest.strip_prefix('/'))
            .and_then(|file| file.strip_suffix(".rack.toml"))
            .is_some_and(|stem| !stem.is_empty() && !stem.contains('/')),
        CrewRole::Mixer => rel_path == MIXER_TOML_FILE,
    };

    if !allowed {
        return Err(ProtocolError::PermissionDenied {
            role,
            target: rel_path.to_owned(),
            reason: format!(
                "role {} may only write '{}'",
                role.mention_tag(),
                role.owned_isor_glob()
            ),
        });
    }
    Ok(())
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawCrewChatRequest {
    prompt: String,
    #[serde(default)]
    explicit_target: Option<CrewRole>,
}

/// Request submitted from Zone 4 Studio Crew Dock to `isor-harness`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawCrewChatRequest")]
pub struct CrewChatRequest {
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explicit_target: Option<CrewRole>,
}

impl CrewChatRequest {
    pub fn new(
        prompt: impl Into<String>,
        explicit_target: Option<CrewRole>,
    ) -> Result<Self, FormatError> {
        let prompt = prompt.into();
        if prompt.trim().is_empty() {
            return Err(FormatError::EmptyField {
                field: "crew_chat_request.prompt",
            });
        }
        Ok(Self {
            prompt,
            explicit_target,
        })
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        if self.prompt.trim().is_empty() {
            return Err(FormatError::EmptyField {
                field: "crew_chat_request.prompt",
            });
        }
        Ok(())
    }
}

impl TryFrom<RawCrewChatRequest> for CrewChatRequest {
    type Error = FormatError;

    fn try_from(raw: RawCrewChatRequest) -> Result<Self, Self::Error> {
        Self::new(raw.prompt, raw.explicit_target)
    }
}

/// Non-blocking mutation commands dispatched from GPUI or MCP/CLI to the Backend control plane.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ProjectCommand {
    // --- Transport & Global Musical Context ---
    SetPlaying(bool),
    Seek(SamplePos),
    SetTitle(String),
    SetBpm(f64),
    SetTimeSignature(TimeSignature),
    SetScale(Scale),
    SetLoopRange(Option<LoopRange>),
    SendLiveMidi {
        target_track_id: Option<TrackId>,
        message: LiveMidiMessage,
        source: LiveMidiSource,
    },

    // --- Track & Mixer Strip CRUD ---
    AddTrack {
        track_id: TrackId,
        name: String,
        kind: TrackKind,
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
    RemoveTrack {
        track_id: TrackId,
    },
    SetTrackMute {
        track_id: TrackId,
        mute: bool,
    },
    SetTrackSolo {
        track_id: TrackId,
        solo: bool,
    },
    SetTrackGainDb {
        track_id: TrackId,
        gain_db: f32,
    },
    SetTrackPan {
        track_id: TrackId,
        pan: f32,
    },
    SetTrackHpfHz {
        track_id: TrackId,
        hpf_hz: Option<f32>,
    },
    SetTrackSidechain {
        track_id: TrackId,
        sidechain: Option<SidechainRoute>,
    },
    SetTrackRegisterHint {
        track_id: TrackId,
        register_hint: Option<String>,
    },
    SetTrackSends {
        track_id: TrackId,
        sends: Vec<SendRoute>,
    },
    UpsertTrackAutomation {
        track_id: TrackId,
        lane: AutomationLaneSnapshot,
    },
    SetMasterGainDb(f32),
    SetMasterLimiterCeilingDbtp(f32),

    // --- Arrangement Section CRUD ---
    AddSection(SongSection),
    UpdateSection(SongSection),
    RemoveSection {
        section_id: SectionId,
    },

    // --- Global Chord Track CRUD ---
    SetChordEvent(ChordEvent),
    RemoveChordEvent {
        position: BarBeat,
    },

    // --- Score DSL Compilation, MIDI Clip & Piano Roll Note Editing (Slice 02) ---
    SetTrackScoreDsl {
        track_id: TrackId,
        score_dsl: String,
    },
    UpsertMidiClip {
        track_id: TrackId,
        clip: CompiledMidiClip,
    },
    RemoveMidiClip {
        track_id: TrackId,
        clip_id: ClipId,
    },
    AddMidiNote {
        track_id: TrackId,
        clip_id: ClipId,
        note: MidiNoteSpec,
    },
    UpdateMidiNote {
        track_id: TrackId,
        clip_id: ClipId,
        note_id: NoteId,
        patch: MidiNotePatch,
    },
    DeleteMidiNote {
        track_id: TrackId,
        clip_id: ClipId,
        note_id: NoteId,
    },
    SetClipGrooveHumanize {
        track_id: TrackId,
        clip_id: ClipId,
        groove: Option<String>,
        humanize: HumanizeSpec,
    },

    // --- Built-in Core Rack & 8-Knob Smart Macro Editing (Slice 04) ---
    SetTrackRack {
        track_id: TrackId,
        rack: Option<CoreRackSpec>,
    },
    SetRackInstrument {
        track_id: TrackId,
        instrument: RackInstrumentSpec,
    },
    SetRackInstrumentParam {
        track_id: TrackId,
        param: String,
        value: f64,
    },
    AddRackFx {
        track_id: TrackId,
        fx: RackFxSpec,
        index: Option<usize>,
    },
    RemoveRackFx {
        track_id: TrackId,
        device_id: DeviceId,
    },
    ReorderRackFx {
        track_id: TrackId,
        device_id: DeviceId,
        target_index: usize,
    },
    SetRackFxEnabled {
        track_id: TrackId,
        device_id: DeviceId,
        enabled: bool,
    },
    SetRackFxParam {
        track_id: TrackId,
        device_id: DeviceId,
        param: String,
        value: f64,
    },
    SetMacroValue {
        track_id: TrackId,
        slot: u8,
        value: f64,
    },
    SetMacroBinding {
        track_id: TrackId,
        binding: MacroBinding,
    },
    RemoveMacroBinding {
        track_id: TrackId,
        slot: u8,
    },

    // --- Audio Clips, Media Import & Offline Export (Slice 05) ---
    ImportMedia(ImportJob),
    UpsertAudioClip {
        track_id: TrackId,
        clip: AudioClipSnapshot,
    },
    RemoveAudioClip {
        track_id: TrackId,
        clip_id: ClipId,
    },
    ExportMedia(ExportJob),
    CancelJob {
        job_id: JobId,
    },

    // --- Atomic A/B Preview & Musical Diff ---
    BeginPreview {
        summary: String,
    },
    SetAbSlot(AbSlot),
    ToggleAbSlot,
    AcceptPreview,
    RevertPreview,

    // --- Undo / Redo & `<name>.isor/` Persistence ---
    Undo,
    Redo,
    OpenProject {
        path: PathBuf,
    },
    SaveProject {
        path: PathBuf,
    },

    // --- ACP Harness & Studio Crew Control Plane (Slice 07) ---
    SetAcpHarness(AcpHarnessKind),
    SelectQuickChoice(QuickChoiceReply),
    CancelCrewTurn {
        turn_id: Option<TurnId>,
    },

    // --- Local Semantic Sample Catalog & Drum Pad Assignment (Slice 09) ---
    AddSampleFolder {
        path: PathBuf,
    },
    RemoveSampleFolder {
        folder_id: String,
    },
    RescanSampleCatalog {
        job_id: Option<JobId>,
    },
    QuerySampleCatalog(SampleCatalogQuery),
    AuditionSample {
        sample_id: Option<String>,
        path: PathBuf,
        gain_db: f32,
    },
    StopSampleAudition,
    SetDrumPadSample {
        track_id: TrackId,
        pad_index: u8,
        sample_path: PathBuf,
        sample_name: Option<String>,
        sample_sha256: Option<String>,
    },
    ClearDrumPadSample {
        track_id: TrackId,
        pad_index: u8,
    },
}

/// Asynchronous events pushed from Backend to GPUI background subscribers.
#[derive(Clone, Debug, PartialEq)]
pub enum BackendEvent {
    SnapshotUpdated(SessionViewSnapshot),
    JobProgressUpdated(JobProgress),
    TurnStarted { turn_id: TurnId, role: CrewRole },
    TurnCompleted { turn_id: TurnId },
    Diagnostic { message: String },
    ActionPillAdded(ActionPill),
    QuickChoicesReported(QuickChoicePrompt),
    CrewTurn(CrewTurnEvent),
    HarnessSelected(AcpHarnessKind),
    SampleCatalogUpdated(SampleCatalogState),
    SampleSearchResults(SampleSearchResponse),
    SampleAuditionStateChanged(SampleAuditionState),
}
