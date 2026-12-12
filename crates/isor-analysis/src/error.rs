//! Typed error definitions for offline acoustic analysis in `isor-analysis`.

use isor_core::{CoreError, MAX_SAMPLE_RATE, MIN_SAMPLE_RATE};
use isor_protocol::FormatError;
use thiserror::Error;

/// Error returned by offline acoustic analysis routines.
#[derive(Clone, Debug, PartialEq, Error)]
pub enum AnalysisError {
    #[error(transparent)]
    Format(#[from] FormatError),

    #[error(transparent)]
    Core(#[from] CoreError),

    #[error(
        "invalid analysis sample rate {0} Hz (expected {MIN_SAMPLE_RATE}..={MAX_SAMPLE_RATE} Hz)"
    )]
    InvalidSampleRate(u32),

    #[error("analysis sample rate mismatch: expected {expected} Hz, found {found} Hz")]
    SampleRateMismatch { expected: u32, found: u32 },

    #[error(
        "invalid analysis bar range {bar_start}..{bar_end} (expected 1 <= bar_start < bar_end)"
    )]
    InvalidBarRange { bar_start: u32, bar_end: u32 },

    #[error("stereo buffer channel length mismatch: left={left} frames, right={right} frames")]
    ChannelLengthMismatch { left: usize, right: usize },
}
