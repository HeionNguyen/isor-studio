//! Single-window 4-zone GPUI workspace shell, macOS keybindings, and background executor bridges.

use async_channel as _;
use isor_chat_ui as _;

pub mod actions;
pub mod backend_bridge;
pub mod computer_midi;
pub mod shell;
pub mod state;
pub mod transport_bar;

pub use actions::{
    AcceptPreviewAction, BlurChat, FocusChat, KEY_CONTEXT_CHAT_INPUT,
    KEY_CONTEXT_COMPUTER_KEYBOARD, KEY_CONTEXT_PENDING_PREVIEW, KEY_CONTEXT_WORKSPACE, Redo,
    ReturnToStart, RevertPreviewAction, ToggleAbPreview, ToggleBottomDrawer,
    ToggleComputerKeyboard, ToggleCrewDock, ToggleLoop, TogglePlay, Undo,
    register_workspace_keybindings,
};
pub use backend_bridge::{DEFAULT_COMMAND_QUEUE_CAPACITY, ErasedStudioBackend};
pub use computer_midi::{
    ComputerMidiController, ComputerMidiKeyOutcome, DEFAULT_BASE_MIDI,
    DEFAULT_COMPUTER_MIDI_VELOCITY, MAX_BASE_MIDI, MIN_BASE_MIDI, QWERTY_CHROMATIC_KEYS,
    VELOCITY_STEP, lookup_chromatic_key,
};
pub use shell::{
    DEFAULT_WORKSPACE_WINDOW_HEIGHT_PX, DEFAULT_WORKSPACE_WINDOW_WIDTH_PX, IsorWorkspace,
    open_workspace_window,
};
pub use state::{
    BOTTOM_DRAWER_HEIGHT_PX, CREW_DOCK_WIDTH_PX, ChatEntry, DEFAULT_MACRO_LABELS,
    DEFAULT_PIXELS_PER_BAR, InspectorTab, MIN_TIMELINE_BARS, TOP_BAR_HEIGHT_PX,
    TRACK_HEADER_WIDTH_PX, WorkspaceError, WorkspaceLayoutConfig, compute_timeline_bar_span,
    crew_role_tag, format_playhead_clocks, parse_crew_chat_request, scale_mode_label,
};
pub use transport_bar::{
    DEFAULT_MIDI_WAKE_FRAMES, DualPlayheadClockElement, MidiInLedElement, RtCpuReadoutElement,
    SCALE_MODE_CYCLE, TIME_SIGNATURE_PRESETS, Zone1TelemetryPaintState, clamp_transport_bpm,
    cycle_scale_mode, cycle_scale_root, cycle_time_signature, format_rt_cpu_percent,
    step_transport_bpm,
};
