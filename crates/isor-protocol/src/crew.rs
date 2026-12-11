//! Studio Crew ACP harness configuration, routing modes, non-blocking Quick-Choice replies,
//! and streaming turn telemetry DTOs (`Slice 07`).

use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::commands::{CrewRole, TurnId};
use crate::format::FormatError;
use crate::mcp::QuickChoicePrompt;

/// Default idle TTL (`180` seconds) before lazy specialist ACP sessions (`@composer`, `@sound`,
/// `@mixer`) are evicted from the process pool.
pub const DEFAULT_ACP_IDLE_TTL_MS: u64 = 180_000;
/// Minimum allowed ACP idle TTL (`10` milliseconds, supporting fast deterministic eviction tests).
pub const MIN_ACP_IDLE_TTL_MS: u64 = 10;
/// Maximum allowed ACP idle TTL (`24` hours).
pub const MAX_ACP_IDLE_TTL_MS: u64 = 86_400_000;

/// Default graceful `SIGTERM` wait window (`500` ms) before escalating to process-group `SIGKILL`.
pub const DEFAULT_ACP_SHUTDOWN_GRACE_MS: u64 = 500;
/// Minimum allowed graceful shutdown window (`10` ms).
pub const MIN_ACP_SHUTDOWN_GRACE_MS: u64 = 10;
/// Maximum allowed graceful shutdown window (`30` seconds).
pub const MAX_ACP_SHUTDOWN_GRACE_MS: u64 = 30_000;

/// Default maximum sequential handoff hops within a single Studio Crew turn.
pub const DEFAULT_MAX_CREW_HANDOFF_HOPS: u8 = 3;
/// Minimum allowed crew handoff hop budget.
pub const MIN_CREW_HANDOFF_HOPS: u8 = 1;
/// Maximum allowed crew handoff hop budget.
pub const MAX_CREW_HANDOFF_HOPS: u8 = 8;

fn default_acp_idle_ttl_ms() -> u64 {
    DEFAULT_ACP_IDLE_TTL_MS
}

fn default_acp_shutdown_grace_ms() -> u64 {
    DEFAULT_ACP_SHUTDOWN_GRACE_MS
}

fn default_max_crew_handoff_hops() -> u8 {
    DEFAULT_MAX_CREW_HANDOFF_HOPS
}

fn normalize_non_empty_arc_str(
    raw: impl Into<Arc<str>>,
    field: &'static str,
) -> Result<Arc<str>, FormatError> {
    let arc = raw.into();
    let trimmed = arc.trim();
    if trimmed.is_empty() {
        return Err(FormatError::EmptyField { field });
    }
    if trimmed.len() == arc.len() {
        Ok(arc)
    } else {
        Ok(Arc::from(trimmed))
    }
}

/// Extensible agent runtime provider discriminator (`AGENTS.md` §4.3).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    #[default]
    AcpCli,
}

impl ProviderKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AcpCli => "acp_cli",
        }
    }
}

impl fmt::Display for ProviderKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Supported external ACP CLI harness presets selectable in Zone 4 Studio Crew Dock.
#[derive(
    Copy,
    Clone,
    Debug,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum AcpHarnessKind {
    #[default]
    AgyAcp,
    Codex,
    ClaudeCode,
}

impl AcpHarnessKind {
    pub const ALL: [Self; 3] = [Self::AgyAcp, Self::Codex, Self::ClaudeCode];

