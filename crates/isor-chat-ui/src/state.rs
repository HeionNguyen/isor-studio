use std::sync::Arc;

use gpui::{KeyDownEvent, Rgba};
use isor_protocol::{
    AcpHarnessKind, ActionPill, ActionPillId, CrewChatRequest, CrewRole, CrewRoutingMode,
    CrewTurnEvent, QuickChoiceOption, QuickChoicePrompt, QuickChoiceReply, TurnId,
};
use isor_ui_kit::StudioTheme;
use thiserror::Error;

/// Typed errors for `isor-chat-ui` layout and configuration validation.
#[derive(Clone, Debug, PartialEq, Error)]
pub enum ChatUiError {
    #[error("{field} must be finite, got {value}")]
    NonFinite { field: &'static str, value: f64 },

    #[error("{field} value {value} out of range [{min}..={max}]")]
    OutOfRange {
        field: &'static str,
        value: f64,
        min: f64,
        max: f64,
    },
}

/// Formats a [`CrewRole`] mention handle (`"@producer"`, `"@composer"`, `"@sound"`, `"@mixer"`).
#[must_use]
pub const fn crew_role_tag(role: CrewRole) -> &'static str {
    role.mention_tag()
}

/// Human-readable Studio Crew title displayed in autocomplete and cards.
#[must_use]
pub const fn crew_role_title(role: CrewRole) -> &'static str {
    match role {
        CrewRole::Producer => "Producer",
        CrewRole::Composer => "Composer",
        CrewRole::Sound => "Sound Designer",
        CrewRole::Mixer => "Mix Engineer",
    }
}

/// Concise `.isor/` domain ownership hint shown in the `@bot` autocomplete menu.
#[must_use]
pub const fn crew_role_domain_hint(role: CrewRole) -> &'static str {
    match role {
        CrewRole::Producer => "session.toml · Tempo, Key, Sections & Chords",
        CrewRole::Composer => "scores/*.score · IsorScore MIDI & Groove",
        CrewRole::Sound => "racks/*.rack.toml · Samples, Synths & 8 Macros",
        CrewRole::Mixer => "mixer.toml · Balance, Routing, LUFS & Peak",
    }
}

/// Distinct accent color per [`CrewRole`] drawn from [`StudioTheme`].
#[must_use]
pub const fn crew_role_accent_color(role: CrewRole, theme: &StudioTheme) -> Rgba {
    match role {
        CrewRole::Producer => theme.accent_primary,
        CrewRole::Composer => theme.accent_preview_b,
        CrewRole::Sound => theme.accent_loop,
        CrewRole::Mixer => theme.accent_play,
    }
}

/// Formats a Studio Crew handoff chain arrow (e.g. `"@producer -> @composer + @sound"`).
#[must_use]
pub fn format_crew_handoff(from: CrewRole, targets: &[CrewRole], parallel: bool) -> String {
    if targets.is_empty() {
        return crew_role_tag(from).to_owned();
    }
    let sep = if parallel { " + " } else { " -> " };
    let joined: Vec<&'static str> = targets.iter().map(|role| crew_role_tag(*role)).collect();
    format!("{} -> {}", crew_role_tag(from), joined.join(sep))
}

/// Formats the completed-role chain of a finished Studio Crew turn, collapsing the parallel
/// `@composer + @sound` stage in [`CrewRoutingMode::ParallelCrew`].
#[must_use]
pub fn format_completed_roles_chain(mode: CrewRoutingMode, completed_roles: &[CrewRole]) -> String {
    if completed_roles.is_empty() {
        return mode.display_label().to_owned();
    }
    if mode == CrewRoutingMode::ParallelCrew
        && completed_roles.len() == 4
        && completed_roles[0] == CrewRole::Producer
        && completed_roles[3] == CrewRole::Mixer
        && ((completed_roles[1] == CrewRole::Composer && completed_roles[2] == CrewRole::Sound)
            || (completed_roles[1] == CrewRole::Sound && completed_roles[2] == CrewRole::Composer))
    {
        return format!(
            "{} -> {} + {} -> {}",
            crew_role_tag(completed_roles[0]),
            crew_role_tag(completed_roles[1]),
            crew_role_tag(completed_roles[2]),
            crew_role_tag(completed_roles[3]),
        );
    }
    let tags: Vec<&'static str> = completed_roles
        .iter()
        .map(|role| crew_role_tag(*role))
        .collect();
    tags.join(" -> ")
}

