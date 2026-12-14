//! Typed error hierarchy for `isor-catalog` (zero-panic production error handling).

use std::path::PathBuf;
use std::time::Duration;

use isor_analysis::AnalysisError;
use isor_protocol::FormatError;
use thiserror::Error;

/// Error returned by local sample catalog database, audio analysis, indexing, and search operations.
#[derive(Debug, Error)]
pub enum CatalogError {
    /// Underlying SQLite / `rusqlite` error.
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    /// Filesystem I/O error associated with a specific path.
    #[error("i/o error at '{}': {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    /// Audio container probing or codec decoding failure.
    #[error("audio decode error for '{}': {reason}", path.display())]
    Decode { path: PathBuf, reason: String },

    /// File extension or container is not a supported sample format (`.wav`, `.flac`, `.mp3`).
    #[error("unsupported audio format for '{}'", path.display())]
    UnsupportedFormat { path: PathBuf },

    /// Protocol DTO validation error.
    #[error("format validation error: {0}")]
    Format(#[from] FormatError),

    /// Acoustic loudness / analysis error.
    #[error("analysis error: {0}")]
    Analysis(#[from] AnalysisError),

    /// File-backed SQLite database failed to enter WAL journal mode.
    #[error("expected SQLite WAL journal mode, got '{0}'")]
    UnexpectedJournalMode(String),

    /// Configured SQLite `busy_timeout` exceeds `i32::MAX` milliseconds.
    #[error("busy timeout {0:?} exceeds SQLite i32 millisecond limit")]
    BusyTimeoutOverflow(Duration),

    /// Unable to resolve the default user catalog database location.
    #[error("unable to resolve default catalog database path: {0}")]
    DefaultPathUnavailable(String),

    /// Invalid or empty sample folder path.
    #[error("invalid folder path '{}': {reason}", path.display())]
    InvalidFolder { path: PathBuf, reason: String },

    /// Background indexing operation was cooperatively cancelled.
    #[error("catalog indexing cancelled")]
    Cancelled,
}
