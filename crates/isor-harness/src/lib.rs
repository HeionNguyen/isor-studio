//! ACP subprocess pool, 4-role Studio Crew router, Musical Context Sieve, and embedded MCP server.

use isor_catalog as _;

pub mod acp_client;
pub mod analysis;
pub mod catalog;
pub mod crew_backend;
pub mod error;
pub mod handoff;
pub mod mcp_server;
pub mod mock_agent;
pub mod pool;
pub mod preview_guard;
pub mod provider;
pub mod router;
pub mod sieve;

pub use acp_client::{
    AcpCliProvider, AcpCliRoleSession, ProcessGroupGuard, SCOPED_MCP_SERVER_NAME,
    build_scoped_mcp_server,
};
pub use analysis::{
    BounceAnalysisOutcome, build_bounce_view_snapshot, compute_acoustic_comparison_for_states,
    compute_acoustic_metrics_for_state,
};
pub use catalog::McpCatalogStore;
pub use crew_backend::{CrewOrchestrator, StudioCrewBackend, StudioCrewConfig};
pub use error::HarnessError;
pub use handoff::{
    HandoffDirective, parse_column1_handoffs, parse_user_direct_target, summarize_role_response,
};
pub use mcp_server::{
    ALL_CREW_ROLES, MAX_MCP_SOCKET_PATH_BYTES, McpSocketCluster, RoleScopedMcpServer,
    default_mcp_runtime_dir, validate_socket_path_len,
};
pub use pool::{AcpSessionPool, AcpSessionPoolConfig, PooledRoleLease, default_role_soul};
pub use preview_guard::PreviewFileGuard;
pub use provider::{
    AgentProvider, RolePromptOutcome, RoleSession, RoleSessionConfig, RoleSessionUpdate,
    RoleStopReason,
};
pub use router::{CrewRouter, CrewTurnOutcome, TurnCancellationToken};
pub use sieve::{build_musical_context_sieve, build_musical_context_sieve_from_backend};
