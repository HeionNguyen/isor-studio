use std::path::PathBuf;

use gpui::prelude::*;
use gpui::{
    AnyElement, Bounds, ClickEvent, Context, CursorStyle, KeyDownEvent, MouseButton, Render,
    SharedString, Window, canvas, div, fill, point, px, size,
};
use isor_protocol::{
    CatalogIndexStatus, DEFAULT_CATALOG_QUERY_LIMIT, DEFAULT_DRUM_PAD_LABELS,
    DRUM_PAD_BASE_MIDI_NOTE, DRUM_PAD_COUNT, JobId, SampleAuditionState, SampleCatalogQuery,
    SampleCatalogState, SampleCategory, SampleDragPayload, SampleMatch, SampleSearchResponse,
    SpectralBrightness,
};
use isor_ui_kit::{StudioButton, StudioButtonSize, StudioButtonVariant, StudioTheme};

use crate::actions::KEY_CONTEXT_SAMPLE_BROWSER_INPUT;
use crate::shell::IsorWorkspace;

/// Default width of the collapsible Sample Browser & Folder Manager drawer in logical pixels.
pub const SAMPLE_BROWSER_WIDTH_PX: f32 = 340.0;

/// Maximum number of configured sample folders with dedicated static debug selectors.
pub const MAX_SELECTOR_SAMPLE_FOLDERS: usize = 16;

/// Maximum number of search result rows with dedicated static debug selectors.
pub const MAX_SELECTOR_SAMPLE_RESULTS: usize = 32;

/// Stable debug selectors for the Zone 1 `[Samples]` button and Sample Browser panel.
pub const TOP_SAMPLES_BTN_SELECTOR: &str = "top-samples-btn";
pub const SAMPLE_BROWSER_ROOT_SELECTOR: &str = "sample-browser-panel";
pub const SAMPLE_BROWSER_CLOSE_BTN_SELECTOR: &str = "sample-browser-close-btn";
pub const SAMPLE_BROWSER_SEARCH_INPUT_SELECTOR: &str = "sample-browser-search-input";
pub const SAMPLE_BROWSER_FOLDER_INPUT_SELECTOR: &str = "sample-browser-folder-input";
pub const SAMPLE_BROWSER_ADD_FOLDER_BTN_SELECTOR: &str = "sample-browser-add-folder-btn";
pub const SAMPLE_BROWSER_RESCAN_BTN_SELECTOR: &str = "sample-browser-rescan-btn";
pub const SAMPLE_BROWSER_CANCEL_RESCAN_BTN_SELECTOR: &str = "sample-browser-cancel-rescan-btn";
pub const SAMPLE_BROWSER_STOP_AUDITION_BTN_SELECTOR: &str = "sample-browser-stop-audition-btn";
pub const SAMPLE_BROWSER_STATUS_SELECTOR: &str = "sample-browser-status";
pub const SAMPLE_BROWSER_PROGRESS_BAR_SELECTOR: &str = "sample-browser-progress-bar";
pub const SAMPLE_BROWSER_CATEGORY_ALL_SELECTOR: &str = "sample-browser-cat-all";
pub const SAMPLE_BROWSER_TARGET_PAD_PREV_SELECTOR: &str = "sample-browser-target-pad-prev";
pub const SAMPLE_BROWSER_TARGET_PAD_NEXT_SELECTOR: &str = "sample-browser-target-pad-next";
pub const SAMPLE_BROWSER_TARGET_PAD_READOUT_SELECTOR: &str = "sample-browser-target-pad-readout";

/// Static debug selectors for each [`SampleCategory`] filter pill.
pub const SAMPLE_BROWSER_CAT_KICK_SELECTOR: &str = "sample-browser-cat-kick";
pub const SAMPLE_BROWSER_CAT_SNARE_SELECTOR: &str = "sample-browser-cat-snare";
pub const SAMPLE_BROWSER_CAT_HIHAT_SELECTOR: &str = "sample-browser-cat-hihat";
pub const SAMPLE_BROWSER_CAT_CLAP_SELECTOR: &str = "sample-browser-cat-clap";
pub const SAMPLE_BROWSER_CAT_BASS_SELECTOR: &str = "sample-browser-cat-bass";
pub const SAMPLE_BROWSER_CAT_KEYS_SELECTOR: &str = "sample-browser-cat-keys";
pub const SAMPLE_BROWSER_CAT_LOOP_SELECTOR: &str = "sample-browser-cat-loop";
pub const SAMPLE_BROWSER_CAT_FX_SELECTOR: &str = "sample-browser-cat-fx";
pub const SAMPLE_BROWSER_CAT_OTHER_SELECTOR: &str = "sample-browser-cat-other";

/// Returns the deterministic static debug selector for a [`SampleCategory`] filter pill.
#[must_use]
pub const fn sample_browser_category_selector(category: SampleCategory) -> &'static str {
    match category {
        SampleCategory::Kick => SAMPLE_BROWSER_CAT_KICK_SELECTOR,
        SampleCategory::Snare => SAMPLE_BROWSER_CAT_SNARE_SELECTOR,
        SampleCategory::HiHat => SAMPLE_BROWSER_CAT_HIHAT_SELECTOR,
        SampleCategory::Clap => SAMPLE_BROWSER_CAT_CLAP_SELECTOR,
        SampleCategory::Bass => SAMPLE_BROWSER_CAT_BASS_SELECTOR,
        SampleCategory::Keys => SAMPLE_BROWSER_CAT_KEYS_SELECTOR,
        SampleCategory::Loop => SAMPLE_BROWSER_CAT_LOOP_SELECTOR,
        SampleCategory::Fx => SAMPLE_BROWSER_CAT_FX_SELECTOR,
        SampleCategory::Other => SAMPLE_BROWSER_CAT_OTHER_SELECTOR,
    }
}

pub const SAMPLE_BROWSER_FOLDER_ROW_SELECTORS: [&str; MAX_SELECTOR_SAMPLE_FOLDERS] = [
    "sample-browser-folder-0",
    "sample-browser-folder-1",
    "sample-browser-folder-2",
    "sample-browser-folder-3",
    "sample-browser-folder-4",
    "sample-browser-folder-5",
    "sample-browser-folder-6",
    "sample-browser-folder-7",
    "sample-browser-folder-8",
    "sample-browser-folder-9",
    "sample-browser-folder-10",
    "sample-browser-folder-11",
    "sample-browser-folder-12",
    "sample-browser-folder-13",
    "sample-browser-folder-14",
    "sample-browser-folder-15",
];