/// Formats a live pipeline or active-role summary for the Zone 4 routing header strip.
#[must_use]
pub fn format_routing_pipeline_hint(mode: CrewRoutingMode, active_roles: &[CrewRole]) -> String {
    if !active_roles.is_empty() {
        let joined: Vec<&'static str> = active_roles
            .iter()
            .map(|role| crew_role_tag(*role))
            .collect();
        return format!("Active: {}", joined.join(" + "));
    }
    match mode {
        CrewRoutingMode::FastPath => "@producer · 1-Hop Fast-Path".to_owned(),
        CrewRoutingMode::ParallelCrew => "@producer -> @composer + @sound -> @mixer".to_owned(),
        CrewRoutingMode::DirectBypass => "Direct @bot 1-Hop".to_owned(),
    }
}

/// Parses an optional leading `@producer` / `@composer` / `@sound` / `@mixer` mention from user input.
#[must_use]
pub fn parse_crew_chat_request(
    raw_input: &str,
    fallback_target: Option<CrewRole>,
) -> Option<CrewChatRequest> {
    let trimmed = raw_input.trim();
    if trimmed.is_empty() {
        return None;
    }

    if trimmed.starts_with('@') {
        let split_at = trimmed.find(char::is_whitespace).unwrap_or(trimmed.len());
        let head = &trimmed[..split_at];
        if let Ok(role) = CrewRole::parse_role(head) {
            let body = trimmed[split_at..].trim();
            let prompt = if body.is_empty() {
                role.mention_tag().to_owned()
            } else {
                body.to_owned()
            };
            return Some(CrewChatRequest {
                prompt,
                explicit_target: Some(role),
            });
        }
    }

    Some(CrewChatRequest {
        prompt: trimmed.to_owned(),
        explicit_target: fallback_target,
    })
}

/// Returns matching [`CrewRole`] autocomplete candidates when `draft` begins with an unfinished
/// `@<prefix>` token (zero whitespace after `@`).
#[must_use]
pub fn match_mention_candidates(draft: &str) -> Vec<CrewRole> {
    let trimmed_start = draft.trim_start();
    let Some(raw_prefix) = trimmed_start.strip_prefix('@') else {
        return Vec::new();
    };
    if raw_prefix.chars().any(char::is_whitespace) {
        return Vec::new();
    }

    let needle = raw_prefix.to_ascii_lowercase();
    CrewRole::ALL
        .into_iter()
        .filter(|role| role.as_str().starts_with(&needle))
        .collect()
}

/// Scoped MCP tool activity pill attached to an active or completed Studio Crew role card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CrewToolBadge {
    pub tool_name: Arc<str>,
    pub status: Arc<str>,
}

/// Entry rendered in the Zone 4 Studio Crew conversation feed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChatEntry {
    UserPrompt {
        prompt: String,
        target: Option<CrewRole>,
    },
    CrewTurn {
        turn_id: TurnId,
        role: CrewRole,
        completed: bool,
        failed: bool,
        reused_warm: Option<bool>,
        routing_mode: Option<CrewRoutingMode>,
        message: String,
        thought: String,
        summary: Option<Arc<str>>,
        tool_activities: Vec<CrewToolBadge>,
    },
    CrewHandoff {
        turn_id: TurnId,
        from: CrewRole,
        targets: Arc<[CrewRole]>,
        parallel: bool,
        hop: u8,
    },
    CrewTurnSummary {
        turn_id: TurnId,
        mode: CrewRoutingMode,
        completed_roles: Arc<[CrewRole]>,
        has_pending_preview: bool,
    },
    ActionPill(ActionPill),
    QuickChoice {
        prompt: QuickChoicePrompt,
        selected_option_id: Option<Arc<str>>,
    },
    Diagnostic {
        message: String,
    },
}