    #[must_use]
    pub const fn all() -> [Self; 3] {
        Self::ALL
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AgyAcp => "agy_acp",
            Self::Codex => "codex",
            Self::ClaudeCode => "claude_code",
        }
    }

    #[must_use]
    pub const fn display_label(self) -> &'static str {
        match self {
            Self::AgyAcp => "Antigravity (agy acp)",
            Self::Codex => "Codex CLI (codex)",
            Self::ClaudeCode => "Claude Code (claude-code)",
        }
    }

    #[must_use]
    pub const fn short_label(self) -> &'static str {
        match self {
            Self::AgyAcp => "agy acp",
            Self::Codex => "codex",
            Self::ClaudeCode => "claude-code",
        }
    }

    #[must_use]
    pub const fn default_program(self) -> &'static str {
        match self {
            Self::AgyAcp => "agy",
            Self::Codex => "codex",
            Self::ClaudeCode => "claude-code",
        }
    }

    #[must_use]
    pub const fn default_args(self) -> &'static [&'static str] {
        match self {
            Self::AgyAcp => &["acp"],
            Self::Codex | Self::ClaudeCode => &[],
        }
    }

    pub fn parse_kind(raw: &str) -> Result<Self, FormatError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(FormatError::EmptyField {
                field: "acp_harness.kind",
            });
        }
        match trimmed.to_ascii_lowercase().as_str() {
            "agy_acp" | "agy-acp" | "agy acp" | "agy" | "antigravity" | "antigravity-cli" => {
                Ok(Self::AgyAcp)
            }
            "codex" | "codex-cli" | "codex_cli" => Ok(Self::Codex),
            "claude_code" | "claude-code" | "claude code" | "claude" => Ok(Self::ClaudeCode),
            _ => Err(FormatError::InvalidToolArguments {
                field: "acp_harness.kind",
                reason: "unknown ACP CLI harness (expected agy_acp, codex, or claude_code)",
            }),
        }
    }
}

impl fmt::Display for AcpHarnessKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AcpHarnessKind {
    type Err = FormatError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_kind(s)
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawAcpHarnessConfig {
    #[serde(default)]
    kind: AcpHarnessKind,
    #[serde(default)]
    command_override: Option<PathBuf>,
    #[serde(default)]
    extra_args: Vec<String>,
    #[serde(default = "default_acp_idle_ttl_ms")]
    idle_ttl_ms: u64,
    #[serde(default = "default_acp_shutdown_grace_ms")]
    shutdown_grace_ms: u64,
    #[serde(default = "default_max_crew_handoff_hops")]
    max_handoff_hops: u8,
}

/// Validated runtime configuration for spawning and pooling ACP CLI harness subprocesses.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawAcpHarnessConfig")]
pub struct AcpHarnessConfig {
    pub kind: AcpHarnessKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_override: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_args: Vec<String>,
    pub idle_ttl_ms: u64,
    pub shutdown_grace_ms: u64,
    pub max_handoff_hops: u8,
}

impl AcpHarnessConfig {
    pub fn new(
        kind: AcpHarnessKind,
        command_override: Option<PathBuf>,
        extra_args: Vec<String>,
        idle_ttl_ms: u64,
        shutdown_grace_ms: u64,
        max_handoff_hops: u8,
    ) -> Result<Self, FormatError> {
        let cfg = Self {
            kind,
            command_override,
            extra_args,
            idle_ttl_ms,
            shutdown_grace_ms,
            max_handoff_hops,
        };
        cfg.validate()?;
        Ok(cfg)
    }

    #[must_use]
    pub fn for_kind(kind: AcpHarnessKind) -> Self {
        Self {
            kind,
            command_override: None,
            extra_args: Vec::new(),
            idle_ttl_ms: DEFAULT_ACP_IDLE_TTL_MS,
            shutdown_grace_ms: DEFAULT_ACP_SHUTDOWN_GRACE_MS,
            max_handoff_hops: DEFAULT_MAX_CREW_HANDOFF_HOPS,
        }
    }

    pub fn with_command_override(
        mut self,
        program: impl Into<PathBuf>,
        extra_args: Vec<String>,
    ) -> Result<Self, FormatError> {
        self.command_override = Some(program.into());
        self.extra_args = extra_args;
        self.validate()?;
        Ok(self)
    }

    pub fn with_idle_ttl_ms(mut self, ms: u64) -> Result<Self, FormatError> {
        self.idle_ttl_ms = ms;
        self.validate()?;
        Ok(self)
    }

    pub fn with_shutdown_grace_ms(mut self, ms: u64) -> Result<Self, FormatError> {
        self.shutdown_grace_ms = ms;
        self.validate()?;
        Ok(self)
    }

    pub fn with_max_handoff_hops(mut self, hops: u8) -> Result<Self, FormatError> {
        self.max_handoff_hops = hops;
        self.validate()?;
        Ok(self)
    }

    /// Returns `command_override` when set, otherwise `PathBuf::from(self.kind.default_program())`.
    #[must_use]
    pub fn effective_program(&self) -> PathBuf {
        match self.command_override {
            Some(ref path) => path.clone(),
            None => PathBuf::from(self.kind.default_program()),
        }
    }

