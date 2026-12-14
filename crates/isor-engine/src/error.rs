//! Typed error definitions for `isor-engine`.

use isor_core::CoreError;
use isor_protocol::{FormatError, ProtocolError};
use thiserror::Error;

/// Errors produced by control-plane compilation, lock-free command dispatch, and audio/MIDI hosts.
#[derive(Clone, Debug, PartialEq, Error)]
pub enum EngineError {
    #[error(transparent)]
    Core(#[from] CoreError),

    #[error(transparent)]
    Format(#[from] FormatError),

    #[error(transparent)]
    Protocol(#[from] ProtocolError),

    #[error("real-time command ring buffer is full")]
    CommandQueueFull,

    #[error("real-time compiled graph ring buffer is full")]
    GraphQueueFull,

    #[error("real-time live MIDI ring buffer is full")]
    MidiQueueFull,

    #[error("real-time sample audition ring buffer is full")]
    AuditionQueueFull,

    #[error("audio decode or resample error: {0}")]
    AudioDecode(String),

    #[error("audio host error: {0}")]
    AudioHost(String),

    #[error("MIDI host error: {0}")]
    MidiHost(String),

    #[error("offline render cancelled")]
    Cancelled,
}

impl From<EngineError> for ProtocolError {
    fn from(err: EngineError) -> Self {
        match err {
            EngineError::Core(core_err) => Self::Core(core_err),
            EngineError::Format(fmt_err) => Self::Format(fmt_err),
            EngineError::Protocol(proto_err) => proto_err,
            EngineError::Cancelled => Self::InvalidCommand("offline render cancelled".to_owned()),
            other => Self::BackendUnavailable(other.to_string()),
        }
    }
}
