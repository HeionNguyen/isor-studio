//! Single-window 4-zone GPUI workspace shell, macOS keybindings, and background executor bridges.

use async_channel as _;
use isor_chat_ui as _;
use isor_mixer_ui as _;
use isor_timeline_ui as _;

pub mod actions;
pub mod backend_bridge;
pub mod shell;
pub mod state;

pub use actions::{
    AcceptPreviewAction, BlurChat, FocusChat, KEY_CONTEXT_CHAT_INPUT, KEY_CONTEXT_PENDING_PREVIEW,
    KEY_CONTEXT_WORKSPACE, Redo, RevertPreviewAction, ToggleAbPreview, ToggleBottomDrawer,
    ToggleCrewDock, TogglePlay, Undo, register_workspace_keybindings,
};
pub use backend_bridge::{DEFAULT_COMMAND_QUEUE_CAPACITY, ErasedStudioBackend};
pub use shell::IsorWorkspace;
pub use state::{
    BOTTOM_DRAWER_HEIGHT_PX, CREW_DOCK_WIDTH_PX, ChatEntry, DEFAULT_MACRO_LABELS,
    DEFAULT_PIXELS_PER_BAR, InspectorTab, MIN_TIMELINE_BARS, TOP_BAR_HEIGHT_PX,
    TRACK_HEADER_WIDTH_PX, WorkspaceError, WorkspaceLayoutConfig, compute_timeline_bar_span,
    crew_role_tag, format_playhead_clocks, parse_crew_chat_request, scale_mode_label,
};