    /// Returns CLI arguments passed to [`Self::effective_program`]:
    /// - When `command_override` is `Some`, uses `self.extra_args` verbatim (so custom binaries
    ///   such as `mock-acp-agent` are not unexpectedly passed `"acp"`).
    /// - When `command_override` is `None`, prepends `self.kind.default_args()` before `self.extra_args`.
    #[must_use]
    pub fn effective_args(&self) -> Vec<String> {
        if self.command_override.is_some() {
            return self.extra_args.clone();
        }
        let mut args: Vec<String> = self
            .kind
            .default_args()
            .iter()
            .map(|arg| (*arg).to_owned())
            .collect();
        args.extend(self.extra_args.iter().cloned());
        args
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        if let Some(ref path) = self.command_override
            && (path.as_os_str().is_empty() || path.to_string_lossy().trim().is_empty())
        {
            return Err(FormatError::EmptyField {
                field: "acp_harness.command_override",
            });
        }
        if !(MIN_ACP_IDLE_TTL_MS..=MAX_ACP_IDLE_TTL_MS).contains(&self.idle_ttl_ms) {
            return Err(FormatError::OutOfRange {
                field: "acp_harness.idle_ttl_ms",
                value: self.idle_ttl_ms as f64,
                min: MIN_ACP_IDLE_TTL_MS as f64,
                max: MAX_ACP_IDLE_TTL_MS as f64,
            });
        }
        if !(MIN_ACP_SHUTDOWN_GRACE_MS..=MAX_ACP_SHUTDOWN_GRACE_MS)
            .contains(&self.shutdown_grace_ms)
        {
            return Err(FormatError::OutOfRange {
                field: "acp_harness.shutdown_grace_ms",
                value: self.shutdown_grace_ms as f64,
                min: MIN_ACP_SHUTDOWN_GRACE_MS as f64,
                max: MAX_ACP_SHUTDOWN_GRACE_MS as f64,
            });
        }
        if !(MIN_CREW_HANDOFF_HOPS..=MAX_CREW_HANDOFF_HOPS).contains(&self.max_handoff_hops) {
            return Err(FormatError::OutOfRange {
                field: "acp_harness.max_handoff_hops",
                value: f64::from(self.max_handoff_hops),
                min: f64::from(MIN_CREW_HANDOFF_HOPS),
                max: f64::from(MAX_CREW_HANDOFF_HOPS),
            });
        }
        Ok(())
    }
}

impl Default for AcpHarnessConfig {
    fn default() -> Self {
        Self::for_kind(AcpHarnessKind::default())
    }
}

impl TryFrom<RawAcpHarnessConfig> for AcpHarnessConfig {
    type Error = FormatError;

    fn try_from(raw: RawAcpHarnessConfig) -> Result<Self, Self::Error> {
        Self::new(
            raw.kind,
            raw.command_override,
            raw.extra_args,
            raw.idle_ttl_ms,
            raw.shutdown_grace_ms,
            raw.max_handoff_hops,
        )
    }
}

/// Studio Crew turn routing modes (`1 Room — 3 Execution Paths`).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CrewRoutingMode {
    FastPath,
    ParallelCrew,
    DirectBypass,
}

impl CrewRoutingMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FastPath => "fast_path",
            Self::ParallelCrew => "parallel_crew",
            Self::DirectBypass => "direct_bypass",
        }
    }

    #[must_use]
    pub const fn display_label(self) -> &'static str {
        match self {
            Self::FastPath => "Fast-Path",
            Self::ParallelCrew => "Parallel Crew",
            Self::DirectBypass => "Direct 1-Hop",
        }
    }
}

impl fmt::Display for CrewRoutingMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawQuickChoiceReply {
    #[serde(default)]
    turn_id: Option<TurnId>,
    role: CrewRole,
    option_id: Arc<str>,
    option_label: Arc<str>,
}

/// Non-blocking user selection of a Quick-Choice chip dispatched from Zone 4 Studio Crew Dock.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawQuickChoiceReply")]
pub struct QuickChoiceReply {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<TurnId>,
    pub role: CrewRole,
    pub option_id: Arc<str>,
    pub option_label: Arc<str>,
}