pub const SAMPLE_BROWSER_REMOVE_FOLDER_SELECTORS: [&str; MAX_SELECTOR_SAMPLE_FOLDERS] = [
    "sample-browser-remove-folder-0",
    "sample-browser-remove-folder-1",
    "sample-browser-remove-folder-2",
    "sample-browser-remove-folder-3",
    "sample-browser-remove-folder-4",
    "sample-browser-remove-folder-5",
    "sample-browser-remove-folder-6",
    "sample-browser-remove-folder-7",
    "sample-browser-remove-folder-8",
    "sample-browser-remove-folder-9",
    "sample-browser-remove-folder-10",
    "sample-browser-remove-folder-11",
    "sample-browser-remove-folder-12",
    "sample-browser-remove-folder-13",
    "sample-browser-remove-folder-14",
    "sample-browser-remove-folder-15",
];

pub const SAMPLE_BROWSER_RESULT_ROW_SELECTORS: [&str; MAX_SELECTOR_SAMPLE_RESULTS] = [
    "sample-browser-result-0",
    "sample-browser-result-1",
    "sample-browser-result-2",
    "sample-browser-result-3",
    "sample-browser-result-4",
    "sample-browser-result-5",
    "sample-browser-result-6",
    "sample-browser-result-7",
    "sample-browser-result-8",
    "sample-browser-result-9",
    "sample-browser-result-10",
    "sample-browser-result-11",
    "sample-browser-result-12",
    "sample-browser-result-13",
    "sample-browser-result-14",
    "sample-browser-result-15",
    "sample-browser-result-16",
    "sample-browser-result-17",
    "sample-browser-result-18",
    "sample-browser-result-19",
    "sample-browser-result-20",
    "sample-browser-result-21",
    "sample-browser-result-22",
    "sample-browser-result-23",
    "sample-browser-result-24",
    "sample-browser-result-25",
    "sample-browser-result-26",
    "sample-browser-result-27",
    "sample-browser-result-28",
    "sample-browser-result-29",
    "sample-browser-result-30",
    "sample-browser-result-31",
];

pub const SAMPLE_BROWSER_DRAG_HANDLE_SELECTORS: [&str; MAX_SELECTOR_SAMPLE_RESULTS] = [
    "sample-browser-drag-0",
    "sample-browser-drag-1",
    "sample-browser-drag-2",
    "sample-browser-drag-3",
    "sample-browser-drag-4",
    "sample-browser-drag-5",
    "sample-browser-drag-6",
    "sample-browser-drag-7",
    "sample-browser-drag-8",
    "sample-browser-drag-9",
    "sample-browser-drag-10",
    "sample-browser-drag-11",
    "sample-browser-drag-12",
    "sample-browser-drag-13",
    "sample-browser-drag-14",
    "sample-browser-drag-15",
    "sample-browser-drag-16",
    "sample-browser-drag-17",
    "sample-browser-drag-18",
    "sample-browser-drag-19",
    "sample-browser-drag-20",
    "sample-browser-drag-21",
    "sample-browser-drag-22",
    "sample-browser-drag-23",
    "sample-browser-drag-24",
    "sample-browser-drag-25",
    "sample-browser-drag-26",
    "sample-browser-drag-27",
    "sample-browser-drag-28",
    "sample-browser-drag-29",
    "sample-browser-drag-30",
    "sample-browser-drag-31",
];

pub const SAMPLE_BROWSER_AUDITION_BTN_SELECTORS: [&str; MAX_SELECTOR_SAMPLE_RESULTS] = [
    "sample-browser-audition-0",
    "sample-browser-audition-1",
    "sample-browser-audition-2",
    "sample-browser-audition-3",
    "sample-browser-audition-4",
    "sample-browser-audition-5",
    "sample-browser-audition-6",
    "sample-browser-audition-7",
    "sample-browser-audition-8",
    "sample-browser-audition-9",
    "sample-browser-audition-10",
    "sample-browser-audition-11",
    "sample-browser-audition-12",
    "sample-browser-audition-13",
    "sample-browser-audition-14",
    "sample-browser-audition-15",
    "sample-browser-audition-16",
    "sample-browser-audition-17",
    "sample-browser-audition-18",
    "sample-browser-audition-19",
    "sample-browser-audition-20",
    "sample-browser-audition-21",
    "sample-browser-audition-22",
    "sample-browser-audition-23",
    "sample-browser-audition-24",
    "sample-browser-audition-25",
    "sample-browser-audition-26",
    "sample-browser-audition-27",
    "sample-browser-audition-28",
    "sample-browser-audition-29",
    "sample-browser-audition-30",
    "sample-browser-audition-31",
];

pub const SAMPLE_BROWSER_ASSIGN_BTN_SELECTORS: [&str; MAX_SELECTOR_SAMPLE_RESULTS] = [
    "sample-browser-assign-0",
    "sample-browser-assign-1",
    "sample-browser-assign-2",
    "sample-browser-assign-3",
    "sample-browser-assign-4",
    "sample-browser-assign-5",
    "sample-browser-assign-6",
    "sample-browser-assign-7",
    "sample-browser-assign-8",
    "sample-browser-assign-9",
    "sample-browser-assign-10",
    "sample-browser-assign-11",
    "sample-browser-assign-12",
    "sample-browser-assign-13",
    "sample-browser-assign-14",
    "sample-browser-assign-15",
    "sample-browser-assign-16",
    "sample-browser-assign-17",
    "sample-browser-assign-18",
    "sample-browser-assign-19",
    "sample-browser-assign-20",
    "sample-browser-assign-21",
    "sample-browser-assign-22",
    "sample-browser-assign-23",
    "sample-browser-assign-24",
    "sample-browser-assign-25",
    "sample-browser-assign-26",
    "sample-browser-assign-27",
    "sample-browser-assign-28",
    "sample-browser-assign-29",
    "sample-browser-assign-30",
    "sample-browser-assign-31",
];

