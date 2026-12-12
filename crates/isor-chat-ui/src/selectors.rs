use isor_protocol::{AcpHarnessKind, ActionPillId, CrewRole, QuickChoiceOption};

/// Root debug selector for Zone 4 Right Studio Crew & Musical Diff Dock.
pub const ZONE_4_CREW_DOCK_SELECTOR: &str = "zone-4-crew-dock";

/// Key context tag attached to the Zone 4 Studio Crew chat input field.
pub const KEY_CONTEXT_CHAT_INPUT: &str = "ChatInput";

/// Debug selector for the sticky Musical Diff A/B comparison bar.
pub const STICKY_AB_BAR_SELECTOR: &str = "sticky-ab-bar";

/// Debug selector for the `A: Original` comparison slot button.
pub const AB_SLOT_A_BTN_SELECTOR: &str = "ab-slot-a-btn";

/// Debug selector for the `B: Preview *` comparison slot button.
pub const AB_SLOT_B_BTN_SELECTOR: &str = "ab-slot-b-btn";

/// Debug selector for the `Revert` preview button.
pub const AB_REVERT_BTN_SELECTOR: &str = "ab-revert-btn";

/// Debug selector for the `Accept` preview button.
pub const AB_ACCEPT_BTN_SELECTOR: &str = "ab-accept-btn";

/// Debug selector for the acoustic metrics readout (`LUFS / dBTP / Clips`) on the diff bar.
pub const AB_ACOUSTIC_METRICS_SELECTOR: &str = "ab-acoustic-metrics";

/// Debug selector mounted only when `MusicalDiffBarState::has_peak_warning` is `true`.
pub const AB_PEAK_WARNING_BADGE_SELECTOR: &str = "ab-peak-warning-badge";

/// Debug selector mounted only when `MusicalDiffBarState::has_low_end_masking_warning` is `true`.
pub const AB_MASKING_WARNING_BADGE_SELECTOR: &str = "ab-masking-warning-badge";

/// Debug selector mounted when `MusicalDiffBarState::undo_redo_locked` is `true`.
pub const AB_UNDO_LOCK_BADGE_SELECTOR: &str = "ab-undo-lock-badge";

/// Debug selector for the Zone 4 Studio Crew chat prompt input box.
pub const CREW_CHAT_INPUT_SELECTOR: &str = "crew-chat-input";

/// Debug selector for the Zone 4 Studio Crew chat `Send` button.
pub const CREW_CHAT_SEND_SELECTOR: &str = "crew-chat-send";

/// Debug selector mounted only when the `@bot` mention autocomplete popup is open.
pub const CREW_MENTION_AUTOCOMPLETE_SELECTOR: &str = "crew-mention-autocomplete";

/// Debug selector for the Zone 4 ACP CLI Harness dropdown trigger button.
pub const CREW_HARNESS_SELECTOR: &str = "crew-harness-selector";

/// Debug selector mounted only when the Zone 4 ACP CLI Harness dropdown menu is open.
pub const CREW_HARNESS_MENU_SELECTOR: &str = "crew-harness-menu";

/// Debug selector for the Zone 4 live streaming Studio Crew turn feed container.
pub const CREW_STREAM_FEED_SELECTOR: &str = "crew-stream-feed";

/// Debug selector mounted when an active Studio Crew turn can be cancelled non-blockingly.
pub const CREW_CANCEL_TURN_BTN_SELECTOR: &str = "crew-cancel-turn-btn";

/// Debug selector mounted when a live Studio Crew routing mode badge is displayed.
pub const CREW_ROUTING_BADGE_SELECTOR: &str = "crew-routing-badge";

/// Deterministic debug selector for each ACP CLI harness option inside [`CREW_HARNESS_MENU_SELECTOR`].
#[must_use]
pub const fn crew_harness_option_selector(kind: AcpHarnessKind) -> &'static str {
    match kind {
        AcpHarnessKind::AgyAcp => "crew-harness-opt-agy",
        AcpHarnessKind::Codex => "crew-harness-opt-codex",
        AcpHarnessKind::ClaudeCode => "crew-harness-opt-claude",
    }
}

/// Deterministic debug selector for the 5 role routing pills (`Auto` + 4 crew roles).
#[must_use]
pub const fn crew_role_chip_selector(target: Option<CrewRole>) -> &'static str {
    match target {
        None => "crew-role-auto",
        Some(CrewRole::Producer) => "crew-role-producer",
        Some(CrewRole::Composer) => "crew-role-composer",
        Some(CrewRole::Sound) => "crew-role-sound",
        Some(CrewRole::Mixer) => "crew-role-mixer",
    }
}

/// Deterministic debug selector for each row inside the `@bot` autocomplete menu.
#[must_use]
pub const fn mention_autocomplete_item_selector(role: CrewRole) -> &'static str {
    match role {
        CrewRole::Producer => "crew-autocomplete-producer",
        CrewRole::Composer => "crew-autocomplete-composer",
        CrewRole::Sound => "crew-autocomplete-sound",
        CrewRole::Mixer => "crew-autocomplete-mixer",
    }
}

/// Deterministic debug selector for an interactive [`ActionPillId`] card (`"action-pill-<id>"`).
#[must_use]
pub fn action_pill_selector(id: ActionPillId) -> String {
    id.debug_selector()
}

/// Deterministic debug selector for a [`QuickChoiceCard`](crate::QuickChoiceCard) container.
#[must_use]
pub fn quick_choice_card_selector(card_index: usize) -> String {
    format!("quick-choice-card-{card_index}")
}

/// Deterministic debug selector for a clickable [`QuickChoiceOption`] chip (`"quick-choice-option-<id>"`).
#[must_use]
pub fn quick_choice_option_selector(option: &QuickChoiceOption) -> String {
    option.debug_selector()
}
