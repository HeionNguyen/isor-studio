use std::path::PathBuf;

use gpui::prelude::*;
use gpui::{
    AnyElement, Bounds, ClickEvent, MouseButton, MouseDownEvent, SharedString, canvas, div, fill,
    point, px, rgba, size,
};
use isor_core::{DEFAULT_SAMPLE_RATE, MAX_SAMPLE_RATE, MIN_SAMPLE_RATE};
use isor_protocol::{
    ExportBarRange, ExportFormat, ExportJob, JobId, JobKind, JobProgress, JobStage, JobStatus,
    WavBitDepth,
};
use isor_ui_kit::{StudioButton, StudioButtonSize, StudioButtonVariant, StudioTheme};

use crate::shell::IsorWorkspace;

/// Deterministic debug selectors for the Zone 1 `[Export]` button and modal `ExportDialog`.
pub const TOP_EXPORT_BTN_SELECTOR: &str = "top-export-btn";
pub const EXPORT_DIALOG_SELECTOR: &str = "export-dialog-modal";
pub const EXPORT_FMT_WAV_24_SELECTOR: &str = "export-fmt-wav-24";
pub const EXPORT_FMT_WAV_32_SELECTOR: &str = "export-fmt-wav-32";
pub const EXPORT_FMT_FLAC_24_SELECTOR: &str = "export-fmt-flac-24";
pub const EXPORT_FMT_STEMS_WAV_SELECTOR: &str = "export-fmt-stems-wav";
pub const EXPORT_FMT_MIDI_1_SELECTOR: &str = "export-fmt-midi-1";
pub const EXPORT_STEMS_BIT_DEPTH_SELECTOR: &str = "export-stems-bit-depth";
pub const EXPORT_STEMS_MASTER_BUS_SELECTOR: &str = "export-stems-master-bus";
pub const EXPORT_SR_44100_SELECTOR: &str = "export-sr-44100";
pub const EXPORT_SR_48000_SELECTOR: &str = "export-sr-48000";
pub const EXPORT_SR_96000_SELECTOR: &str = "export-sr-96000";
pub const EXPORT_PATH_READOUT_SELECTOR: &str = "export-output-path";
pub const EXPORT_PROGRESS_BAR_SELECTOR: &str = "export-progress-bar";
pub const EXPORT_PROGRESS_STAGE_SELECTOR: &str = "export-progress-stage";
pub const EXPORT_START_BTN_SELECTOR: &str = "export-start-btn";
pub const EXPORT_CANCEL_BTN_SELECTOR: &str = "export-cancel-btn";
pub const EXPORT_CLOSE_BTN_SELECTOR: &str = "export-close-btn";

/// Canonical studio sample-rate presets exposed in the Export dialog.
pub const EXPORT_SAMPLE_RATE_PRESETS: [(u32, &str, &str); 3] = [
    (44_100, "44.1 kHz", EXPORT_SR_44100_SELECTOR),
    (48_000, "48.0 kHz", EXPORT_SR_48000_SELECTOR),
    (96_000, "96.0 kHz", EXPORT_SR_96000_SELECTOR),
];

/// Sanitizes a project title into a clean snake-case filename stem.
#[must_use]
pub fn sanitize_export_stem(title: &str) -> String {
    let mut out = String::with_capacity(title.len().max(8));
    let mut prev_sep = true;
    for ch in title.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_sep = false;
        } else if !prev_sep {
            out.push('_');
            prev_sep = true;
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        "session_export".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Generates a deterministic default output path for `title` and `format`.
#[must_use]
pub fn default_export_output_path(title: &str, format: ExportFormat) -> PathBuf {
    let stem = sanitize_export_stem(title);
    match format {
        ExportFormat::MasterWav {
            bit_depth: WavBitDepth::Pcm24,
        } => PathBuf::from(format!("exports/{stem}_master_24bit.wav")),
        ExportFormat::MasterWav {
            bit_depth: WavBitDepth::Float32,
        } => PathBuf::from(format!("exports/{stem}_master_32f.wav")),
        ExportFormat::MasterFlac24 => PathBuf::from(format!("exports/{stem}_master_24bit.flac")),
        ExportFormat::StemsWav { .. } => PathBuf::from(format!("exports/{stem}_stems")),
        ExportFormat::StandardMidiFormat1 => PathBuf::from(format!("exports/{stem}.mid")),
    }
}

/// Human-readable label for a [`JobStage`].
#[must_use]
pub const fn job_stage_label(stage: JobStage) -> &'static str {
    match stage {
        JobStage::Queued => "Queued",
        JobStage::Decoding => "Decoding",
        JobStage::Resampling => "Resampling",
        JobStage::BuildingMipmap => "Building Mipmap",
        JobStage::CompilingMidi => "Compiling MIDI",
        JobStage::RenderingAudio => "Rendering Audio",
        JobStage::EncodingOutput => "Encoding Output",
        JobStage::Completed => "Completed",
        JobStage::Cancelled => "Cancelled",
        JobStage::Failed => "Failed",
    }
}