/// Click payload emitted when the user selects an option chip on a [`QuickChoiceCard`](crate::QuickChoiceCard).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuickChoiceSelection {
    pub card_index: usize,
    pub role: CrewRole,
    pub turn_id: Option<TurnId>,
    pub option: QuickChoiceOption,
}

impl QuickChoiceSelection {
    /// Converts the selected Quick-Choice option into a typed non-blocking [`QuickChoiceReply`]
    /// payload for [`ProjectCommand::SelectQuickChoice`](isor_protocol::ProjectCommand::SelectQuickChoice).
    #[must_use]
    pub fn to_reply(&self) -> QuickChoiceReply {
        QuickChoiceReply {
            turn_id: self.turn_id,
            role: self.role,
            option_id: Arc::clone(&self.option.id),
            option_label: Arc::clone(&self.option.label),
        }
    }

    /// Converts the selected Quick-Choice option into a non-blocking [`CrewChatRequest`]
    /// routed back to the prompting [`CrewRole`].
    #[must_use]
    pub fn to_chat_request(&self) -> CrewChatRequest {
        CrewChatRequest {
            prompt: self.option.label.to_string(),
            explicit_target: Some(self.role),
        }
    }
}

/// Outcome of processing a [`KeyDownEvent`] inside [`ChatFeedState::handle_key_down`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChatInputKeyOutcome {
    Ignored,
    DraftChanged,
    AutocompleteMoved(CrewRole),
    AutocompleteAccepted(CrewRole),
    Submitted(CrewChatRequest),
}

/// Stateful conversation feed, ACP CLI harness selection, live streaming turn tracker, prompt draft,
/// `@bot` autocomplete cursor, and audition selection model for Zone 4 (`isor-chat-ui` & `isor-workspace`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChatFeedState {
    entries: Vec<ChatEntry>,
    draft: String,
    explicit_target: Option<CrewRole>,
    autocomplete_index: usize,
    autocomplete_dismissed: bool,
    active_audition_pill_id: Option<ActionPillId>,
    selected_harness: AcpHarnessKind,
    harness_menu_open: bool,
    active_turn_id: Option<TurnId>,
    last_cancelled_turn_id: Option<TurnId>,
    active_routing_mode: Option<CrewRoutingMode>,
    active_roles: Vec<CrewRole>,
}

impl ChatFeedState {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn entries(&self) -> &[ChatEntry] {
        &self.entries
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[must_use]
    pub fn draft(&self) -> &str {
        &self.draft
    }

    pub fn set_draft(&mut self, draft: impl Into<String>) {
        self.draft = draft.into();
        self.autocomplete_dismissed = false;
        self.clamp_autocomplete_index();
    }

    pub fn clear_draft(&mut self) {
        self.draft.clear();
        self.autocomplete_index = 0;
        self.autocomplete_dismissed = false;
    }

    pub fn push_draft_char(&mut self, ch: char) {
        self.draft.push(ch);
        self.autocomplete_dismissed = false;
        self.clamp_autocomplete_index();
    }

    pub fn push_draft_str(&mut self, text: &str) {
        self.draft.push_str(text);
        self.autocomplete_dismissed = false;
        self.clamp_autocomplete_index();
    }

    pub fn pop_draft_char(&mut self) -> Option<char> {
        let popped = self.draft.pop();
        self.autocomplete_dismissed = false;
        self.clamp_autocomplete_index();
        popped
    }

    #[must_use]
    pub const fn explicit_target(&self) -> Option<CrewRole> {
        self.explicit_target
    }

    pub fn set_explicit_target(&mut self, target: Option<CrewRole>) {
        self.explicit_target = target;
    }

    #[must_use]
    pub const fn active_audition_pill_id(&self) -> Option<ActionPillId> {
        self.active_audition_pill_id
    }

    pub fn set_active_audition_pill_id(&mut self, pill_id: Option<ActionPillId>) {
        self.active_audition_pill_id = pill_id;
    }