pub const SAMPLE_BROWSER_BRIGHTNESS_BADGE_SELECTORS: [&str; MAX_SELECTOR_SAMPLE_RESULTS] = [
    "sample-browser-brightness-0",
    "sample-browser-brightness-1",
    "sample-browser-brightness-2",
    "sample-browser-brightness-3",
    "sample-browser-brightness-4",
    "sample-browser-brightness-5",
    "sample-browser-brightness-6",
    "sample-browser-brightness-7",
    "sample-browser-brightness-8",
    "sample-browser-brightness-9",
    "sample-browser-brightness-10",
    "sample-browser-brightness-11",
    "sample-browser-brightness-12",
    "sample-browser-brightness-13",
    "sample-browser-brightness-14",
    "sample-browser-brightness-15",
    "sample-browser-brightness-16",
    "sample-browser-brightness-17",
    "sample-browser-brightness-18",
    "sample-browser-brightness-19",
    "sample-browser-brightness-20",
    "sample-browser-brightness-21",
    "sample-browser-brightness-22",
    "sample-browser-brightness-23",
    "sample-browser-brightness-24",
    "sample-browser-brightness-25",
    "sample-browser-brightness-26",
    "sample-browser-brightness-27",
    "sample-browser-brightness-28",
    "sample-browser-brightness-29",
    "sample-browser-brightness-30",
    "sample-browser-brightness-31",
];

/// Returns the static debug selector for configured folder row `idx` (`0..16`).
#[must_use]
pub const fn sample_browser_folder_row_selector(idx: usize) -> Option<&'static str> {
    if idx < MAX_SELECTOR_SAMPLE_FOLDERS {
        Some(SAMPLE_BROWSER_FOLDER_ROW_SELECTORS[idx])
    } else {
        None
    }
}

/// Returns the static debug selector for the remove-folder button at index `idx` (`0..16`).
#[must_use]
pub const fn sample_browser_remove_folder_selector(idx: usize) -> Option<&'static str> {
    if idx < MAX_SELECTOR_SAMPLE_FOLDERS {
        Some(SAMPLE_BROWSER_REMOVE_FOLDER_SELECTORS[idx])
    } else {
        None
    }
}

/// Returns the static debug selector for sample search result row `idx` (`0..32`).
#[must_use]
pub const fn sample_browser_result_row_selector(idx: usize) -> Option<&'static str> {
    if idx < MAX_SELECTOR_SAMPLE_RESULTS {
        Some(SAMPLE_BROWSER_RESULT_ROW_SELECTORS[idx])
    } else {
        None
    }
}

/// Returns the static debug selector for sample result `idx`'s drag handle (`0..32`).
#[must_use]
pub const fn sample_browser_drag_handle_selector(idx: usize) -> Option<&'static str> {
    if idx < MAX_SELECTOR_SAMPLE_RESULTS {
        Some(SAMPLE_BROWSER_DRAG_HANDLE_SELECTORS[idx])
    } else {
        None
    }
}

/// Returns the static debug selector for sample result `idx`'s Audition/Stop button (`0..32`).
#[must_use]
pub const fn sample_browser_audition_btn_selector(idx: usize) -> Option<&'static str> {
    if idx < MAX_SELECTOR_SAMPLE_RESULTS {
        Some(SAMPLE_BROWSER_AUDITION_BTN_SELECTORS[idx])
    } else {
        None
    }
}

/// Returns the static debug selector for sample result `idx`'s quick-assign pad button (`0..32`).
#[must_use]
pub const fn sample_browser_assign_btn_selector(idx: usize) -> Option<&'static str> {
    if idx < MAX_SELECTOR_SAMPLE_RESULTS {
        Some(SAMPLE_BROWSER_ASSIGN_BTN_SELECTORS[idx])
    } else {
        None
    }
}

/// Returns the static debug selector for sample result `idx`'s spectral brightness badge (`0..32`).
#[must_use]
pub const fn sample_browser_brightness_badge_selector(idx: usize) -> Option<&'static str> {
    if idx < MAX_SELECTOR_SAMPLE_RESULTS {
        Some(SAMPLE_BROWSER_BRIGHTNESS_BADGE_SELECTORS[idx])
    } else {
        None
    }
}

/// Formats an optional finite sample BPM into a compact badge string (e.g. `120 BPM`).
#[must_use]
pub fn format_sample_bpm(bpm: Option<f64>) -> Option<String> {
    let v = bpm.filter(|b| b.is_finite() && *b > 0.0)?;
    if v.fract().abs() < 0.05 {
        Some(format!("{v:.0} BPM"))
    } else {
        Some(format!("{v:.1} BPM"))
    }
}

/// Formats an optional finite integrated loudness into a compact badge string (e.g. `-8.4 LUFS`).
#[must_use]
pub fn format_sample_lufs(lufs: Option<f32>) -> Option<String> {
    let v = lufs.filter(|l| l.is_finite())?;
    Some(format!("{v:.1} LUFS"))
}

/// Formats a [`SampleMatch`]'s spectral brightness badge (`Bright` / `Warm` / `Dark`).
#[must_use]
pub fn format_sample_brightness_badge(sample: &SampleMatch) -> Option<&'static str> {
    sample.spectral_brightness().map(SpectralBrightness::label)
}

/// Formats the active quick-assign target `IsorDrum` pad label (`Pad 01 · Kick (C2)`).
#[must_use]
pub fn format_target_pad_label(pad_index: u8) -> String {
    const NOTE_NAMES: [&str; 12] = [
        "C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B",
    ];
    let idx = usize::from(pad_index).min(DRUM_PAD_COUNT.saturating_sub(1));
    let midi = DRUM_PAD_BASE_MIDI_NOTE.saturating_add(idx as u8);
    let note_name = NOTE_NAMES[usize::from(midi % 12)];
    let octave = i32::from(midi / 12) - 1;
    let default_name = DEFAULT_DRUM_PAD_LABELS[idx];
    format!("Pad {:02} · {default_name} ({note_name}{octave})", idx + 1)
}

/// Result of handling a [`KeyDownEvent`] inside a Sample Browser single-line text input.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SampleTextInputOutcome {
    Ignored,
    Changed,
    Submitted,
}