/// Human-readable label for a [`JobStatus`].
#[must_use]
pub const fn job_status_label(status: JobStatus) -> &'static str {
    match status {
        JobStatus::Running => "Running",
        JobStatus::Completed => "Completed",
        JobStatus::Cancelled => "Cancelled",
        JobStatus::Failed => "Failed",
    }
}

/// Stateful model driving the modal `ExportDialog` overlay inside [`IsorWorkspace`].
#[derive(Clone, Debug, PartialEq)]
pub struct ExportDialogState {
    pub is_open: bool,
    pub format: ExportFormat,
    pub sample_rate: u32,
    pub stems_bit_depth: WavBitDepth,
    pub include_master_bus: bool,
    pub bar_range: Option<ExportBarRange>,
    pub output_path: PathBuf,
    custom_path_override: bool,
    pub active_job_id: Option<JobId>,
    pub job_progress: Option<JobProgress>,
}

impl ExportDialogState {
    #[must_use]
    pub fn for_session_title(title: &str, sample_rate: u32) -> Self {
        let format = ExportFormat::MasterWav {
            bit_depth: WavBitDepth::Pcm24,
        };
        let safe_sr = if (MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&sample_rate) {
            sample_rate
        } else {
            DEFAULT_SAMPLE_RATE
        };
        Self {
            is_open: false,
            format,
            sample_rate: safe_sr,
            stems_bit_depth: WavBitDepth::Pcm24,
            include_master_bus: true,
            bar_range: None,
            output_path: default_export_output_path(title, format),
            custom_path_override: false,
            active_job_id: None,
            job_progress: None,
        }
    }

    pub fn set_format(&mut self, format: ExportFormat, session_title: &str) {
        self.format = match format {
            ExportFormat::StemsWav {
                bit_depth,
                include_master_bus,
            } => {
                self.stems_bit_depth = bit_depth;
                self.include_master_bus = include_master_bus;
                ExportFormat::StemsWav {
                    bit_depth,
                    include_master_bus,
                }
            }
            other => other,
        };
        if !self.custom_path_override {
            self.output_path = default_export_output_path(session_title, self.format);
        }
    }

    pub fn set_sample_rate(&mut self, sample_rate: u32) {
        if (MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&sample_rate) {
            self.sample_rate = sample_rate;
        }
    }

    pub fn toggle_include_master_bus(&mut self) {
        self.include_master_bus = !self.include_master_bus;
        if let ExportFormat::StemsWav { bit_depth, .. } = self.format {
            self.format = ExportFormat::StemsWav {
                bit_depth,
                include_master_bus: self.include_master_bus,
            };
        }
    }

    pub fn toggle_stems_bit_depth(&mut self) {
        self.stems_bit_depth = match self.stems_bit_depth {
            WavBitDepth::Pcm24 => WavBitDepth::Float32,
            WavBitDepth::Float32 => WavBitDepth::Pcm24,
        };
        if let ExportFormat::StemsWav {
            include_master_bus, ..
        } = self.format
        {
            self.format = ExportFormat::StemsWav {
                bit_depth: self.stems_bit_depth,
                include_master_bus,
            };
        }
    }

    pub fn set_output_path(&mut self, path: PathBuf) {
        if !path.as_os_str().is_empty() {
            self.output_path = path;
            self.custom_path_override = true;
        }
    }

