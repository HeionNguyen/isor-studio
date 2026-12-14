use gpui::{App, Global, KeyBinding, actions};

actions!(
    isor_workspace,
    [
        /// Toggles transport playback (`Space`, suppressed when `ChatInput` is focused).
        TogglePlay,
        /// Seeks transport playhead back to `1.1.000` / `SamplePos::ZERO` (`Home` / `Enter` outside `ChatInput`).
        ReturnToStart,
        /// Toggles or initializes the arrangement `LoopRange` (`L` when `!ChatInput && !ComputerKeyboard`).
        ToggleLoop,
        /// Arms or disarms Mac `Cmd+K` musical typing (`Cmd+K`).
        ToggleComputerKeyboard,
        /// Reverts the last committed session revision (`Cmd+Z`).
        Undo,
        /// Re-applies the last undone session revision (`Cmd+Shift+Z`).
        Redo,
        /// Collapses or expands Zone 3 Bottom Inspector Drawer (`Cmd+E`).
        ToggleBottomDrawer,
        /// Collapses or expands Zone 4 Right Studio Crew Dock and focuses chat when opening (`Cmd+J`).
        ToggleCrewDock,
        /// Ensures Zone 4 Studio Crew Dock is open and focuses the chat input (`Cmd+Shift+J`).
        FocusChat,
        /// Returns keyboard focus from chat input back to the timeline shell (`Escape`).
        BlurChat,
        /// Toggles A/B comparison slot (`Option+Tab`).
        ToggleAbPreview,
        /// Accepts pending AI preview branch (`Cmd+Enter`).
        AcceptPreviewAction,
        /// Reverts pending AI preview branch (`Escape` when not typing in chat).
        RevertPreviewAction,
        /// Opens or toggles the offline Audio / Stems / MIDI Export modal dialog (`Cmd+Shift+E`).
        OpenExportDialog,
        /// Closes the offline Export modal dialog (`Escape` when open).
        CloseExportDialog,
        /// Toggles the collapsible Local Sample Browser & Folder Manager panel (`Cmd+B`).
        ToggleSampleBrowser,
        /// Closes the Local Sample Browser panel (`Escape` when open and not typing in chat).
        CloseSampleBrowser,
    ]
);

/// Key context tag attached to the root [`crate::IsorWorkspace`] element.
pub const KEY_CONTEXT_WORKSPACE: &str = "IsorWorkspace";

/// Key context flag added when `snapshot.has_pending_preview` is `true`.
pub const KEY_CONTEXT_PENDING_PREVIEW: &str = "HasPendingPreview";

/// Key context tag attached to the Zone 4 Studio Crew chat input field.
pub use isor_chat_ui::KEY_CONTEXT_CHAT_INPUT;

/// Key context flag added when `Cmd+K` Mac musical typing is armed.
pub const KEY_CONTEXT_COMPUTER_KEYBOARD: &str = "ComputerKeyboard";

/// Key context flag added when the modal `ExportDialog` overlay is open.
pub const KEY_CONTEXT_EXPORT_DIALOG: &str = "ExportDialogOpen";

/// Key context flag added when the Local Sample Browser & Folder Manager panel is open.
pub const KEY_CONTEXT_SAMPLE_BROWSER: &str = "SampleBrowserOpen";

/// Key context tag attached to text input fields inside the Sample Browser panel.
pub const KEY_CONTEXT_SAMPLE_BROWSER_INPUT: &str = "SampleBrowserInput";

struct WorkspaceKeybindingsInstalled;

impl Global for WorkspaceKeybindingsInstalled {}

/// Registers canonical macOS `isor-studio` keybindings once per [`App`] instance.
pub fn register_workspace_keybindings(cx: &mut App) {
    if cx.has_global::<WorkspaceKeybindingsInstalled>() {
        return;
    }
    cx.set_global(WorkspaceKeybindingsInstalled);
    cx.bind_keys([
        KeyBinding::new(
            "space",
            TogglePlay,
            Some("IsorWorkspace && !ChatInput && !SampleBrowserInput"),
        ),
        KeyBinding::new(
            "home",
            ReturnToStart,
            Some("IsorWorkspace && !ChatInput && !SampleBrowserInput"),
        ),
        KeyBinding::new(
            "enter",
            ReturnToStart,
            Some("IsorWorkspace && !ChatInput && !SampleBrowserInput"),
        ),
        KeyBinding::new(
            "l",
            ToggleLoop,
            Some("IsorWorkspace && !ChatInput && !SampleBrowserInput && !ComputerKeyboard"),
        ),
        KeyBinding::new("cmd-k", ToggleComputerKeyboard, Some("IsorWorkspace")),
        KeyBinding::new("cmd-z", Undo, Some("IsorWorkspace")),
        KeyBinding::new("cmd-shift-z", Redo, Some("IsorWorkspace")),
        KeyBinding::new("cmd-e", ToggleBottomDrawer, Some("IsorWorkspace")),
        KeyBinding::new("cmd-shift-e", OpenExportDialog, Some("IsorWorkspace")),
        KeyBinding::new("cmd-b", ToggleSampleBrowser, Some("IsorWorkspace")),
        KeyBinding::new("cmd-j", ToggleCrewDock, Some("IsorWorkspace")),
        KeyBinding::new("cmd-shift-j", FocusChat, Some("IsorWorkspace")),
        KeyBinding::new("alt-tab", ToggleAbPreview, Some("IsorWorkspace")),
        KeyBinding::new(
            "cmd-enter",
            AcceptPreviewAction,
            Some("IsorWorkspace && HasPendingPreview"),
        ),
        KeyBinding::new(
            "escape",
            CloseExportDialog,
            Some("IsorWorkspace && ExportDialogOpen && !ChatInput"),
        ),
        KeyBinding::new(
            "escape",
            CloseSampleBrowser,
            Some("IsorWorkspace && SampleBrowserOpen && !ExportDialogOpen && !ChatInput"),
        ),
        KeyBinding::new(
            "escape",
            RevertPreviewAction,
            Some(
                "IsorWorkspace && HasPendingPreview && !ChatInput && !ExportDialogOpen && !SampleBrowserOpen",
            ),
        ),
        KeyBinding::new("escape", BlurChat, Some("ChatInput")),
    ]);
}