    #[must_use]
    pub const fn selected_harness(&self) -> AcpHarnessKind {
        self.selected_harness
    }

    /// Updates the active ACP CLI harness and closes the dropdown menu.
    pub fn set_selected_harness(&mut self, kind: AcpHarnessKind) {
        self.selected_harness = kind;
        self.harness_menu_open = false;
    }

    #[must_use]
    pub const fn is_harness_menu_open(&self) -> bool {
        self.harness_menu_open
    }

    pub fn set_harness_menu_open(&mut self, open: bool) {
        self.harness_menu_open = open;
    }

    /// Toggles the Zone 4 ACP CLI harness selector menu and returns its new open state.
    pub fn toggle_harness_menu(&mut self) -> bool {
        self.harness_menu_open = !self.harness_menu_open;
        self.harness_menu_open
    }

    #[must_use]
    pub const fn active_turn_id(&self) -> Option<TurnId> {
        self.active_turn_id
    }

    #[must_use]
    pub const fn has_active_turn(&self) -> bool {
        self.active_turn_id.is_some()
    }

    #[must_use]
    pub const fn active_routing_mode(&self) -> Option<CrewRoutingMode> {
        self.active_routing_mode
    }

    #[must_use]
    pub fn active_roles(&self) -> &[CrewRole] {
        &self.active_roles
    }

    /// Returns currently matching `@bot` autocomplete candidates for `self.draft`.
    #[must_use]
    pub fn mention_candidates(&self) -> Vec<CrewRole> {
        match_mention_candidates(&self.draft)
    }

    /// Returns `true` when the `@bot` autocomplete menu has at least one candidate and has not been
    /// dismissed via `Escape`.
    #[must_use]
    pub fn is_autocomplete_open(&self) -> bool {
        !self.autocomplete_dismissed && !self.mention_candidates().is_empty()
    }

    /// Dismisses the open `@bot` autocomplete popup without clearing `self.draft`.
    pub fn dismiss_autocomplete(&mut self) -> bool {
        if self.is_autocomplete_open() {
            self.autocomplete_dismissed = true;
            self.autocomplete_index = 0;
            true
        } else {
            false
        }
    }

    #[must_use]
    pub const fn autocomplete_index(&self) -> usize {
        self.autocomplete_index
    }

    /// Returns the highlighted [`CrewRole`] in the `@bot` autocomplete menu, if open.
    #[must_use]
    pub fn selected_autocomplete_role(&self) -> Option<CrewRole> {
        if !self.is_autocomplete_open() {
            return None;
        }
        let candidates = self.mention_candidates();
        if candidates.is_empty() {
            None
        } else {
            let idx = self.autocomplete_index.min(candidates.len() - 1);
            candidates.get(idx).copied()
        }
    }

    /// Moves the `@bot` autocomplete cursor by `delta` (`-1` for Up, `+1` for Down) with wrap-around.
    pub fn move_autocomplete_selection(&mut self, delta: isize) -> Option<CrewRole> {
        let candidates = self.mention_candidates();
        if candidates.is_empty() || self.autocomplete_dismissed {
            self.autocomplete_index = 0;
            return None;
        }
        let len = candidates.len() as isize;
        let current = (self.autocomplete_index.min(candidates.len() - 1)) as isize;
        let next = (current + delta).rem_euclid(len) as usize;
        self.autocomplete_index = next;
        candidates.get(next).copied()
    }

    /// Replaces the leading `@<partial>` token in `self.draft` with `"@<role> "`.
    pub fn apply_mention_role(&mut self, role: CrewRole) {
        self.draft = format!("{} ", role.mention_tag());
        self.autocomplete_index = 0;
        self.autocomplete_dismissed = false;
    }

    /// Accepts the currently highlighted `@bot` autocomplete candidate, updating `self.draft` to `"@<role> "`.
    pub fn accept_autocomplete(&mut self) -> Option<CrewRole> {
        let role = self.selected_autocomplete_role()?;
        self.apply_mention_role(role);
        Some(role)
    }