/// Processes basic single-line text input key events for Sample Browser search and folder fields.
pub fn handle_text_input_key_down(
    buffer: &mut String,
    event: &KeyDownEvent,
) -> SampleTextInputOutcome {
    let mods = event.keystroke.modifiers;
    if mods.platform || mods.control || mods.alt {
        return SampleTextInputOutcome::Ignored;
    }

    let key = event.keystroke.key.as_str();
    if key == "backspace" {
        return if buffer.pop().is_some() {
            SampleTextInputOutcome::Changed
        } else {
            SampleTextInputOutcome::Ignored
        };
    }
    if key == "enter" {
        return SampleTextInputOutcome::Submitted;
    }
    if key == "space" {
        buffer.push(' ');
        return SampleTextInputOutcome::Changed;
    }
    if matches!(key, "escape" | "tab" | "up" | "down" | "left" | "right") {
        return SampleTextInputOutcome::Ignored;
    }

    if let Some(ref ch) = event.keystroke.key_char {
        if !ch.chars().any(char::is_control) {
            buffer.push_str(ch);
            return SampleTextInputOutcome::Changed;
        }
    } else if key.len() == 1 {
        if mods.shift {
            buffer.push_str(&key.to_ascii_uppercase());
        } else {
            buffer.push_str(key);
        }
        return SampleTextInputOutcome::Changed;
    }

    SampleTextInputOutcome::Ignored
}

/// Stateful UI model driving the Local Sample Folder Manager & Semantic Sample Browser panel.
#[derive(Clone, Debug, PartialEq)]
pub struct SampleBrowserState {
    pub is_open: bool,
    pub search_query: String,
    pub selected_category: Option<SampleCategory>,
    pub folder_input_draft: String,
    pub target_drum_pad: u8,
    pub catalog: SampleCatalogState,
    pub results: Vec<SampleMatch>,
    pub last_elapsed_us: Option<u64>,
    pub audition: SampleAuditionState,
    pub active_rescan_job_id: Option<JobId>,
    optimistic_rescan_unacked: bool,
    pub has_queried_once: bool,
}

impl Default for SampleBrowserState {
    fn default() -> Self {
        Self::new()
    }
}

impl SampleBrowserState {
    #[must_use]
    pub fn new() -> Self {
        Self {
            is_open: false,
            search_query: String::new(),
            selected_category: None,
            folder_input_draft: String::new(),
            target_drum_pad: 0,
            catalog: SampleCatalogState::default(),
            results: Vec::new(),
            last_elapsed_us: None,
            audition: SampleAuditionState::stopped(),
            active_rescan_job_id: None,
            optimistic_rescan_unacked: false,
            has_queried_once: false,
        }
    }

    /// Builds a validated [`SampleCatalogQuery`] from the current search input and category filter.
    #[must_use]
    pub fn build_query(&self) -> SampleCatalogQuery {
        SampleCatalogQuery::new(
            self.search_query.clone(),
            self.selected_category,
            None,
            None,
            DEFAULT_CATALOG_QUERY_LIMIT,
        )
        .unwrap_or_default()
    }

    /// Returns `true` while a background sample catalog scan is active.
    #[must_use]
    pub fn is_scanning(&self) -> bool {
        self.catalog.status.is_scanning || self.active_rescan_job_id.is_some()
    }

    /// Marks a background rescan job as active until `SampleCatalogUpdated` reports completion.
    pub fn mark_rescan_started(&mut self, job_id: JobId) {
        self.active_rescan_job_id = Some(job_id);
        self.optimistic_rescan_unacked = true;
        self.catalog.status.is_scanning = true;
        self.catalog.status.active_job_id = Some(job_id);
        self.catalog.status.last_error = None;
    }

    /// Transitions an active rescan job to failed when background dispatch returns an error.
    pub fn mark_rescan_failed(&mut self, job_id: JobId, error_message: &str) -> bool {
        if self.active_rescan_job_id != Some(job_id) {
            return false;
        }
        self.active_rescan_job_id = None;
        self.optimistic_rescan_unacked = false;
        self.catalog.status.is_scanning = false;
        self.catalog.status.active_job_id = None;
        let trimmed = error_message.trim();
        let message = if trimmed.is_empty() {
            "Sample catalog rescan failed"
        } else {
            trimmed
        };
        self.catalog.status.last_error = Some(std::sync::Arc::from(message));
        true
    }

    /// Applies an authoritative [`SampleCatalogState`] snapshot from `BackendEvent::SampleCatalogUpdated`.
    pub fn apply_catalog_state(&mut self, state: SampleCatalogState) {
        if state.status.is_scanning {
            if state.status.active_job_id.is_some() {
                self.active_rescan_job_id = state.status.active_job_id;
                self.optimistic_rescan_unacked = false;
            } else if !self.optimistic_rescan_unacked {
                self.active_rescan_job_id = None;
            }
        } else {
            self.active_rescan_job_id = None;
            self.optimistic_rescan_unacked = false;
        }
        self.catalog = state;
    }

    /// Applies ranked search matches from `BackendEvent::SampleSearchResults` when the response
    /// still matches the active search query and category filter.
    ///
    /// Returns `true` if the response matched and updated state, or `false` if dropped as stale.
    pub fn apply_search_results(&mut self, response: SampleSearchResponse) -> bool {
        if response.query != self.build_query() {
            return false;
        }
        self.results = response.matches;
        self.last_elapsed_us = Some(response.elapsed_us);
        self.has_queried_once = true;
        true
    }

    /// Applies current audition monitor status from `BackendEvent::SampleAuditionStateChanged`.
    pub fn apply_audition_state(&mut self, state: SampleAuditionState) {
        self.audition = state;
    }

    /// Returns `true` if `sample` is currently auditioning on the monitor channel.
    #[must_use]
    pub fn is_sample_auditioning(&self, sample: &SampleMatch) -> bool {
        if !self.audition.is_playing {
            return false;
        }
        if self.audition.sample_id.as_deref() == Some(sample.sample_id.as_str()) {
            return true;
        }
        self.audition
            .path
            .as_ref()
            .is_some_and(|path| path == &PathBuf::from(&sample.path))
    }

    /// Sets the target `IsorDrum` quick-assign pad index (`0..16`).
    pub fn set_target_drum_pad(&mut self, pad_index: u8) -> bool {
        if usize::from(pad_index) < DRUM_PAD_COUNT {
            self.target_drum_pad = pad_index;
            true
        } else {
            false
        }
    }

    /// Steps the target `IsorDrum` quick-assign pad index cyclically across `0..16`.
    pub fn step_target_drum_pad(&mut self, delta: i8) {
        let count = DRUM_PAD_COUNT as i16;
        let next = (i16::from(self.target_drum_pad) + i16::from(delta)).rem_euclid(count);
        self.target_drum_pad = next as u8;
    }

