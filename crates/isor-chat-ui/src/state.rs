use std::sync::Arc;

use gpui::{KeyDownEvent, Rgba};
use isor_protocol::{
    ActionPill, ActionPillId, CrewChatRequest, CrewRole, QuickChoiceOption, QuickChoicePrompt,
    TurnId,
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

/// Stateful conversation feed, prompt draft, `@bot` autocomplete cursor, and audition selection
/// model for Zone 4 (`isor-chat-ui` & `isor-workspace`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChatFeedState {
    entries: Vec<ChatEntry>,
    draft: String,
    explicit_target: Option<CrewRole>,
    autocomplete_index: usize,
    active_audition_pill_id: Option<ActionPillId>,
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
        self.clamp_autocomplete_index();
    }

    pub fn clear_draft(&mut self) {
        self.draft.clear();
        self.autocomplete_index = 0;
    }

    pub fn push_draft_char(&mut self, ch: char) {
        self.draft.push(ch);
        self.clamp_autocomplete_index();
    }

    pub fn push_draft_str(&mut self, text: &str) {
        self.draft.push_str(text);
        self.clamp_autocomplete_index();
    }

    pub fn pop_draft_char(&mut self) -> Option<char> {
        let popped = self.draft.pop();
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

    /// Returns currently matching `@bot` autocomplete candidates for `self.draft`.
    #[must_use]
    pub fn mention_candidates(&self) -> Vec<CrewRole> {
        match_mention_candidates(&self.draft)
    }

    /// Returns `true` when the `@bot` autocomplete menu has at least one candidate.
    #[must_use]
    pub fn is_autocomplete_open(&self) -> bool {
        !self.mention_candidates().is_empty()
    }

    #[must_use]
    pub const fn autocomplete_index(&self) -> usize {
        self.autocomplete_index
    }

    /// Returns the highlighted [`CrewRole`] in the `@bot` autocomplete menu, if open.
    #[must_use]
    pub fn selected_autocomplete_role(&self) -> Option<CrewRole> {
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
        if candidates.is_empty() {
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
        self.entries.push(ChatEntry::UserPrompt {
            prompt: req.prompt.clone(),
            target: req.explicit_target,
        });
    }

    pub fn record_turn_started(&mut self, turn_id: TurnId, role: CrewRole) {
        self.entries.push(ChatEntry::CrewTurn {
            turn_id,
            role,
            completed: false,
        });
    }

    pub fn record_turn_completed(&mut self, turn_id: TurnId) {
        if let Some(ChatEntry::CrewTurn { completed, .. }) = self.entries.iter_mut().rev().find(
            |entry| matches!(entry, ChatEntry::CrewTurn { turn_id: id, .. } if *id == turn_id),
        ) {
            *completed = true;
        }
    }

    pub fn record_action_pill(&mut self, pill: ActionPill) {
        self.entries.push(ChatEntry::ActionPill(pill));
    }

    pub fn record_quick_choices(&mut self, prompt: QuickChoicePrompt) {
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
    /// character editing, and `Enter` submission.
    pub fn handle_key_down(&mut self, event: &KeyDownEvent) -> ChatInputKeyOutcome {
        let mods = event.keystroke.modifiers;
        if mods.platform || mods.control || mods.alt {
            return ChatInputKeyOutcome::Ignored;
        }

        let key = event.keystroke.key.as_str();

        if self.is_autocomplete_open() {
            if key == "up" {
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
