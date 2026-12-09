//! Typed errors for `isor-harness` Musical Context Sieve, preview staging guards, and MCP socket servers.

use std::path::PathBuf;

use isor_core::CoreError;
use isor_engine::EngineError;
use isor_protocol::{FormatError, ProtocolError};
use isor_session::SessionError;
use thiserror::Error;

/// Typed errors produced across `isor-harness` sieve generation, preview file guards, and MCP IPC.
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
}