    /// Computes normalized progress bar fraction in `0.0..=1.0` for [`CatalogIndexStatus`].
    #[must_use]
    pub fn progress_fraction(&self) -> f32 {
        let status: &CatalogIndexStatus = &self.catalog.status;
        if status.is_scanning {
            status.fraction().clamp(0.0, 1.0)
        } else if status.indexed_samples > 0 || status.scanned_files > 0 {
            1.0
        } else {
            0.0
        }
    }

    /// Formats the compact folder/indexing/search status summary line.
    #[must_use]
    pub fn formatted_status_readout(&self) -> String {
        let status = &self.catalog.status;
        if status.is_scanning {
            let pct = (status.fraction().clamp(0.0, 1.0) * 100.0).round() as u32;
            if status.error_count > 0 {
                format!(
                    "Scanning {}/{} ({pct}%) · {} indexed · {} err",
                    status.scanned_files,
                    status.total_files,
                    status.indexed_samples,
                    status.error_count
                )
            } else {
                format!(
                    "Scanning {}/{} ({pct}%) · {} indexed",
                    status.scanned_files, status.total_files, status.indexed_samples
                )
            }
        } else if let Some(ref err) = status.last_error {
            format!("Index error: {err}")
        } else {
            let folder_count = self.catalog.folders.len();
            let indexed = status.indexed_samples;
            let matches = self.results.len();
            if let Some(elapsed_us) = self.last_elapsed_us {
                let elapsed_ms = (elapsed_us as f64) / 1_000.0;
                format!(
                    "{folder_count} folder(s) · {indexed} indexed · {matches} match(es) ({elapsed_ms:.1} ms)"
                )
            } else {
                format!("{folder_count} folder(s) · {indexed} indexed · {matches} match(es)")
            }
        }
    }
}

/// Compact floating drag preview rendered while dragging a [`SampleDragPayload`] onto an `IsorDrum` pad.
struct SampleDragPreview {
    label: SharedString,
    category: Option<SampleCategory>,
}

impl Render for SampleDragPreview {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = StudioTheme::global_or_default(cx);
        let mut pill = div()
            .px(px(8.0))
            .py(px(4.0))
            .rounded(px(4.0))
            .bg(theme.panel_active)
            .border_1()
            .border_color(theme.accent_primary)
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .text_size(px(11.0))
            .text_color(theme.text_primary)
            .child(self.label.clone());

        if let Some(cat) = self.category {
            pill = pill.child(
                div()
                    .px(px(4.0))
                    .rounded(px(3.0))
                    .bg(theme.accent_primary)
                    .text_size(px(9.0))
                    .text_color(theme.text_on_accent)
                    .child(cat.display_label()),
            );
        }

        pill
    }
}

