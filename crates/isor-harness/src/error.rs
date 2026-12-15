//! Typed errors for `isor-harness` ACP sessions, Studio Crew routing, Musical Context Sieve, and MCP servers.

use std::path::PathBuf;

use isor_analysis::AnalysisError;
use isor_catalog::CatalogError;
use isor_core::CoreError;
use isor_engine::EngineError;
use isor_protocol::{CrewRole, FormatError, ProtocolError, TurnId};
use isor_session::SessionError;
use thiserror::Error;

/// Typed errors produced across `isor-harness` ACP subprocesses, session pooling, crew routing, sieve generation, and MCP IPC.
#[derive(Debug, Error)]
pub enum HarnessError {
    #[error(transparent)]
    Core(#[from] CoreError),

    #[error(transparent)]
    Format(#[from] FormatError),

    #[error(transparent)]
    Protocol(#[from] ProtocolError),

    #[error(transparent)]
    Session(#[from] SessionError),

    #[error(transparent)]
    Engine(#[from] EngineError),

    #[error(transparent)]
    Analysis(#[from] AnalysisError),

    #[error(transparent)]
    Catalog(#[from] CatalogError),

    #[error("filesystem I/O error at '{}': {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error(
        "Unix domain socket path '{}' is {byte_len} bytes (exceeds {max_bytes}-byte limit)",
        path.display()
    )]
    SocketPathTooLong {
        path: PathBuf,
        byte_len: usize,
        max_bytes: usize,
    },

    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("MCP server transport error: {0}")]
    McpTransport(String),

    #[error("invalid ACP session configuration: {0}")]
    InvalidSessionConfig(String),

    #[error("failed to spawn ACP subprocess for {role} ('{}'): {reason}", program.display())]
    AcpSpawn {
        role: CrewRole,
        program: PathBuf,
        reason: String,
    },

    #[error("ACP protocol error on {role}: {reason}")]
    AcpProtocol { role: CrewRole, reason: String },

    #[error("ACP role session for {role} is closed: {reason}")]
    SessionClosed { role: CrewRole, reason: String },

    #[error("Studio Crew turn {turn_id} was cancelled")]
    TurnCancelled { turn_id: TurnId },

    #[error("Studio Crew turn {turn_id} exceeded max handoff hops ({max_hops})")]
    HandoffLimitExceeded { turn_id: TurnId, max_hops: u8 },

    #[error("Studio Crew harness is shutting down")]
    ShuttingDown,
}

impl From<HarnessError> for ProtocolError {
    fn from(err: HarnessError) -> Self {
        match err {
            HarnessError::Core(core) => Self::Core(core),
            HarnessError::Format(fmt) => Self::Format(fmt),
            HarnessError::Protocol(proto) => proto,
            HarnessError::Session(sess) => Self::from(sess),
            HarnessError::Engine(eng) => Self::from(eng),
            HarnessError::Analysis(analysis) => match analysis {
                AnalysisError::Core(core) => Self::Core(core),
                AnalysisError::Format(fmt) => Self::Format(fmt),
                other => Self::InvalidCommand(other.to_string()),
            },
            HarnessError::Catalog(catalog) => match catalog {
                CatalogError::Format(fmt) => Self::Format(fmt),
                CatalogError::InvalidFolder { reason, .. } => Self::InvalidCommand(reason),
                other => Self::BackendUnavailable(other.to_string()),
            },
            HarnessError::InvalidSessionConfig(msg) => Self::InvalidCommand(msg),
            other => Self::BackendUnavailable(other.to_string()),
        }
    }
}