    /// Parses and clears `self.draft` without appending to `entries` (so callers can route through
    /// a unified `submit_chat_request` entrypoint).
    pub fn take_draft_request(&mut self) -> Option<CrewChatRequest> {
        let req = parse_crew_chat_request(&self.draft, self.explicit_target)?;
        self.clear_draft();
        Some(req)
    }

    pub fn record_user_prompt(&mut self, req: &CrewChatRequest) {
        self.harness_menu_open = false;
        if req.explicit_target.is_some() {
            self.active_routing_mode = Some(CrewRoutingMode::DirectBypass);
        }
        self.entries.push(ChatEntry::UserPrompt {
            prompt: req.prompt.clone(),
            target: req.explicit_target,
        });
    }

    pub fn record_turn_started(&mut self, turn_id: TurnId, role: CrewRole) {
        if self.last_cancelled_turn_id == Some(turn_id) {
            return;
        }
        self.active_turn_id = Some(turn_id);
        self.push_active_role(role);
        let _ = self.upsert_open_crew_turn_idx(turn_id, role);
    }

    pub fn record_turn_completed(&mut self, turn_id: TurnId) {
        for entry in self.entries.iter_mut().rev() {
            if let ChatEntry::CrewTurn {
                turn_id: id,
                completed,
                failed,
                ..
            } = entry
                && *id == turn_id
                && !*failed
            {
                *completed = true;
            }
        }
        if self.active_turn_id == Some(turn_id) {
            self.active_turn_id = None;
            self.active_roles.clear();
        }
    }

    /// Non-blockingly clears active turn indicators when the user cancels an in-flight turn.
    pub fn record_turn_cancelled(&mut self, turn_id: Option<TurnId>) {
        let resolved = turn_id.or(self.active_turn_id);
        if let Some(tid) = resolved {
            self.last_cancelled_turn_id = Some(tid);
            for entry in self.entries.iter_mut().rev() {
                if let ChatEntry::CrewTurn {
                    turn_id: id,
                    completed,
                    failed,
                    summary,
                    ..
                } = entry
                    && *id == tid
                    && !*completed
                    && !*failed
                {
                    *completed = true;
                    if summary.is_none() {
                        *summary = Some(Arc::from("Cancelled"));
                    }
                }
            }
            if self.active_turn_id == Some(tid) {
                self.active_turn_id = None;
                self.active_roles.clear();
            }
        } else {
            self.active_turn_id = None;
            self.active_roles.clear();
        }
    }

