//! ACP subprocess pool, 4-role Studio Crew router, Musical Context Sieve, and embedded MCP server.

use isor_analysis as _;
use isor_catalog as _;

pub mod analysis;
pub mod catalog;
pub mod error;
pub mod mcp_server;
pub mod preview_guard;
pub mod sieve;

pub use analysis::{build_bounce_view_snapshot, compute_acoustic_metrics_for_state};
pub use catalog::McpCatalogStore;
pub use error::HarnessError;
pub use mcp_server::{
    ALL_CREW_ROLES, MAX_MCP_SOCKET_PATH_BYTES, McpSocketCluster, RoleScopedMcpServer,
    default_mcp_runtime_dir, validate_socket_path_len,
};
pub use preview_guard::PreviewFileGuard;
pub use sieve::{build_musical_context_sieve, build_musical_context_sieve_from_backend};