/// Renders the collapsible Dark Metal Local Sample Folder Manager & Semantic Sample Browser panel.
#[allow(clippy::too_many_lines)]
pub(crate) fn render_sample_browser_panel(
    ws: &IsorWorkspace,
    theme: &StudioTheme,
    window: &Window,
    cx: &mut Context<IsorWorkspace>,
) -> AnyElement {
    let state = &ws.sample_browser;
    let is_scanning = state.is_scanning();
    let search_focused = ws.sample_search_focus.is_focused(window);
    let folder_focused = ws.sample_folder_focus.is_focused(window);
    let selected_drum_track_name = ws.selected_drum_track_id().and_then(|tid| {
        ws.snapshot
            .tracks
            .iter()
            .find(|t| t.id == tid)
            .map(|t| t.name.clone())
    });
    let can_quick_assign = selected_drum_track_name.is_some();
    let target_pad = state.target_drum_pad;

    let progress_fraction = state.progress_fraction();
    let progress_color = if state.catalog.status.last_error.is_some() {
        theme.accent_danger
    } else if is_scanning {
        theme.accent_primary
    } else {
        theme.accent_play
    };

    let progress_bar = canvas(
        move |bounds, _, _| bounds,
        move |bounds, _, window, cx| {
            let theme = StudioTheme::global_or_default(cx);
            let ox = f32::from(bounds.origin.x);
            let oy = f32::from(bounds.origin.y);
            let w = f32::from(bounds.size.width);
            let h = f32::from(bounds.size.height);
            if w <= 0.0 || h <= 0.0 {
                return;
            }
            window.paint_quad(fill(bounds, theme.meter_trough));
            let fill_w = (w * progress_fraction).clamp(0.0, w);
            if fill_w > 0.5 {
                window.paint_quad(fill(
                    Bounds::new(point(px(ox), px(oy)), size(px(fill_w), px(h))),
                    progress_color,
                ));
            }
        },
    )
    .w_full()
    .h(px(6.0));

    // --- Header Bar ---
    let header = div()
        .h(px(34.0))
        .w_full()
        .px(px(10.0))
        .flex_shrink_0()
        .bg(theme.surface_chrome)
        .border_b_1()
        .border_color(theme.border_subtle)
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(6.0))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(theme.text_primary)
                        .child("Sample Browser"),
                )
                .child(
                    div()
                        .text_size(px(9.5))
                        .text_color(theme.text_muted)
                        .child("Cmd+B"),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .child(
                    StudioButton::new(SAMPLE_BROWSER_STOP_AUDITION_BTN_SELECTOR, "Stop")
                        .size(StudioButtonSize::Compact)
                        .variant(if state.audition.is_playing {
                            StudioButtonVariant::Danger
                        } else {
                            StudioButtonVariant::Ghost
                        })
                        .active(state.audition.is_playing)
                        .disabled(!state.audition.is_playing)
                        .debug_selector(SAMPLE_BROWSER_STOP_AUDITION_BTN_SELECTOR)
                        .on_click(cx.listener(|ws, _: &ClickEvent, _, cx| {
                            ws.stop_sample_audition(cx);
                        })),
                )
                .child(
                    StudioButton::new(SAMPLE_BROWSER_CLOSE_BTN_SELECTOR, "x")
                        .size(StudioButtonSize::Compact)
                        .variant(StudioButtonVariant::Ghost)
                        .debug_selector(SAMPLE_BROWSER_CLOSE_BTN_SELECTOR)
                        .on_click(cx.listener(|ws, _: &ClickEvent, window, cx| {
                            ws.close_sample_browser_with_window(window, cx);
                        })),
                ),
        );

    // --- Folder Manager Section ---
    let mut folder_header_actions = div().flex().flex_row().items_center().gap(px(4.0));
    if is_scanning && state.active_rescan_job_id.is_some() {
        folder_header_actions = folder_header_actions.child(
            StudioButton::new(SAMPLE_BROWSER_CANCEL_RESCAN_BTN_SELECTOR, "Cancel")
                .size(StudioButtonSize::Compact)
                .variant(StudioButtonVariant::Danger)
                .debug_selector(SAMPLE_BROWSER_CANCEL_RESCAN_BTN_SELECTOR)
                .on_click(cx.listener(|ws, _: &ClickEvent, _, cx| {
                    let _ = ws.cancel_sample_rescan(cx);
                })),
        );
    }
    folder_header_actions = folder_header_actions.child(
        StudioButton::new(
            SAMPLE_BROWSER_RESCAN_BTN_SELECTOR,
            if is_scanning { "Scanning..." } else { "Rescan" },
        )
        .size(StudioButtonSize::Compact)
        .variant(StudioButtonVariant::Primary)
        .disabled(is_scanning)
        .debug_selector(SAMPLE_BROWSER_RESCAN_BTN_SELECTOR)
        .on_click(cx.listener(|ws, _: &ClickEvent, _, cx| {
            let _ = ws.rescan_sample_catalog(cx);
        })),
    );

    let folder_input_text = if state.folder_input_draft.is_empty() {
        SharedString::from("/path/to/samples...")
    } else {
        SharedString::from(state.folder_input_draft.clone())
    };
    let folder_input_box = div()
        .id(SAMPLE_BROWSER_FOLDER_INPUT_SELECTOR)
        .debug_selector(|| SAMPLE_BROWSER_FOLDER_INPUT_SELECTOR.to_owned())
        .key_context(KEY_CONTEXT_SAMPLE_BROWSER_INPUT)
        .track_focus(&ws.sample_folder_focus)
        .flex_1()
        .min_w_0()
        .h(px(24.0))
        .px(px(6.0))
        .rounded(px(4.0))
        .bg(theme.surface_input)
        .border_1()
        .border_color(if folder_focused {
            theme.border_focus
        } else {
            theme.border_subtle
        })
        .flex()
        .items_center()
        .overflow_hidden()
        .cursor(CursorStyle::IBeam)
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(IsorWorkspace::on_sample_folder_mouse_down),
        )
        .on_key_down(cx.listener(IsorWorkspace::on_sample_folder_key_down))
        .child(
            div()
                .w_full()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_size(px(10.5))
                .text_color(if state.folder_input_draft.is_empty() {
                    theme.text_muted
                } else {
                    theme.text_primary
                })
                .child(folder_input_text),
        );

    let add_folder_row = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .child(folder_input_box)
        .child(
            StudioButton::new(SAMPLE_BROWSER_ADD_FOLDER_BTN_SELECTOR, "+ Folder")
                .size(StudioButtonSize::Compact)
                .disabled(state.folder_input_draft.trim().is_empty())
                .debug_selector(SAMPLE_BROWSER_ADD_FOLDER_BTN_SELECTOR)
                .on_click(cx.listener(|ws, _: &ClickEvent, _, cx| {
                    let _ = ws.submit_sample_folder_draft(cx);
                })),
        );

    let mut folder_list = div()
        .id("sample-browser-folder-list")
        .max_h(px(88.0))
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(3.0));

    if state.catalog.folders.is_empty() {
        folder_list = folder_list.child(
            div()
                .px(px(6.0))
                .py(px(4.0))
                .rounded(px(3.0))
                .bg(theme.panel_secondary)
                .text_size(px(10.0))
                .text_color(theme.text_muted)
                .child("No local sample folders added."),
        );
    } else {
        for (idx, folder) in state.catalog.folders.iter().enumerate() {
            let folder_id = folder.folder_id.clone();
            let path_display = SharedString::from(folder.path.display().to_string());
            let count_badge = SharedString::from(format!("{}", folder.indexed_count));

            let mut remove_btn = StudioButton::new(
                SharedString::from(format!("sample-browser-remove-folder-btn-{idx}")),
                "x",
            )
            .size(StudioButtonSize::Compact)
            .variant(StudioButtonVariant::Ghost)
            .on_click(cx.listener(move |ws, _: &ClickEvent, _, cx| {
                let _ = ws.remove_sample_folder(folder_id.clone(), cx);
            }));
            if let Some(sel) = sample_browser_remove_folder_selector(idx) {
                remove_btn = remove_btn.debug_selector(sel);
            }

            let mut row = div()
                .id(SharedString::from(format!(
                    "sample-browser-folder-row-{idx}"
                )))
                .px(px(6.0))
                .py(px(3.0))
                .rounded(px(3.0))
                .bg(theme.panel_secondary)
                .border_1()
                .border_color(theme.border_subtle)
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(4.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_size(px(10.0))
                        .text_color(theme.text_primary)
                        .child(path_display),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .px(px(4.0))
                        .rounded(px(2.0))
                        .bg(theme.surface_input)
                        .text_size(px(9.0))
                        .text_color(theme.text_secondary)
                        .child(count_badge),
                )
                .child(remove_btn);

            if let Some(sel) = sample_browser_folder_row_selector(idx) {
                row = row.debug_selector(move || sel.to_owned());
            }

            folder_list = folder_list.child(row);
        }
    }

    let folder_manager_section = div()
        .p(px(8.0))
        .flex_shrink_0()
        .border_b_1()
        .border_color(theme.border_subtle)
        .flex()
        .flex_col()
        .gap(px(6.0))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(theme.text_secondary)
                        .child("Sample Folders"),
                )
                .child(folder_header_actions),
        )
        .child(add_folder_row)
        .child(folder_list)
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(3.0))
                .child(
                    div()
                        .id(SAMPLE_BROWSER_STATUS_SELECTOR)
                        .debug_selector(|| SAMPLE_BROWSER_STATUS_SELECTOR.to_owned())
                        .text_size(px(9.5))
                        .text_color(if state.catalog.status.last_error.is_some() {
                            theme.accent_danger
                        } else {
                            theme.text_secondary
                        })
                        .child(SharedString::from(state.formatted_status_readout())),
                )
                .child(
                    div()
                        .id(SAMPLE_BROWSER_PROGRESS_BAR_SELECTOR)
                        .debug_selector(|| SAMPLE_BROWSER_PROGRESS_BAR_SELECTOR.to_owned())
                        .w_full()
                        .rounded(px(2.0))
                        .border_1()
                        .border_color(theme.border_subtle)
                        .overflow_hidden()
                        .child(progress_bar),
                ),
        );

    // --- Search Input, Category Filter Pills & Quick-Assign Pad Target ---
    let search_text = if state.search_query.is_empty() {
        SharedString::from("Search FTS5 (kick, warm, 120bpm)...")
    } else {
        SharedString::from(state.search_query.clone())
    };
    let search_input_box = div()
        .id(SAMPLE_BROWSER_SEARCH_INPUT_SELECTOR)
        .debug_selector(|| SAMPLE_BROWSER_SEARCH_INPUT_SELECTOR.to_owned())
        .key_context(KEY_CONTEXT_SAMPLE_BROWSER_INPUT)
        .track_focus(&ws.sample_search_focus)
        .w_full()
        .h(px(26.0))
        .px(px(8.0))
        .rounded(px(4.0))
        .bg(theme.surface_input)
        .border_1()
        .border_color(if search_focused {
            theme.border_focus
        } else {
            theme.border_subtle
        })
        .flex()
        .items_center()
        .overflow_hidden()
        .cursor(CursorStyle::IBeam)
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(IsorWorkspace::on_sample_search_mouse_down),
        )
        .on_key_down(cx.listener(IsorWorkspace::on_sample_search_key_down))
        .child(
            div()
                .w_full()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_size(px(11.0))
                .text_color(if state.search_query.is_empty() {
                    theme.text_muted
                } else {
                    theme.text_primary
                })
                .child(search_text),
        );

    let mut category_pills = div().flex().flex_row().flex_wrap().gap(px(3.0)).child(
        StudioButton::new(SAMPLE_BROWSER_CATEGORY_ALL_SELECTOR, "All")
            .size(StudioButtonSize::Compact)
            .active(state.selected_category.is_none())
            .debug_selector(SAMPLE_BROWSER_CATEGORY_ALL_SELECTOR)
            .on_click(cx.listener(|ws, _: &ClickEvent, _, cx| {
                ws.select_sample_category(None, cx);
            })),
    );

    for cat in SampleCategory::ALL {
        let sel = sample_browser_category_selector(cat);
        category_pills = category_pills.child(
            StudioButton::new(SharedString::from(sel), cat.display_label())
                .size(StudioButtonSize::Compact)
                .active(state.selected_category == Some(cat))
                .debug_selector(sel)
                .on_click(cx.listener(move |ws, _: &ClickEvent, _, cx| {
                    ws.select_sample_category(Some(cat), cx);
                })),
        );
    }

    let pad_target_bar = div()
        .px(px(6.0))
        .py(px(4.0))
        .rounded(px(4.0))
        .bg(theme.panel_secondary)
        .border_1()
        .border_color(theme.border_subtle)
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(4.0))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(3.0))
                .child(
                    StudioButton::new(SAMPLE_BROWSER_TARGET_PAD_PREV_SELECTOR, "<")
                        .size(StudioButtonSize::Compact)
                        .variant(StudioButtonVariant::Ghost)
                        .debug_selector(SAMPLE_BROWSER_TARGET_PAD_PREV_SELECTOR)
                        .on_click(cx.listener(|ws, _: &ClickEvent, _, cx| {
                            ws.step_sample_target_drum_pad(-1, cx);
                        })),
                )
                .child(
                    div()
                        .id(SAMPLE_BROWSER_TARGET_PAD_READOUT_SELECTOR)
                        .debug_selector(|| SAMPLE_BROWSER_TARGET_PAD_READOUT_SELECTOR.to_owned())
                        .text_size(px(9.5))
                        .text_color(theme.text_primary)
                        .whitespace_nowrap()
                        .child(SharedString::from(format_target_pad_label(target_pad))),
                )
                .child(
                    StudioButton::new(SAMPLE_BROWSER_TARGET_PAD_NEXT_SELECTOR, ">")
                        .size(StudioButtonSize::Compact)
                        .variant(StudioButtonVariant::Ghost)
                        .debug_selector(SAMPLE_BROWSER_TARGET_PAD_NEXT_SELECTOR)
                        .on_click(cx.listener(|ws, _: &ClickEvent, _, cx| {
                            ws.step_sample_target_drum_pad(1, cx);
                        })),
                ),
        )
        .child(
            div()
                .text_size(px(9.0))
                .text_color(if can_quick_assign {
                    theme.accent_play
                } else {
                    theme.text_muted
                })
                .overflow_hidden()
                .whitespace_nowrap()
                .child(SharedString::from(match selected_drum_track_name {
                    Some(name) => format!("→ {name}"),
                    None => "Select IsorDrum".to_owned(),
                })),
        );

    let search_controls_section = div()
        .p(px(8.0))
        .flex_shrink_0()
        .border_b_1()
        .border_color(theme.border_subtle)
        .flex()
        .flex_col()
        .gap(px(6.0))
        .child(search_input_box)
        .child(category_pills)
        .child(pad_target_bar);

    // --- Ranked Sample Search Results List ---
    let mut results_list = div()
        .id("sample-browser-results-scroll")
        .flex_1()
        .min_h_0()
        .p(px(8.0))
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(5.0));

    if state.results.is_empty() {
        results_list = results_list.child(
            div()
                .p(px(10.0))
                .rounded(px(4.0))
                .bg(theme.panel_secondary)
                .border_1()
                .border_color(theme.border_subtle)
                .text_size(px(10.5))
                .text_color(theme.text_muted)
                .child("No matching samples. Type a query, change category, or add a folder."),
        );
    } else {
        for (idx, sample) in state.results.iter().enumerate() {
            let is_auditioning = state.is_sample_auditioning(sample);
            let sample_for_audition = sample.clone();
            let sample_for_assign = sample.clone();

            let mut drag_handle = div()
                .id(SharedString::from(format!(
                    "sample-browser-drag-handle-{idx}"
                )))
                .flex_1()
                .min_w_0()
                .px(px(4.0))
                .py(px(2.0))
                .rounded(px(3.0))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .overflow_hidden()
                .cursor(CursorStyle::OpenHand)
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(9.5))
                        .text_color(theme.text_muted)
                        .child("::"),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_size(px(10.5))
                        .text_color(theme.text_primary)
                        .child(SharedString::from(sample.name.clone())),
                );

            if let Some(sel) = sample_browser_drag_handle_selector(idx) {
                drag_handle = drag_handle.debug_selector(move || sel.to_owned());
            }

            if let Ok(payload) = SampleDragPayload::from_sample_match(sample) {
                drag_handle = drag_handle.on_drag(payload, move |dragged, _offset, _window, cx| {
                    let label = SharedString::from(dragged.name.to_string());
                    let category = dragged.category;
                    cx.new(|_| SampleDragPreview { label, category })
                });
            }

            let mut audition_btn = StudioButton::new(
                SharedString::from(format!("sample-browser-audition-btn-{idx}")),
                if is_auditioning { "Stop" } else { "▶" },
            )
            .size(StudioButtonSize::Compact)
            .variant(if is_auditioning {
                StudioButtonVariant::Play
            } else {
                StudioButtonVariant::Neutral
            })
            .active(is_auditioning)
            .on_click(cx.listener(move |ws, _: &ClickEvent, _, cx| {
                ws.toggle_audition_sample(&sample_for_audition, cx);
            }));
            if let Some(sel) = sample_browser_audition_btn_selector(idx) {
                audition_btn = audition_btn.debug_selector(sel);
            }

            let assign_label = SharedString::from(format!("→P{:02}", target_pad + 1));
            let mut assign_btn = StudioButton::new(
                SharedString::from(format!("sample-browser-assign-btn-{idx}")),
                assign_label,
            )
            .size(StudioButtonSize::Compact)
            .variant(StudioButtonVariant::Ghost)
            .disabled(!can_quick_assign)
            .on_click(cx.listener(move |ws, _: &ClickEvent, _, cx| {
                let pad = ws.sample_browser.target_drum_pad;
                let _ = ws.assign_sample_to_drum_pad(&sample_for_assign, pad, cx);
            }));
            if let Some(sel) = sample_browser_assign_btn_selector(idx) {
                assign_btn = assign_btn.debug_selector(sel);
            }

            let top_line = div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(4.0))
                .child(drag_handle)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(3.0))
                        .flex_shrink_0()
                        .child(audition_btn)
                        .child(assign_btn),
                );

            let mut badges = div().flex().flex_row().flex_wrap().gap(px(4.0)).child(
                div()
                    .px(px(4.0))
                    .py(px(1.0))
                    .rounded(px(2.0))
                    .bg(theme.surface_chrome)
                    .border_1()
                    .border_color(theme.border_subtle)
                    .text_size(px(8.5))
                    .text_color(theme.text_secondary)
                    .child(sample.parsed_category().display_label()),
            );

            if let Some(bpm_str) = format_sample_bpm(sample.bpm) {
                badges = badges.child(
                    div()
                        .px(px(4.0))
                        .py(px(1.0))
                        .rounded(px(2.0))
                        .bg(theme.surface_input)
                        .text_size(px(8.5))
                        .text_color(theme.text_secondary)
                        .child(SharedString::from(bpm_str)),
                );
            }

            if let Some(ref key_str) = sample.key {
                badges = badges.child(
                    div()
                        .px(px(4.0))
                        .py(px(1.0))
                        .rounded(px(2.0))
                        .bg(theme.surface_input)
                        .text_size(px(8.5))
                        .text_color(theme.accent_preview_a)
                        .child(SharedString::from(key_str.clone())),
                );
            }

            if let Some(lufs_str) = format_sample_lufs(sample.integrated_lufs) {
                badges = badges.child(
                    div()
                        .px(px(4.0))
                        .py(px(1.0))
                        .rounded(px(2.0))
                        .bg(theme.surface_input)
                        .text_size(px(8.5))
                        .text_color(theme.text_secondary)
                        .child(SharedString::from(lufs_str)),
                );
            }

            if let Some(brightness) = sample.spectral_brightness() {
                let (bg, fg) = match brightness {
                    SpectralBrightness::Bright => (theme.panel_active, theme.accent_primary),
                    SpectralBrightness::Warm => (theme.panel_active, theme.accent_loop),
                    SpectralBrightness::Dark => (theme.surface_chrome, theme.text_secondary),
                };
                let mut brightness_badge = div()
                    .id(SharedString::from(format!(
                        "sample-browser-brightness-badge-{idx}"
                    )))
                    .px(px(4.0))
                    .py(px(1.0))
                    .rounded(px(2.0))
                    .bg(bg)
                    .text_size(px(8.5))
                    .text_color(fg)
                    .child(brightness.label());
                if let Some(sel) = sample_browser_brightness_badge_selector(idx) {
                    brightness_badge = brightness_badge.debug_selector(move || sel.to_owned());
                }
                badges = badges.child(brightness_badge);
            }

            let mut row = div()
                .id(SharedString::from(format!(
                    "sample-browser-result-row-{idx}"
                )))
                .p(px(6.0))
                .rounded(px(4.0))
                .bg(if is_auditioning {
                    theme.panel_active
                } else {
                    theme.panel_secondary
                })
                .border_1()
                .border_color(if is_auditioning {
                    theme.accent_play
                } else {
                    theme.border_subtle
                })
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(top_line)
                .child(badges);

            if let Some(sel) = sample_browser_result_row_selector(idx) {
                row = row.debug_selector(move || sel.to_owned());
            }

            results_list = results_list.child(row);
        }
    }

    let mut panel = div()
        .id(SAMPLE_BROWSER_ROOT_SELECTOR)
        .debug_selector(|| SAMPLE_BROWSER_ROOT_SELECTOR.to_owned())
        .w(px(SAMPLE_BROWSER_WIDTH_PX))
        .h_full()
        .flex_shrink_0()
        .bg(theme.panel_primary)
        .border_r_1()
        .border_color(theme.border_strong)
        .flex()
        .flex_col()
        .overflow_hidden()
        .child(header)
        .child(folder_manager_section)
        .child(search_controls_section)
        .child(results_list);

    if state.audition.is_playing {
        let now_playing = state
            .audition
            .label
            .as_deref()
            .map(str::to_owned)
            .or_else(|| {
                state
                    .audition
                    .path
                    .as_ref()
                    .map(|p| p.display().to_string())
            })
            .unwrap_or_else(|| "Sample".to_owned());
        panel = panel.child(
            div()
                .px(px(8.0))
                .py(px(5.0))
                .flex_shrink_0()
                .bg(theme.surface_chrome)
                .border_t_1()
                .border_color(theme.accent_play)
                .text_size(px(10.0))
                .text_color(theme.accent_play)
                .overflow_hidden()
                .whitespace_nowrap()
                .child(SharedString::from(format!("Auditioning: {now_playing}"))),
        );
    }

    panel.into_any_element()
}
