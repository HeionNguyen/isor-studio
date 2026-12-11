//! Extensible `AgentProvider` and `RoleSession` abstractions for hosting Studio Crew roles.

use std::path::PathBuf;
use std::sync::Arc;

use isor_protocol::{AcpHarnessConfig, CrewRole, ProviderKind, QuickChoicePrompt, TurnId};

use crate::error::HarnessError;

/// Launch parameters for spawning a single role-scoped Studio Crew session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoleSessionConfig {
    pub role: CrewRole,
    pub harness: AcpHarnessConfig,
    pub project_cwd_abs: PathBuf,
    pub mcp_bridge_exe_abs: PathBuf,
    pub socket_path: PathBuf,
    pub soul_markdown: String,
}

impl RoleSessionConfig {
    /// Validates session configuration invariants required before spawning an ACP subprocess.
    pub fn validate(&self) -> Result<(), HarnessError> {
        self.harness.validate()?;
        if !self.project_cwd_abs.is_absolute() {
            return Err(HarnessError::InvalidSessionConfig(format!(
                "project_cwd_abs must be an absolute path, got '{}'",
                self.project_cwd_abs.display()
            )));
        }
        if !self.mcp_bridge_exe_abs.is_absolute() {
            return Err(HarnessError::InvalidSessionConfig(format!(
                "mcp_bridge_exe_abs must be an absolute path, got '{}'",
                self.mcp_bridge_exe_abs.display()
            )));
        }
        if self.socket_path.as_os_str().is_empty() {
            return Err(HarnessError::InvalidSessionConfig(
                "socket_path must not be empty".to_owned(),
            ));
        }
        Ok(())
    }
}

/// Real-time streaming updates emitted by a [`RoleSession`] during an active prompt turn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RoleSessionUpdate {
    MessageChunk {
        turn_id: TurnId,
        role: CrewRole,
        text: Arc<str>,
        is_thought: bool,
    },
    ToolActivity {
        turn_id: TurnId,
        role: CrewRole,
        tool_name: Arc<str>,
        status: Arc<str>,
    },
    QuickChoiceRequested(QuickChoicePrompt),
}

/// Normalized stop reason returned when a [`RoleSession::prompt`] call finishes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RoleStopReason {
    EndTurn,
    Cancelled,
    MaxTokens,
    MaxTurnRequests,
    Refusal,
    Other(String),
}

/// Completed output of a single [`RoleSession::prompt`] invocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RolePromptOutcome {
    pub response_text: String,
    pub stop_reason: RoleStopReason,
}

/// Extensible provider factory capable of spawning role-scoped Studio Crew sessions.
#[async_trait::async_trait]
pub trait AgentProvider: Send + Sync + 'static {
    fn provider_kind(&self) -> ProviderKind;

    async fn spawn_role_session(
        &self,
        cfg: RoleSessionConfig,
    ) -> Result<Box<dyn RoleSession>, HarnessError>;
}

/// Live session handle bound to a single [`CrewRole`].
#[async_trait::async_trait]
pub trait RoleSession: Send + Sync + 'static {
    fn role(&self) -> CrewRole;

    fn pid(&self) -> Option<u32>;

    async fn prompt(
        &self,
        turn_id: TurnId,
        text: String,
        event_tx: async_channel::Sender<RoleSessionUpdate>,
    ) -> Result<RolePromptOutcome, HarnessError>;

    fn cancel(&self) -> Result<(), HarnessError>;

    fn resolve_quick_choice(&self, option_id: &str) -> bool;

    fn is_alive(&self) -> bool;

    /// Synchronously force-terminates and reaps any underlying OS subprocesses or process groups
    /// when a session or pool is dropped without awaiting [`RoleSession::shutdown`].
    fn abort_sync(&self) {
        let _ = self.cancel();
    }

    async fn shutdown(&mut self) -> Result<(), HarnessError>;
}
