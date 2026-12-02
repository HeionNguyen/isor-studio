use isor_core::{CoreError, SamplePos, Scale, TimeSignature, TrackId};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::snapshot::{LoopRange, SessionViewSnapshot};

/// Default bounded capacity for `BackendEvent` subscriber channels.
pub const DEFAULT_EVENT_CHANNEL_CAPACITY: usize = 64;

/// Typed errors across `StudioBackendHandle` command and event boundaries.
#[derive(Clone, Debug, PartialEq, Error)]
pub enum ProtocolError {
    #[error(transparent)]
    Core(#[from] CoreError),

    #[error("backend command channel is closed")]
    ChannelClosed,

    #[error("backend event queue is full (capacity {capacity})")]
    ChannelFull { capacity: usize },

    #[error("invalid project command: {0}")]
    InvalidCommand(String),

    #[error("studio backend unavailable: {0}")]
    BackendUnavailable(String),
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

/// Non-blocking mutation commands dispatched from GPUI to the Backend control plane.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ProjectCommand {
    SetPlaying(bool),
    Seek(SamplePos),
    SetBpm(f64),
    SetTimeSignature(TimeSignature),
    SetScale(Scale),
    SetLoopRange(Option<LoopRange>),
    SetTrackMute { track_id: TrackId, mute: bool },
    SetTrackSolo { track_id: TrackId, solo: bool },
    SetTrackGainDb { track_id: TrackId, gain_db: f32 },
    SetTrackPan { track_id: TrackId, pan: f32 },
    ToggleAbSlot,
    AcceptPreview,
    RevertPreview,
    Undo,
    Redo,
}

/// Asynchronous events pushed from Backend to GPUI background subscribers.
#[derive(Clone, Debug, PartialEq)]
pub enum BackendEvent {
    SnapshotUpdated(SessionViewSnapshot),
    TurnStarted { turn_id: TurnId, role: CrewRole },
    TurnCompleted { turn_id: TurnId },
    Diagnostic { message: String },
}