impl QuickChoiceReply {
    pub fn new(
        turn_id: Option<TurnId>,
        role: CrewRole,
        option_id: impl Into<Arc<str>>,
        option_label: impl Into<Arc<str>>,
    ) -> Result<Self, FormatError> {
        let option_id = normalize_non_empty_arc_str(option_id, "quick_choice_reply.option_id")?;
        let option_label =
            normalize_non_empty_arc_str(option_label, "quick_choice_reply.option_label")?;
        Ok(Self {
            turn_id,
            role,
            option_id,
            option_label,
        })
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        if self.option_id.trim().is_empty() {
            return Err(FormatError::EmptyField {
                field: "quick_choice_reply.option_id",
            });
        }
        if self.option_label.trim().is_empty() {
            return Err(FormatError::EmptyField {
                field: "quick_choice_reply.option_label",
            });
        }
        Ok(())
    }
}

impl TryFrom<RawQuickChoiceReply> for QuickChoiceReply {
    type Error = FormatError;

    fn try_from(raw: RawQuickChoiceReply) -> Result<Self, Self::Error> {
        Self::new(raw.turn_id, raw.role, raw.option_id, raw.option_label)
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum RawCrewTurnEvent {
    TurnRouted {
        turn_id: TurnId,
        mode: CrewRoutingMode,
        initial_role: CrewRole,
        harness: AcpHarnessKind,
    },
    RoleSpawned {
        turn_id: TurnId,
        role: CrewRole,
        reused_warm: bool,
    },
    RoleMessageChunk {
        turn_id: TurnId,
        role: CrewRole,
        text: Arc<str>,
        #[serde(default)]
        is_thought: bool,
    },
    RoleToolActivity {
        turn_id: TurnId,
        role: CrewRole,
        tool_name: Arc<str>,
        status: Arc<str>,
    },
    HandoffTriggered {
        turn_id: TurnId,
        from: CrewRole,
        targets: Arc<[CrewRole]>,
        #[serde(default)]
        parallel: bool,
        hop: u8,
    },
    RoleCompleted {
        turn_id: TurnId,
        role: CrewRole,
        summary: Arc<str>,
    },
    QuickChoiceRequested(QuickChoicePrompt),
    TurnFinished {
        turn_id: TurnId,
        mode: CrewRoutingMode,
        completed_roles: Arc<[CrewRole]>,
        #[serde(default)]
        has_pending_preview: bool,
    },
    TurnFailed {
        turn_id: TurnId,
        #[serde(default)]
        role: Option<CrewRole>,
        message: Arc<str>,
    },
}

/// Fine-grained streaming telemetry emitted by `isor-harness` during a Studio Crew turn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", try_from = "RawCrewTurnEvent")]
pub enum CrewTurnEvent {
    TurnRouted {
        turn_id: TurnId,
        mode: CrewRoutingMode,
        initial_role: CrewRole,
        harness: AcpHarnessKind,
    },
    RoleSpawned {
        turn_id: TurnId,
        role: CrewRole,
        reused_warm: bool,
    },
    RoleMessageChunk {
        turn_id: TurnId,
        role: CrewRole,
        text: Arc<str>,
        is_thought: bool,
    },
    RoleToolActivity {
        turn_id: TurnId,
        role: CrewRole,
        tool_name: Arc<str>,
        status: Arc<str>,
    },
    HandoffTriggered {
        turn_id: TurnId,
        from: CrewRole,
        targets: Arc<[CrewRole]>,
        parallel: bool,
        hop: u8,
    },
    RoleCompleted {
        turn_id: TurnId,
        role: CrewRole,
        summary: Arc<str>,
    },
    QuickChoiceRequested(QuickChoicePrompt),
    TurnFinished {
        turn_id: TurnId,
        mode: CrewRoutingMode,
        completed_roles: Arc<[CrewRole]>,
        has_pending_preview: bool,
    },
    TurnFailed {
        turn_id: TurnId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        role: Option<CrewRole>,
        message: Arc<str>,
    },
}

impl CrewTurnEvent {
    #[must_use]
    pub fn turn_id(&self) -> Option<TurnId> {
        match self {
            Self::TurnRouted { turn_id, .. }
            | Self::RoleSpawned { turn_id, .. }
            | Self::RoleMessageChunk { turn_id, .. }
            | Self::RoleToolActivity { turn_id, .. }
            | Self::HandoffTriggered { turn_id, .. }
            | Self::RoleCompleted { turn_id, .. }
            | Self::TurnFinished { turn_id, .. }
            | Self::TurnFailed { turn_id, .. } => Some(*turn_id),
            Self::QuickChoiceRequested(prompt) => prompt.turn_id,
        }
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        match self {
            Self::TurnRouted { .. } | Self::RoleSpawned { .. } | Self::RoleCompleted { .. } => {
                Ok(())
            }
            Self::RoleMessageChunk { text, .. } => {
                if text.is_empty() {
                    return Err(FormatError::EmptyField {
                        field: "crew_turn_event.role_message_chunk.text",
                    });
                }
                Ok(())
            }
            Self::RoleToolActivity {
                tool_name, status, ..
            } => {
                if tool_name.trim().is_empty() {
                    return Err(FormatError::EmptyField {
                        field: "crew_turn_event.role_tool_activity.tool_name",
                    });
                }
                if status.trim().is_empty() {
                    return Err(FormatError::EmptyField {
                        field: "crew_turn_event.role_tool_activity.status",
                    });
                }
                Ok(())
            }
            Self::HandoffTriggered { targets, hop, .. } => {
                if targets.is_empty() {
                    return Err(FormatError::EmptyField {
                        field: "crew_turn_event.handoff_triggered.targets",
                    });
                }
                if !(MIN_CREW_HANDOFF_HOPS..=MAX_CREW_HANDOFF_HOPS).contains(hop) {
                    return Err(FormatError::OutOfRange {
                        field: "crew_turn_event.handoff_triggered.hop",
                        value: f64::from(*hop),
                        min: f64::from(MIN_CREW_HANDOFF_HOPS),
                        max: f64::from(MAX_CREW_HANDOFF_HOPS),
                    });
                }
                Ok(())
            }
            Self::QuickChoiceRequested(prompt) => prompt.validate(),
            Self::TurnFinished {
                completed_roles, ..
            } => {
                if completed_roles.is_empty() {
                    return Err(FormatError::EmptyField {
                        field: "crew_turn_event.turn_finished.completed_roles",
                    });
                }
                Ok(())
            }
            Self::TurnFailed { message, .. } => {
                if message.trim().is_empty() {
                    return Err(FormatError::EmptyField {
                        field: "crew_turn_event.turn_failed.message",
                    });
                }
                Ok(())
            }
        }
    }
}

impl TryFrom<RawCrewTurnEvent> for CrewTurnEvent {
    type Error = FormatError;

    fn try_from(raw: RawCrewTurnEvent) -> Result<Self, Self::Error> {
        let event = match raw {
            RawCrewTurnEvent::TurnRouted {
                turn_id,
                mode,
                initial_role,
                harness,
            } => Self::TurnRouted {
                turn_id,
                mode,
                initial_role,
                harness,
            },
            RawCrewTurnEvent::RoleSpawned {
                turn_id,
                role,
                reused_warm,
            } => Self::RoleSpawned {
                turn_id,
                role,
                reused_warm,
            },
            RawCrewTurnEvent::RoleMessageChunk {
                turn_id,
                role,
                text,
                is_thought,
            } => Self::RoleMessageChunk {
                turn_id,
                role,
                text,
                is_thought,
            },
            RawCrewTurnEvent::RoleToolActivity {
                turn_id,
                role,
                tool_name,
                status,
            } => Self::RoleToolActivity {
                turn_id,
                role,
                tool_name,
                status,
            },
            RawCrewTurnEvent::HandoffTriggered {
                turn_id,
                from,
                targets,
                parallel,
                hop,
            } => Self::HandoffTriggered {
                turn_id,
                from,
                targets,
                parallel,
                hop,
            },
            RawCrewTurnEvent::RoleCompleted {
                turn_id,
                role,
                summary,
            } => Self::RoleCompleted {
                turn_id,
                role,
                summary,
            },
            RawCrewTurnEvent::QuickChoiceRequested(prompt) => Self::QuickChoiceRequested(prompt),
            RawCrewTurnEvent::TurnFinished {
                turn_id,
                mode,
                completed_roles,
                has_pending_preview,
            } => Self::TurnFinished {
                turn_id,
                mode,
                completed_roles,
                has_pending_preview,
            },
            RawCrewTurnEvent::TurnFailed {
                turn_id,
                role,
                message,
            } => Self::TurnFailed {
                turn_id,
                role,
                message,
            },
        };
        event.validate()?;
        Ok(event)
    }
}
