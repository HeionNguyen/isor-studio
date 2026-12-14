//! Single-window 4-zone GPUI workspace shell, macOS keybindings, and background executor bridges.

use async_channel as _;

pub mod actions;
pub mod backend_bridge;
pub mod computer_midi;
pub mod export_dialog;
pub mod sample_browser;
pub mod shell;
pub mod state;
pub mod transport_bar;

pub use actions::{
    AcceptPreviewAction, BlurChat, CloseExportDialog, CloseSampleBrowser, FocusChat,
    KEY_CONTEXT_CHAT_INPUT, KEY_CONTEXT_COMPUTER_KEYBOARD, KEY_CONTEXT_EXPORT_DIALOG,
    KEY_CONTEXT_PENDING_PREVIEW, KEY_CONTEXT_SAMPLE_BROWSER, KEY_CONTEXT_SAMPLE_BROWSER_INPUT,
    KEY_CONTEXT_WORKSPACE, OpenExportDialog, Redo, ReturnToStart, RevertPreviewAction,
    ToggleAbPreview, ToggleBottomDrawer, ToggleComputerKeyboard, ToggleCrewDock, ToggleLoop,
    TogglePlay, ToggleSampleBrowser, Undo, register_workspace_keybindings,
};
pub use backend_bridge::{DEFAULT_COMMAND_QUEUE_CAPACITY, ErasedStudioBackend};
pub use computer_midi::{
    ComputerMidiController, ComputerMidiKeyOutcome, DEFAULT_BASE_MIDI,
    DEFAULT_COMPUTER_MIDI_VELOCITY, MAX_BASE_MIDI, MIN_BASE_MIDI, QWERTY_CHROMATIC_KEYS,
    VELOCITY_STEP, lookup_chromatic_key,
};
pub use export_dialog::{
    EXPORT_CANCEL_BTN_SELECTOR, EXPORT_CLOSE_BTN_SELECTOR, EXPORT_DIALOG_SELECTOR,
    EXPORT_FMT_FLAC_24_SELECTOR, EXPORT_FMT_MIDI_1_SELECTOR, EXPORT_FMT_STEMS_WAV_SELECTOR,
    EXPORT_FMT_WAV_24_SELECTOR, EXPORT_FMT_WAV_32_SELECTOR, EXPORT_PATH_READOUT_SELECTOR,
    EXPORT_PROGRESS_BAR_SELECTOR, EXPORT_PROGRESS_STAGE_SELECTOR, EXPORT_SAMPLE_RATE_PRESETS,
    EXPORT_SR_44100_SELECTOR, EXPORT_SR_48000_SELECTOR, EXPORT_SR_96000_SELECTOR,
    EXPORT_START_BTN_SELECTOR, EXPORT_STEMS_BIT_DEPTH_SELECTOR, EXPORT_STEMS_MASTER_BUS_SELECTOR,
    ExportDialogState, TOP_EXPORT_BTN_SELECTOR, default_export_output_path, job_stage_label,
    job_status_label, sanitize_export_stem,
};
pub use isor_chat_ui::{
    AB_ACCEPT_BTN_SELECTOR, AB_ACOUSTIC_METRICS_SELECTOR, AB_MASKING_WARNING_BADGE_SELECTOR,
    AB_PEAK_WARNING_BADGE_SELECTOR, AB_REVERT_BTN_SELECTOR, AB_SLOT_A_BTN_SELECTOR,
    AB_SLOT_B_BTN_SELECTOR, AB_UNDO_LOCK_BADGE_SELECTOR, CREW_CANCEL_TURN_BTN_SELECTOR,
    CREW_CHAT_INPUT_SELECTOR, CREW_CHAT_SEND_SELECTOR, CREW_HARNESS_MENU_SELECTOR,
    CREW_HARNESS_SELECTOR, CREW_MENTION_AUTOCOMPLETE_SELECTOR, CREW_ROUTING_BADGE_SELECTOR,
    CREW_STREAM_FEED_SELECTOR, STICKY_AB_BAR_SELECTOR, ZONE_4_CREW_DOCK_SELECTOR,
    action_pill_selector, crew_harness_option_selector, crew_role_chip_selector,
    format_diff_acoustic_metrics, format_masking_warning_badge, format_peak_warning_badge,
    mention_autocomplete_item_selector, quick_choice_card_selector, quick_choice_option_selector,
};
pub use sample_browser::{
    MAX_SELECTOR_SAMPLE_FOLDERS, MAX_SELECTOR_SAMPLE_RESULTS,
    SAMPLE_BROWSER_ADD_FOLDER_BTN_SELECTOR, SAMPLE_BROWSER_ASSIGN_BTN_SELECTORS,
    SAMPLE_BROWSER_AUDITION_BTN_SELECTORS, SAMPLE_BROWSER_BRIGHTNESS_BADGE_SELECTORS,
    SAMPLE_BROWSER_CANCEL_RESCAN_BTN_SELECTOR, SAMPLE_BROWSER_CAT_BASS_SELECTOR,
    SAMPLE_BROWSER_CAT_CLAP_SELECTOR, SAMPLE_BROWSER_CAT_FX_SELECTOR,
    SAMPLE_BROWSER_CAT_HIHAT_SELECTOR, SAMPLE_BROWSER_CAT_KEYS_SELECTOR,
    SAMPLE_BROWSER_CAT_KICK_SELECTOR, SAMPLE_BROWSER_CAT_LOOP_SELECTOR,
    SAMPLE_BROWSER_CAT_OTHER_SELECTOR, SAMPLE_BROWSER_CAT_SNARE_SELECTOR,
    SAMPLE_BROWSER_CATEGORY_ALL_SELECTOR, SAMPLE_BROWSER_CLOSE_BTN_SELECTOR,
    SAMPLE_BROWSER_DRAG_HANDLE_SELECTORS, SAMPLE_BROWSER_FOLDER_INPUT_SELECTOR,
    SAMPLE_BROWSER_FOLDER_ROW_SELECTORS, SAMPLE_BROWSER_PROGRESS_BAR_SELECTOR,
    SAMPLE_BROWSER_REMOVE_FOLDER_SELECTORS, SAMPLE_BROWSER_RESCAN_BTN_SELECTOR,
    SAMPLE_BROWSER_RESULT_ROW_SELECTORS, SAMPLE_BROWSER_ROOT_SELECTOR,
    SAMPLE_BROWSER_SEARCH_INPUT_SELECTOR, SAMPLE_BROWSER_STATUS_SELECTOR,
    SAMPLE_BROWSER_STOP_AUDITION_BTN_SELECTOR, SAMPLE_BROWSER_TARGET_PAD_NEXT_SELECTOR,
    SAMPLE_BROWSER_TARGET_PAD_PREV_SELECTOR, SAMPLE_BROWSER_TARGET_PAD_READOUT_SELECTOR,
    SAMPLE_BROWSER_WIDTH_PX, SampleBrowserState, SampleTextInputOutcome, TOP_SAMPLES_BTN_SELECTOR,
    format_sample_bpm, format_sample_brightness_badge, format_sample_lufs, format_target_pad_label,
    handle_text_input_key_down, sample_browser_assign_btn_selector,
    sample_browser_audition_btn_selector, sample_browser_brightness_badge_selector,
    sample_browser_category_selector, sample_browser_drag_handle_selector,
    sample_browser_folder_row_selector, sample_browser_remove_folder_selector,
    sample_browser_result_row_selector,
};
pub use shell::{
    DEFAULT_WORKSPACE_WINDOW_HEIGHT_PX, DEFAULT_WORKSPACE_WINDOW_WIDTH_PX, IsorWorkspace,
    open_workspace_window,
};
pub use state::{
    BOTTOM_DRAWER_HEIGHT_PX, CREW_DOCK_WIDTH_PX, ChatEntry, ChatFeedState, CrewToolBadge,
    DEFAULT_MACRO_LABELS, DEFAULT_PIXELS_PER_BAR, InspectorTab, MAX_PIXELS_PER_BAR,
    MIN_PIXELS_PER_BAR, MIN_TIMELINE_BARS, QuickChoiceSelection, TOP_BAR_HEIGHT_PX,
    TRACK_HEADER_WIDTH_PX, WorkspaceError, WorkspaceLayoutConfig, compute_timeline_bar_span,
    crew_role_tag, format_completed_roles_chain, format_crew_handoff, format_playhead_clocks,
    format_routing_pipeline_hint, match_mention_candidates, parse_crew_chat_request,
    scale_mode_label,
};
pub use transport_bar::{
    DEFAULT_MIDI_WAKE_FRAMES, DualPlayheadClockElement, MidiInLedElement, RtCpuReadoutElement,
    SCALE_MODE_CYCLE, TIME_SIGNATURE_PRESETS, Zone1TelemetryPaintState, clamp_transport_bpm,
    cycle_scale_mode, cycle_scale_root, cycle_time_signature, format_rt_cpu_percent,
    step_transport_bpm,
};