    /// Applies a fine-grained streaming [`CrewTurnEvent`], coalescing incremental
    /// [`CrewTurnEvent::RoleMessageChunk`] payloads onto the active `(turn_id, role)` card.
    pub fn apply_crew_turn_event(&mut self, event: CrewTurnEvent) {
        match event {
            CrewTurnEvent::TurnRouted {
                turn_id,
                mode,
                initial_role,
                harness,
            } => {
                if self.last_cancelled_turn_id == Some(turn_id) {
                    return;
                }
                self.selected_harness = harness;
                self.harness_menu_open = false;
                self.active_turn_id = Some(turn_id);
                self.active_routing_mode = Some(mode);
                self.active_roles.clear();
                self.push_active_role(initial_role);
                let idx = self.upsert_open_crew_turn_idx(turn_id, initial_role);
                if let Some(ChatEntry::CrewTurn { routing_mode, .. }) = self.entries.get_mut(idx) {
                    *routing_mode = Some(mode);
                }
            }
            CrewTurnEvent::RoleSpawned {
                turn_id,
                role,
                reused_warm,
            } => {
                if self.last_cancelled_turn_id == Some(turn_id) {
                    return;
                }
                if self.active_turn_id.is_none() || self.active_turn_id == Some(turn_id) {
                    self.active_turn_id = Some(turn_id);
                    self.push_active_role(role);
                }
                let idx = self.upsert_open_crew_turn_idx(turn_id, role);
                if let Some(ChatEntry::CrewTurn {
                    reused_warm: warm_slot,
                    ..
                }) = self.entries.get_mut(idx)
                {
                    *warm_slot = Some(reused_warm);
                }
            }
            CrewTurnEvent::RoleMessageChunk {
                turn_id,
                role,
                text,
                is_thought,
            } => {
                if self.last_cancelled_turn_id == Some(turn_id) {
                    return;
                }
                if self.active_turn_id.is_none() {
                    self.active_turn_id = Some(turn_id);
                    self.push_active_role(role);
                }
                let idx = self.upsert_open_crew_turn_idx(turn_id, role);
                if let Some(ChatEntry::CrewTurn {
                    message, thought, ..
                }) = self.entries.get_mut(idx)
                {
                    if is_thought {
                        thought.push_str(text.as_ref());
                    } else {
                        message.push_str(text.as_ref());
                    }
                }
            }
            CrewTurnEvent::RoleToolActivity {
                turn_id,
                role,
                tool_name,
                status,
            } => {
                if self.last_cancelled_turn_id == Some(turn_id) {
                    return;
                }
                let idx = self.upsert_open_crew_turn_idx(turn_id, role);
                if let Some(ChatEntry::CrewTurn {
                    tool_activities, ..
                }) = self.entries.get_mut(idx)
                {
                    if let Some(existing) = tool_activities
                        .iter_mut()
                        .rev()
                        .find(|badge| badge.tool_name == tool_name)
                    {
                        existing.status = status;
                    } else {
                        tool_activities.push(CrewToolBadge { tool_name, status });
                    }
                }
            }
            CrewTurnEvent::HandoffTriggered {
                turn_id,
                from,
                targets,
                parallel,
                hop,
            } => {
                if self.last_cancelled_turn_id == Some(turn_id) {
                    return;
                }
                if self.active_turn_id.is_none() || self.active_turn_id == Some(turn_id) {
                    self.active_turn_id = Some(turn_id);
                    self.remove_active_role(from);
                    for &target in targets.iter() {
                        self.push_active_role(target);
                    }
                }
                self.entries.push(ChatEntry::CrewHandoff {
                    turn_id,
                    from,
                    targets,
                    parallel,
                    hop,
                });
            }
            CrewTurnEvent::RoleCompleted {
                turn_id,
                role,
                summary,
            } => {
                if self.last_cancelled_turn_id == Some(turn_id) {
                    return;
                }
                if self.active_turn_id == Some(turn_id) {
                    self.remove_active_role(role);
                }
                let target_idx = self.resolve_or_upsert_crew_turn_idx(turn_id, role);

                if let Some(ChatEntry::CrewTurn {
                    completed,
                    summary: summary_slot,
                    ..
                }) = self.entries.get_mut(target_idx)
                {
                    *completed = true;
                    *summary_slot = Some(summary);
                }
            }
            CrewTurnEvent::QuickChoiceRequested(prompt) => {
                self.record_quick_choices(prompt);
            }
            CrewTurnEvent::TurnFinished {
                turn_id,
                mode,
                completed_roles,
                has_pending_preview,
            } => {
                if self.active_turn_id == Some(turn_id) {
                    self.active_turn_id = None;
                    self.active_roles.clear();
                }
                if self.last_cancelled_turn_id == Some(turn_id) {
                    return;
                }
                for entry in self.entries.iter_mut().rev() {
                    if let ChatEntry::CrewTurn {
                        turn_id: id,
                        completed,
                        failed,
                        ..
                    } = entry
                        && *id == turn_id
                        && !*failed
                    {
                        *completed = true;
                    }
                }
                self.active_routing_mode = Some(mode);
                self.entries.push(ChatEntry::CrewTurnSummary {
                    turn_id,
                    mode,
                    completed_roles,
                    has_pending_preview,
                });
            }
            CrewTurnEvent::TurnFailed {
                turn_id,
                role,
                message,
            } => {
                if self.active_turn_id == Some(turn_id) {
                    self.active_turn_id = None;
                    self.active_roles.clear();
                }
                if self.last_cancelled_turn_id == Some(turn_id) {
                    return;
                }
                if let Some(failed_role) = role {
                    let target_idx = self.resolve_or_upsert_crew_turn_idx(turn_id, failed_role);
                    if let Some(ChatEntry::CrewTurn {
                        completed,
                        failed,
                        summary,
                        ..
                    }) = self.entries.get_mut(target_idx)
                    {
                        *completed = false;
                        *failed = true;
                        *summary = Some(message);
                    }
                    for (entry_idx, entry) in self.entries.iter_mut().enumerate() {
                        if entry_idx != target_idx
                            && let ChatEntry::CrewTurn {
                                turn_id: id,
                                completed,
                                failed,
                                ..
                            } = entry
                            && *id == turn_id
                            && !*failed
                        {
                            *completed = true;
                        }
                    }
                } else {
                    for entry in self.entries.iter_mut().rev() {
                        if let ChatEntry::CrewTurn {
                            turn_id: id,
                            completed,
                            failed,
                            ..
                        } = entry
                            && *id == turn_id
                            && !*completed
                        {
                            *failed = true;
                        }
                    }
                    self.record_diagnostic(format!(
                        "Turn #{} failed: {}",
                        turn_id.as_u64(),
                        message
                    ));
                }
            }
        }
    }