    pub fn sync_default_path_if_unmodified(&mut self, session_title: &str) {
        if !self.custom_path_override {
            self.output_path = default_export_output_path(session_title, self.format);
        }
    }

    #[must_use]
    pub fn is_job_running(&self) -> bool {
        self.active_job_id.is_some()
            && self
                .job_progress
                .as_ref()
                .is_none_or(|p| p.status == JobStatus::Running)
    }

    pub fn mark_job_started(&mut self, job_id: JobId) {
        self.active_job_id = Some(job_id);
        self.job_progress = None;
    }

    /// Transitions an active export job to a terminal [`JobStatus::Failed`] state when backend
    /// dispatch returns an error without emitting a terminal [`JobProgress`] event.
    ///
    /// Returns `true` if `job_id` matched `self.active_job_id` and was cleared.
    pub fn mark_job_failed(&mut self, job_id: JobId, error_message: &str) -> bool {
        if self.active_job_id != Some(job_id) {
            return false;
        }
        self.active_job_id = None;
        let trimmed = error_message.trim();
        let message = if trimmed.is_empty() {
            "Export failed"
        } else {
            trimmed
        };
        if let Ok(progress) = JobProgress::new(
            job_id,
            JobKind::Export,
            JobStatus::Failed,
            JobStage::Failed,
            0,
            0,
            0.0,
            message,
            Vec::<PathBuf>::new(),
        ) {
            self.job_progress = Some(progress);
        }
        true
    }

    pub fn apply_job_progress(&mut self, progress: JobProgress) {
        let matches_active = self.active_job_id.is_none_or(|id| id == progress.job_id);
        if !matches_active {
            return;
        }
        if progress.is_terminal() {
            self.active_job_id = None;
        } else {
            self.active_job_id = Some(progress.job_id);
        }
        self.job_progress = Some(progress);
    }

    pub fn build_export_job(&self, job_id: JobId) -> Result<ExportJob, isor_protocol::FormatError> {
        ExportJob::new(
            job_id,
            self.format,
            self.output_path.clone(),
            self.sample_rate,
            self.bar_range,
        )
    }

    #[must_use]
    pub fn formatted_progress_readout(&self) -> String {
        match &self.job_progress {
            Some(progress) => {
                let pct = (progress.fraction.clamp(0.0, 1.0) * 100.0).round() as u32;
                format!(
                    "{} ({}) · {pct}% — {}",
                    job_stage_label(progress.stage),
                    job_status_label(progress.status),
                    progress.message
                )
            }
            None if self.active_job_id.is_some() => "Queued (Running) · 0%".to_owned(),
            None => "Ready to export".to_owned(),
        }
    }
}

