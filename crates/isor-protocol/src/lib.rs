//! Shared immutable UI/Backend wire snapshots, bounded command/event protocols,
//! lock-free telemetry traits, and `MockStudioBackend` for headless verification.

pub mod commands;
pub mod mock;
pub mod snapshot;
pub mod telemetry;

use std::sync::Arc;

pub use commands::{
    BackendEvent, CrewChatRequest, CrewRole, DEFAULT_EVENT_CHANNEL_CAPACITY, ProjectCommand,
    ProtocolError, TurnId,
};
pub use mock::{MOCK_MAX_TRACK_METERS, MockStudioBackend, MockTelemetry};
pub use snapshot::{
    AbSlot, ChordEvent, LoopRange, MusicalDiffSummary, SessionViewSnapshot, SongSection,
    TrackKind, TrackSnapshot, TransportMeta,
};
pub use telemetry::{RealtimeTelemetryReader, StereoPeakRms};

/// Asynchronous boundary trait through which GPUI dispatches commands and subscribes to Backend state.
pub trait StudioBackendHandle: Clone + Send + Sync + 'static {
    fn telemetry(&self) -> Arc<dyn RealtimeTelemetryReader>;
    fn send_command(&self, cmd: ProjectCommand) -> Result<(), ProtocolError>;
    fn submit_chat_turn(&self, req: CrewChatRequest) -> Result<TurnId, ProtocolError>;
    fn subscribe_events(&self) -> async_channel::Receiver<BackendEvent>;
}
