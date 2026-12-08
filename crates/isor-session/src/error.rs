use std::path::PathBuf;

use isor_core::{AssetId, CoreError, TrackId};
use isor_protocol::{FormatError, JobId, ProtocolError};
use thiserror::Error;

/// Typed errors produced by `isor-session` state validation, command execution, and `.isor/` I/O.
#[derive(Debug, Error)]
pub enum SessionError {
    #[error(transparent)]
    Core(#[from] CoreError),

    #[error(transparent)]
    Format(#[from] FormatError),

    #[error(transparent)]
    Protocol(#[from] ProtocolError),

    #[error("mixer strip references unknown track '{track_id}' not present in session.toml")]
    UnknownMixerStripTrack { track_id: TrackId },

    #[error("track '{track_id}' routes sidechain from unknown source track '{source_track_id}'")]
    DanglingSidechainSource {
        track_id: TrackId,
        source_track_id: TrackId,
    },

    #[error("rack file '{}' declares track_id '{found_track_id}', expected '{expected_track_id}'", path.display())]
    MismatchedRackTrackId {
        path: PathBuf,
        expected_track_id: TrackId,
        found_track_id: TrackId,
    },

    #[error("filesystem I/O error at '{}': {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("failed to parse TOML at '{}': {source}", path.display())]
    TomlDeserialize {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },

    #[error("failed to serialize TOML for '{}': {source}", path.display())]
    TomlSerialize {
        path: PathBuf,
        #[source]
        source: toml::ser::Error,
    },

    #[error("failed to decode media '{}': {reason}", path.display())]
    MediaDecode { path: PathBuf, reason: String },

    #[error("failed to encode media: {reason}")]
    MediaEncode { reason: String },

    #[error("missing audio asset '{asset_id}' at '{}'", path.display())]
    MissingAudioAsset { asset_id: AssetId, path: PathBuf },

    #[error("media job {job_id} was cancelled")]
    JobCancelled { job_id: JobId },
}

impl From<SessionError> for ProtocolError {
    fn from(err: SessionError) -> Self {
        match err {
            SessionError::Core(e) => Self::Core(e),
            SessionError::Format(e) => Self::Format(e),
            SessionError::Protocol(e) => e,
            SessionError::UnknownMixerStripTrack { track_id } => Self::NotFound {
                kind: "TrackId",
                id: track_id.to_string(),
            },
            SessionError::DanglingSidechainSource {
                source_track_id, ..
            } => Self::NotFound {
                kind: "SidechainSourceTrackId",
                id: source_track_id.to_string(),
            },
            SessionError::MismatchedRackTrackId {
                path,
                expected_track_id,
                found_track_id,
            } => Self::Persistence(format!(
                "rack file {} declares track_id '{found_track_id}', expected '{expected_track_id}'",
                path.display()
            )),
            SessionError::Io { path, source } => {
                Self::Persistence(format!("{}: {source}", path.display()))
            }
            SessionError::TomlDeserialize { path, source } => {
                Self::Persistence(format!("TOML parse error in {}: {source}", path.display()))
            }
            SessionError::TomlSerialize { path, source } => Self::Persistence(format!(
                "TOML serialize error for {}: {source}",
                path.display()
            )),
            SessionError::MediaDecode { path, reason } => Self::Persistence(format!(
                "media decode error in {}: {reason}",
                path.display()
            )),
            SessionError::MediaEncode { reason } => {
                Self::Persistence(format!("media encode error: {reason}"))
            }
            SessionError::MissingAudioAsset { asset_id, path } => Self::Persistence(format!(
                "missing audio asset '{asset_id}' at {}",
                path.display()
            )),
            SessionError::JobCancelled { job_id } => {
                Self::InvalidCommand(format!("media job {job_id} was cancelled"))
            }
        }
    }
}
