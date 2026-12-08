use std::path::PathBuf;
use std::sync::Arc;

use isor_core::{
    BarBeat, ClipId, CoreError, DeviceId, NoteId, SamplePos, Scale, SectionId, TimeSignature,
    TrackId,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::format::FormatError;
use crate::media::{AudioClipSnapshot, ExportJob, ImportJob, JobId, JobProgress};
use crate::midi::{LiveMidiMessage, LiveMidiSource};
use crate::rack::{CoreRackSpec, MacroBinding, RackFxSpec, RackInstrumentSpec};
use crate::score::{CompiledMidiClip, HumanizeSpec, MidiNotePatch, MidiNoteSpec, ScoreDiagnostic};
use crate::snapshot::{
    AbSlot, ChordEvent, LoopRange, SessionViewSnapshot, SidechainRoute, SongSection, TrackKind,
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
    ScoreCompilation {
        diagnostics: Arc<[ScoreDiagnostic]>,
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
    Copy, Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct TurnId(pub u64);

/// 4-bot Studio Crew role identifiers.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CrewRole {
    Producer,
    Composer,
    Sound,
    Mixer,
}

/// Request submitted from Zone 4 Studio Crew Dock to `isor-harness`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrewChatRequest {
    pub prompt: String,
    pub explicit_target: Option<CrewRole>,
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
}

/// Asynchronous events pushed from Backend to GPUI background subscribers.
#[derive(Clone, Debug, PartialEq)]
pub enum BackendEvent {
    SnapshotUpdated(SessionViewSnapshot),
    JobProgressUpdated(JobProgress),
    TurnStarted { turn_id: TurnId, role: CrewRole },
    TurnCompleted { turn_id: TurnId },
    Diagnostic { message: String },
}