/// Renders the modal `ExportDialog` overlay when open (`Cmd+Shift+E` or Zone 1 `[Export]`).
#[allow(clippy::too_many_lines)]
pub(crate) fn render_export_dialog_overlay(
    ws: &IsorWorkspace,
    theme: &StudioTheme,
    cx: &mut gpui::Context<IsorWorkspace>,
) -> AnyElement {
    let state = &ws.export_dialog;
    let is_running = state.is_job_running();
    let is_stems = matches!(state.format, ExportFormat::StemsWav { .. });
    let is_midi = matches!(state.format, ExportFormat::StandardMidiFormat1);

    let progress_fraction = state
        .job_progress
        .as_ref()
        .map_or(0.0_f32, |p| p.fraction.clamp(0.0, 1.0));
    let progress_status = state.job_progress.as_ref().map(|p| p.status);
    let progress_fill_color = match progress_status {
        Some(JobStatus::Completed) => theme.accent_play,
        Some(JobStatus::Cancelled) => theme.accent_loop,
        Some(JobStatus::Failed) => theme.accent_danger,
        _ => theme.accent_primary,
    };
    let progress_readout = state.formatted_progress_readout();
    let output_paths_summary = state
        .job_progress
        .as_ref()
        .filter(|p| p.status == JobStatus::Completed && !p.output_paths.is_empty())
        .map(|p| {
            let count = p.output_paths.len();
            if count == 1 {
                format!("Written: {}", p.output_paths[0].display())
            } else {
                format!(
                    "Written {count} files (first: {})",
                    p.output_paths[0].display()
                )
            }
        });

    let format_options: [(ExportFormat, &str, &'static str); 5] = [
        (
            ExportFormat::MasterWav {
                bit_depth: WavBitDepth::Pcm24,
            },
            "Master WAV 24-bit PCM",
            EXPORT_FMT_WAV_24_SELECTOR,
        ),
        (
            ExportFormat::MasterWav {
                bit_depth: WavBitDepth::Float32,
            },
            "Master WAV 32-bit Float",
            EXPORT_FMT_WAV_32_SELECTOR,
        ),
        (
            ExportFormat::MasterFlac24,
            "Master FLAC 24-bit",
            EXPORT_FMT_FLAC_24_SELECTOR,
        ),
        (
            ExportFormat::StemsWav {
                bit_depth: state.stems_bit_depth,
                include_master_bus: state.include_master_bus,
            },
            "Multitrack Stems WAV",
            EXPORT_FMT_STEMS_WAV_SELECTOR,
        ),
        (
            ExportFormat::StandardMidiFormat1,
            "Standard MIDI Format 1",
            EXPORT_FMT_MIDI_1_SELECTOR,
        ),
    ];

    let format_buttons: Vec<_> = format_options
        .into_iter()
        .map(|(fmt, label, selector)| {
            let active = match (state.format, fmt) {
                (ExportFormat::StemsWav { .. }, ExportFormat::StemsWav { .. }) => true,
                (a, b) => a == b,
            };
            StudioButton::new(SharedString::from(selector), label)
                .size(StudioButtonSize::Compact)
                .active(active)
                .disabled(is_running)
                .debug_selector(selector)
                .on_click(cx.listener(move |ws, _: &ClickEvent, _, cx| {
                    ws.set_export_format(fmt, cx);
                }))
        })
        .collect();

    let sr_buttons: Vec<_> = EXPORT_SAMPLE_RATE_PRESETS
        .into_iter()
        .map(|(sr, label, selector)| {
            StudioButton::new(SharedString::from(selector), label)
                .size(StudioButtonSize::Compact)
                .active(!is_midi && state.sample_rate == sr)
                .disabled(is_running || is_midi)
                .debug_selector(selector)
                .on_click(cx.listener(move |ws, _: &ClickEvent, _, cx| {
                    ws.set_export_sample_rate(sr, cx);
                }))
        })
        .collect();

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
                    progress_fill_color,
                ));
            }
        },
    )
    .w_full()
    .h(px(10.0));

    let mut card = div()
        .id(EXPORT_DIALOG_SELECTOR)
        .debug_selector(|| EXPORT_DIALOG_SELECTOR.to_owned())
        .w(px(540.0))
        .p(px(16.0))
        .rounded(px(8.0))
        .bg(theme.panel_primary)
        .border_1()
        .border_color(theme.border_strong)
        .flex()
        .flex_col()
        .gap(px(12.0))
        .on_mouse_down(MouseButton::Left, |_: &MouseDownEvent, _, cx| {
            cx.stop_propagation();
        })
        // Header
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(14.0))
                        .text_color(theme.text_primary)
                        .child("Export Audio / Stems / MIDI"),
                )
                .child(
                    div()
                        .text_size(px(10.0))
                        .text_color(theme.text_muted)
                        .child("Cmd+Shift+E · Esc to close"),
                ),
        )
        // Format selector
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(theme.text_secondary)
                        .child("Output Format"),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap(px(6.0))
                        .children(format_buttons),
                ),
        );

    if is_stems {
        let bit_depth_label = format!("Stems Bit Depth: {}", state.stems_bit_depth.label());
        let master_bus_label = if state.include_master_bus {
            "Include Master Bus: ON"
        } else {
            "Include Master Bus: OFF"
        };
        card = card.child(
            div()
                .p(px(8.0))
                .rounded(px(4.0))
                .bg(theme.panel_secondary)
                .border_1()
                .border_color(theme.border_subtle)
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(
                    StudioButton::new(EXPORT_STEMS_BIT_DEPTH_SELECTOR, bit_depth_label)
                        .size(StudioButtonSize::Compact)
                        .disabled(is_running)
                        .debug_selector(EXPORT_STEMS_BIT_DEPTH_SELECTOR)
                        .on_click(cx.listener(|ws, _: &ClickEvent, _, cx| {
                            ws.toggle_export_stems_bit_depth(cx);
                        })),
                )
                .child(
                    StudioButton::new(EXPORT_STEMS_MASTER_BUS_SELECTOR, master_bus_label)
                        .size(StudioButtonSize::Compact)
                        .active(state.include_master_bus)
                        .disabled(is_running)
                        .debug_selector(EXPORT_STEMS_MASTER_BUS_SELECTOR)
                        .on_click(cx.listener(|ws, _: &ClickEvent, _, cx| {
                            ws.toggle_export_include_master_bus(cx);
                        })),
                ),
        );
    }

    card = card
        // Sample rate row
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(theme.text_secondary)
                        .child("Sample Rate"),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .children(sr_buttons),
                ),
        )
        // Output destination path
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(theme.text_secondary)
                        .child("Destination Path"),
                )
                .child(
                    div()
                        .id(EXPORT_PATH_READOUT_SELECTOR)
                        .debug_selector(|| EXPORT_PATH_READOUT_SELECTOR.to_owned())
                        .px(px(8.0))
                        .py(px(6.0))
                        .rounded(px(4.0))
                        .bg(theme.surface_input)
                        .border_1()
                        .border_color(theme.border_subtle)
                        .text_size(px(11.0))
                        .text_color(theme.text_primary)
                        .child(SharedString::from(state.output_path.display().to_string())),
                ),
        )
        // Live Progress Bar + Stage Readout
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(
                    div()
                        .id(EXPORT_PROGRESS_STAGE_SELECTOR)
                        .debug_selector(|| EXPORT_PROGRESS_STAGE_SELECTOR.to_owned())
                        .text_size(px(11.0))
                        .text_color(theme.text_secondary)
                        .child(SharedString::from(progress_readout)),
                )
                .child(
                    div()
                        .id(EXPORT_PROGRESS_BAR_SELECTOR)
                        .debug_selector(|| EXPORT_PROGRESS_BAR_SELECTOR.to_owned())
                        .w_full()
                        .rounded(px(3.0))
                        .border_1()
                        .border_color(theme.border_subtle)
                        .overflow_hidden()
                        .child(progress_bar),
                ),
        );

    if let Some(summary) = output_paths_summary {
        card = card.child(
            div()
                .text_size(px(10.0))
                .text_color(theme.accent_play)
                .child(SharedString::from(summary)),
        );
    }

    card = card
        // Footer Actions
        .child(
            div()
                .pt(px(4.0))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    StudioButton::new(EXPORT_CLOSE_BTN_SELECTOR, "Close")
                        .size(StudioButtonSize::Regular)
                        .variant(StudioButtonVariant::Ghost)
                        .debug_selector(EXPORT_CLOSE_BTN_SELECTOR)
                        .on_click(cx.listener(|ws, _: &ClickEvent, _, cx| {
                            ws.close_export_dialog(cx);
                        })),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            StudioButton::new(EXPORT_CANCEL_BTN_SELECTOR, "Cancel")
                                .size(StudioButtonSize::Regular)
                                .variant(StudioButtonVariant::Danger)
                                .disabled(!is_running)
                                .debug_selector(EXPORT_CANCEL_BTN_SELECTOR)
                                .on_click(cx.listener(|ws, _: &ClickEvent, _, cx| {
                                    let _ = ws.cancel_active_export(cx);
                                })),
                        )
                        .child(
                            StudioButton::new(EXPORT_START_BTN_SELECTOR, "Start Export")
                                .size(StudioButtonSize::Regular)
                                .variant(StudioButtonVariant::Primary)
                                .disabled(is_running)
                                .debug_selector(EXPORT_START_BTN_SELECTOR)
                                .on_click(cx.listener(|ws, _: &ClickEvent, _, cx| {
                                    let _ = ws.start_export(cx);
                                })),
                        ),
                ),
        );

    div()
        .id("export-dialog-backdrop")
        .absolute()
        .top_0()
        .bottom_0()
        .left_0()
        .right_0()
        .bg(rgba(0x05070bcc))
        .flex()
        .items_center()
        .justify_center()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|ws, _: &MouseDownEvent, _, cx| {
                ws.close_export_dialog(cx);
            }),
        )
        .child(card)
        .into_any_element()
}