    pub fn record_action_pill(&mut self, pill: ActionPill) {
        self.entries.push(ChatEntry::ActionPill(pill));
    }

    pub fn record_quick_choices(&mut self, prompt: QuickChoicePrompt) {
        if prompt.turn_id.is_some() && prompt.turn_id == self.last_cancelled_turn_id {
            return;
        }
        let already_recorded = self.entries.iter().rev().any(|entry| match entry {
            ChatEntry::QuickChoice {
                prompt: existing,
                selected_option_id,
            } => *existing == prompt && (prompt.turn_id.is_some() || selected_option_id.is_none()),
            _ => false,
        });
        if already_recorded {
            return;
        }
        self.entries.push(ChatEntry::QuickChoice {
            prompt,
            selected_option_id: None,
        });
    }

    pub fn record_diagnostic(&mut self, message: impl Into<String>) {
        self.entries.push(ChatEntry::Diagnostic {
            message: message.into(),
        });
    }

    /// Marks `option_id` selected on the `QuickChoice` card at `card_index` (or the latest matching
    /// `QuickChoice` card if `card_index` is out of bounds) and returns `true` if updated.
    pub fn mark_quick_choice_selected(&mut self, card_index: usize, option_id: &str) -> bool {
        if let Some(ChatEntry::QuickChoice {
            prompt,
            selected_option_id,
        }) = self.entries.get_mut(card_index)
            && let Some(matched) = prompt
                .options
                .iter()
                .find(|opt| opt.id.as_ref() == option_id)
        {
            *selected_option_id = Some(Arc::clone(&matched.id));
            return true;
        }

        for entry in self.entries.iter_mut().rev() {
            if let ChatEntry::QuickChoice {
                prompt,
                selected_option_id,
            } = entry
                && let Some(matched) = prompt
                    .options
                    .iter()
                    .find(|opt| opt.id.as_ref() == option_id)
            {
                *selected_option_id = Some(Arc::clone(&matched.id));
                return true;
            }
        }
        false
    }

