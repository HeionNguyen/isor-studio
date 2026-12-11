//! Zone 4 Studio Crew chat dock, ACP harness selector, live turn stream, `@bot` autocomplete,
//! Quick-Choice chips, and Musical Diff A/B bar.

pub mod action_pill;
pub mod diff_bar;
pub mod dock;
pub mod quick_choice;
pub mod selectors;
pub mod state;

pub use action_pill::{ActionPillCard, format_action_pill_bar_range, format_action_pill_target};
pub use diff_bar::{
    MusicalDiffBar, format_diff_acoustic_metrics, format_masking_warning_badge,
    format_peak_warning_badge,
};
pub use dock::{
    AuditionSelection, CrewChatDock, CrewChatDockConfig, CrewChatDockView,
    DEFAULT_CREW_DOCK_WIDTH_PX, MAX_CREW_DOCK_WIDTH_PX, MIN_CREW_DOCK_WIDTH_PX,
};
pub use quick_choice::QuickChoiceCard;
pub use selectors::{
    AB_ACCEPT_BTN_SELECTOR, AB_ACOUSTIC_METRICS_SELECTOR, AB_MASKING_WARNING_BADGE_SELECTOR,
    AB_PEAK_WARNING_BADGE_SELECTOR, AB_REVERT_BTN_SELECTOR, AB_SLOT_A_BTN_SELECTOR,
    AB_SLOT_B_BTN_SELECTOR, AB_UNDO_LOCK_BADGE_SELECTOR, CREW_CANCEL_TURN_BTN_SELECTOR,
    CREW_CHAT_INPUT_SELECTOR, CREW_CHAT_SEND_SELECTOR, CREW_HARNESS_MENU_SELECTOR,
    CREW_HARNESS_SELECTOR, CREW_MENTION_AUTOCOMPLETE_SELECTOR, CREW_ROUTING_BADGE_SELECTOR,
    CREW_STREAM_FEED_SELECTOR, KEY_CONTEXT_CHAT_INPUT, STICKY_AB_BAR_SELECTOR,
    ZONE_4_CREW_DOCK_SELECTOR, action_pill_selector, crew_harness_option_selector,
    crew_role_chip_selector, mention_autocomplete_item_selector, quick_choice_card_selector,
    quick_choice_option_selector,
};
pub use state::{
    ChatEntry, ChatFeedState, ChatInputKeyOutcome, ChatUiError, CrewToolBadge,
    QuickChoiceSelection, crew_role_accent_color, crew_role_domain_hint, crew_role_tag,
    crew_role_title, format_completed_roles_chain, format_crew_handoff,
    format_routing_pipeline_hint, match_mention_candidates, parse_crew_chat_request,
};