    /// Processes a chat input [`KeyDownEvent`], handling `@bot` autocomplete navigation/completion,
    /// `Escape` popup dismissal, character editing, and `Enter` submission.
    pub fn handle_key_down(&mut self, event: &KeyDownEvent) -> ChatInputKeyOutcome {
        let mods = event.keystroke.modifiers;
        if mods.platform || mods.control || mods.alt {
            return ChatInputKeyOutcome::Ignored;
        }

        let key = event.keystroke.key.as_str();

        if self.is_autocomplete_open() {
            if key == "escape" {
                let _ = self.dismiss_autocomplete();
                return ChatInputKeyOutcome::DraftChanged;
            } else if key == "up" {
                if let Some(role) = self.move_autocomplete_selection(-1) {
                    return ChatInputKeyOutcome::AutocompleteMoved(role);
                }
            } else if key == "down" {
                if let Some(role) = self.move_autocomplete_selection(1) {
                    return ChatInputKeyOutcome::AutocompleteMoved(role);
                }
            } else if key == "tab" {
                if let Some(role) = self.accept_autocomplete() {
                    return ChatInputKeyOutcome::AutocompleteAccepted(role);
                }
            } else if key == "enter"
                && !self.is_exact_full_mention_token()
                && let Some(role) = self.accept_autocomplete()
            {
                return ChatInputKeyOutcome::AutocompleteAccepted(role);
            }
        }

        if key == "backspace" {
            return if self.pop_draft_char().is_some() {
                ChatInputKeyOutcome::DraftChanged
            } else {
                ChatInputKeyOutcome::Ignored
            };
        }
        if key == "enter" {
            return match self.take_draft_request() {
                Some(req) => ChatInputKeyOutcome::Submitted(req),
                None => ChatInputKeyOutcome::Ignored,
            };
        }
        if key == "space" {
            self.push_draft_char(' ');
            return ChatInputKeyOutcome::DraftChanged;
        }
        if key == "tab" || key == "up" || key == "down" || key == "left" || key == "right" {
            return ChatInputKeyOutcome::Ignored;
        }

        if let Some(ref ch) = event.keystroke.key_char {
            if !ch.chars().any(char::is_control) {
                self.push_draft_str(ch);
                return ChatInputKeyOutcome::DraftChanged;
            }
        } else if key.len() == 1 {
            let ch = if mods.shift {
                key.to_ascii_uppercase()
            } else {
                key.to_owned()
            };
            self.push_draft_str(&ch);
            return ChatInputKeyOutcome::DraftChanged;
        }

        ChatInputKeyOutcome::Ignored
    }

    fn push_active_role(&mut self, role: CrewRole) {
        if !self.active_roles.contains(&role) {
            self.active_roles.push(role);
        }
    }

    fn remove_active_role(&mut self, role: CrewRole) {
        self.active_roles.retain(|existing| *existing != role);
    }

    fn resolve_or_upsert_crew_turn_idx(&mut self, turn_id: TurnId, role: CrewRole) -> usize {
        self.entries
            .iter()
            .enumerate()
            .rev()
            .find_map(|(idx, entry)| match entry {
                ChatEntry::CrewTurn {
                    turn_id: id,
                    role: r,
                    completed: false,
                    failed: false,
                    ..
                } if *id == turn_id && *r == role => Some(idx),
                _ => None,
            })
            .or_else(|| {
                self.entries
                    .iter()
                    .enumerate()
                    .rev()
                    .find_map(|(idx, entry)| match entry {
                        ChatEntry::CrewTurn {
                            turn_id: id,
                            role: r,
                            ..
                        } if *id == turn_id && *r == role => Some(idx),
                        _ => None,
                    })
            })
            .unwrap_or_else(|| self.upsert_open_crew_turn_idx(turn_id, role))
    }

    fn upsert_open_crew_turn_idx(&mut self, turn_id: TurnId, role: CrewRole) -> usize {
        if let Some((idx, _)) = self.entries.iter().enumerate().rev().find(|(_, entry)| {
            matches!(
                entry,
                ChatEntry::CrewTurn {
                    turn_id: id,
                    role: r,
                    completed: false,
                    failed: false,
                    ..
                } if *id == turn_id && *r == role
            )
        }) {
            return idx;
        }

        self.entries.push(ChatEntry::CrewTurn {
            turn_id,
            role,
            completed: false,
            failed: false,
            reused_warm: None,
            routing_mode: None,
            message: String::new(),
            thought: String::new(),
            summary: None,
            tool_activities: Vec::new(),
        });
        self.entries.len() - 1
    }

    fn is_exact_full_mention_token(&self) -> bool {
        let trimmed = self.draft.trim();
        trimmed.starts_with('@')
            && !trimmed.chars().any(char::is_whitespace)
            && CrewRole::parse_role(trimmed).is_ok()
    }

    fn clamp_autocomplete_index(&mut self) {
        let count = self.mention_candidates().len();
        if count == 0 {
            self.autocomplete_index = 0;
        } else if self.autocomplete_index >= count {
            self.autocomplete_index = count - 1;
        }
    }
}
