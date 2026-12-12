//! Zone 3 Tab 3 — Multi-Bus Mixer Console & Lock-Free 120Hz Stereo Peak/RMS Meters (`MixerConsoleView`).

use std::sync::Arc;
use std::sync::atomic::AtomicU32;

use gpui::prelude::*;
use gpui::{App, ElementId, Rgba, SharedString, Window, div, px};
use isor_core::TrackId;
use isor_protocol::{
    MAX_CEILING_DBTP, MIN_CEILING_DBTP, MasterTelemetryMeterView, MusicalDiffSummary,
    ProjectCommand, RealtimeTelemetryReader, SessionViewSnapshot, SidechainRoute,
    TRUE_PEAK_WARNING_THRESHOLD_DBTP, TrackKind, TrackSnapshot, round_db_f32, round_norm_f32,
    valid_sidechain_sources,
};
use isor_ui_kit::{
    Fader, PeakMeter, RotaryKnob, StudioButton, StudioButtonSize, StudioButtonVariant, StudioTheme,
    format_gain_db,
};

use crate::meter_probe::{MixerMeterPaintElement, MixerMeterPaintProbe};
use crate::selectors::{
    MIXER_CONSOLE_ROOT_SELECTOR, MIXER_MASTER_CEILING_CYCLE_SELECTOR,
    MIXER_MASTER_CEILING_DOWN_SELECTOR, MIXER_MASTER_CEILING_UP_SELECTOR,
    MIXER_MASTER_CLIP_BADGE_SELECTOR, MIXER_MASTER_FADER_SELECTOR, MIXER_MASTER_STRIP_SELECTOR,
    mixer_clip_badge_selector, mixer_fader_selector, mixer_hpf_selector,
    mixer_masking_badge_selector, mixer_mute_selector, mixer_pan_selector, mixer_select_selector,
    mixer_sidechain_selector, mixer_solo_selector, mixer_strip_selector,
};

type CommandCallback = Box<dyn Fn(&ProjectCommand, &mut Window, &mut App) + 'static>;
type TrackSelectCallback = Box<dyn Fn(&TrackId, &mut Window, &mut App) + 'static>;

/// Default musical sidechain ducking amount (`-4.5 dB`) when enabling a strip sidechain route.
pub const DEFAULT_SIDECHAIN_AMOUNT_DB: f32 = -4.5;

/// Default musical sidechain release time (`140.0 ms`) when enabling a strip sidechain route.
pub const DEFAULT_SIDECHAIN_RELEASE_MS: f32 = 140.0;

/// Canonical HPF cutoff presets cycled by the channel strip HPF button.
pub const HPF_PRESET_CYCLE_HZ: [Option<f32>; 4] = [None, Some(40.0), Some(80.0), Some(120.0)];

/// Canonical brickwall master limiter ceiling presets (`dBTP`) cycled by the Master Strip ceiling preset button.
pub const MASTER_CEILING_PRESETS_DBTP: [f32; 4] = [-0.1, -0.3, -1.0, -2.0];

/// Advances a channel strip's HPF cutoff through `[Off, 40 Hz, 80 Hz, 120 Hz]`.
#[must_use]
pub fn next_hpf_preset_hz(current: Option<f32>) -> Option<f32> {
    match current {
        None => Some(40.0),
        Some(hz) if !hz.is_finite() => None,
        Some(hz) if hz < 60.0 => Some(80.0),
        Some(hz) if hz < 100.0 => Some(120.0),
        Some(_) => None,
    }
}

/// Steps the master limiter ceiling by `delta_db`, clamping within `[MIN_CEILING_DBTP, MAX_CEILING_DBTP]`.
#[must_use]
pub fn step_master_ceiling_dbtp(current_dbtp: f32, delta_db: f32) -> f32 {
    let base = if current_dbtp.is_finite() {
        current_dbtp
    } else {
        -0.3
    };
    let next = (base + delta_db).clamp(MIN_CEILING_DBTP, MAX_CEILING_DBTP);
    round_db_f32(next)
}

/// Cycles the master limiter ceiling across [`MASTER_CEILING_PRESETS_DBTP`] (`-0.1 -> -0.3 -> -1.0 -> -2.0 -> -0.1`).
#[must_use]
pub fn next_master_ceiling_preset_dbtp(current_dbtp: f32) -> f32 {
    for (idx, &preset) in MASTER_CEILING_PRESETS_DBTP.iter().enumerate() {
        if (current_dbtp - preset).abs() < 0.05 {
            let next_idx = (idx + 1) % MASTER_CEILING_PRESETS_DBTP.len();
            return MASTER_CEILING_PRESETS_DBTP[next_idx];
        }
    }
    MASTER_CEILING_PRESETS_DBTP[0]
}

/// Computes the next acyclic [`SidechainRoute`] for `track` across `[None] + valid_sidechain_sources(tracks, &track.id)`.
///
/// Self-sidechain and multi-hop cycles (`A -> B -> A`) are automatically excluded by [`valid_sidechain_sources`].
#[must_use]
pub fn next_acyclic_sidechain_route(
    tracks: &[Arc<TrackSnapshot>],
    track: &TrackSnapshot,
) -> Option<SidechainRoute> {
    let valid_sources = valid_sidechain_sources(tracks, &track.id);
    if valid_sources.is_empty() {
        return None;
    }

    match &track.sidechain {
        None => SidechainRoute::new(
            valid_sources[0].clone(),
            DEFAULT_SIDECHAIN_AMOUNT_DB,
            DEFAULT_SIDECHAIN_RELEASE_MS,
        )
        .ok(),
        Some(current) => {
            if let Some(pos) = valid_sources
                .iter()
                .position(|candidate| candidate == &current.source_track_id)
            {
                if pos + 1 < valid_sources.len() {
                    SidechainRoute::new(
                        valid_sources[pos + 1].clone(),
                        current.amount_db,
                        current.release_ms,
                    )
                    .ok()
                } else {
                    None
                }
            } else {
                None
            }
        }
    }
}

fn format_strip_device_badge(track: &TrackSnapshot) -> SharedString {
    match track.kind {
        TrackKind::Midi => {
            let rack = track.resolved_rack();
            SharedString::from(rack.instrument.kind.display_name().to_owned())
        }
        TrackKind::Audio => SharedString::from("Audio"),
        TrackKind::Bus => SharedString::from("Bus"),
    }
}

fn format_sidechain_label(
    tracks: &[Arc<TrackSnapshot>],
    route: Option<&SidechainRoute>,
) -> SharedString {
    let Some(route) = route else {
        return SharedString::from("SC: Off");
    };
    let source_label = tracks
        .iter()
        .find(|t| t.id == route.source_track_id)
        .map_or_else(|| route.source_track_id.as_str(), |t| t.name.as_ref());
    SharedString::from(format!("SC: {source_label}"))
}

fn track_strip_border_color(is_clipping: bool, is_selected: bool, theme: &StudioTheme) -> Rgba {
    if is_clipping {
        theme.accent_danger
    } else if is_selected {
        theme.border_focus
    } else {
        theme.border_subtle
    }
}

fn master_strip_border_color(has_master_warning: bool, theme: &StudioTheme) -> Rgba {
    if has_master_warning {
        theme.accent_danger
    } else {
        theme.border_strong
    }
}

fn format_master_clip_badge_label(diff: &MusicalDiffSummary) -> Option<&'static str> {
    if !diff.has_master_peak_warning() {
        return None;
    }
    let has_tp_over = diff
        .true_peak_dbtp
        .is_some_and(|tp| tp > TRUE_PEAK_WARNING_THRESHOLD_DBTP);
    match (diff.clipped_samples > 0, has_tp_over) {
        (true, true) => Some("TP! CLIP"),
        (true, false) => Some("CLIP"),
        (false, true) => Some("TP!"),
        (false, false) => None,
    }
}

/// Zone 3 Tab 3 stateless GPUI component rendering per-track vertical channel strips, acyclic
/// sidechain routing selectors, dedicated Master Bus strip, and 120Hz lock-free stereo `PeakMeter`s.
#[derive(IntoElement)]
pub struct MixerConsoleView {
    id: ElementId,
    snapshot: SessionViewSnapshot,
    telemetry: Arc<dyn RealtimeTelemetryReader>,
    selected_track_id: Option<TrackId>,
    root_selector: &'static str,
    wake_frames: Option<Arc<AtomicU32>>,
    paint_probe: Option<Arc<MixerMeterPaintProbe>>,
    on_command: Option<CommandCallback>,
    on_select_track: Option<TrackSelectCallback>,
}

impl MixerConsoleView {
    #[must_use]
    pub fn new(
        id: impl Into<ElementId>,
        snapshot: SessionViewSnapshot,
        telemetry: Arc<dyn RealtimeTelemetryReader>,
    ) -> Self {
        Self {
            id: id.into(),
            snapshot,
            telemetry,
            selected_track_id: None,
            root_selector: MIXER_CONSOLE_ROOT_SELECTOR,
            wake_frames: None,
            paint_probe: None,
            on_command: None,
            on_select_track: None,
        }
    }

    #[must_use]
    pub fn selected_track_id(mut self, track_id: Option<TrackId>) -> Self {
        self.selected_track_id = track_id;
        self
    }

    #[must_use]
    pub fn debug_selector(mut self, selector: &'static str) -> Self {
        self.root_selector = selector;
        self
    }

    #[must_use]
    pub fn wake_frames(mut self, wake_frames: Arc<AtomicU32>) -> Self {
        self.wake_frames = Some(wake_frames);
        self
    }

    #[must_use]
    pub fn paint_probe(mut self, probe: Arc<MixerMeterPaintProbe>) -> Self {
        self.paint_probe = Some(probe);
        self
    }

    #[must_use]
    pub fn on_command(
        mut self,
        handler: impl Fn(&ProjectCommand, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_command = Some(Box::new(handler));
        self
    }

    #[must_use]
    pub fn on_select_track(
        mut self,
        handler: impl Fn(&TrackId, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_select_track = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for MixerConsoleView {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = StudioTheme::global_or_default(cx);
        let root_sel = self.root_selector;
        let shared_cmd: Option<Arc<CommandCallback>> = self.on_command.map(Arc::new);
        let shared_select: Option<Arc<TrackSelectCallback>> = self.on_select_track.map(Arc::new);

        let mut meter_hook =
            MixerMeterPaintElement::new(Arc::clone(&self.telemetry), self.snapshot.tracks.len())
                .is_playing(self.snapshot.transport.is_playing);
        if let Some(wake) = self.wake_frames {
            meter_hook = meter_hook.wake_frames(wake);
        }
        if let Some(probe) = self.paint_probe {
            meter_hook = meter_hook.paint_probe(probe);
        }

        let mut strips_row = div()
            .id("mixer-console-strips-scroll")
            .flex()
            .flex_1()
            .gap(px(8.0))
            .overflow_x_scroll();

        let pending_diff = self.snapshot.pending_diff.as_deref();

        for (track_idx, track) in self.snapshot.tracks.iter().enumerate() {
            let is_selected = self.selected_track_id.as_ref() == Some(&track.id);
            strips_row = strips_row.child(render_track_strip(
                track_idx,
                track,
                &self.snapshot.tracks,
                is_selected,
                pending_diff,
                Arc::clone(&self.telemetry),
                shared_cmd.as_ref(),
                shared_select.as_ref(),
                &theme,
            ));
        }

        let master_strip = render_master_strip(
            &self.snapshot,
            Arc::clone(&self.telemetry),
            shared_cmd.as_ref(),
            &theme,
        );

        div()
            .id(self.id)
            .debug_selector(move || root_sel.to_owned())
            .flex()
            .size_full()
            .gap(px(8.0))
            .p(px(4.0))
            .bg(theme.panel_primary)
            .overflow_hidden()
            .child(meter_hook)
            .child(strips_row)
            .child(master_strip)
    }
}

#[allow(clippy::too_many_arguments)]
fn render_track_strip(
    track_idx: usize,
    track: &TrackSnapshot,
    all_tracks: &[Arc<TrackSnapshot>],
    is_selected: bool,
    pending_diff: Option<&MusicalDiffSummary>,
    telemetry: Arc<dyn RealtimeTelemetryReader>,
    shared_cmd: Option<&Arc<CommandCallback>>,
    shared_select: Option<&Arc<TrackSelectCallback>>,
    theme: &StudioTheme,
) -> gpui::Stateful<gpui::Div> {
    let is_clipping = pending_diff.is_some_and(|diff| diff.is_track_clipping(&track.id));
    let is_masking = pending_diff.is_some_and(|diff| diff.is_track_masking(&track.id));
    let mut select_btn = StudioButton::new(
        SharedString::from(format!("mixer-select-track-{track_idx}")),
        SharedString::from(track.name.to_string()),
    )
    .size(StudioButtonSize::Compact)
    .active(is_selected)
    .variant(if is_selected {
        StudioButtonVariant::Primary
    } else {
        StudioButtonVariant::Neutral
    });
    if let Some(sel) = mixer_select_selector(track_idx) {
        select_btn = select_btn.debug_selector(sel);
    }
    if let Some(on_sel) = shared_select {
        let on_sel = Arc::clone(on_sel);
        let tid = track.id.clone();
        select_btn = select_btn.on_click(move |_, window, cx| {
            on_sel(&tid, window, cx);
        });
    }

    let badge = div()
        .px(px(5.0))
        .py(px(1.0))
        .rounded(px(3.0))
        .bg(theme.panel_secondary)
        .text_size(px(9.0))
        .text_color(theme.accent_primary)
        .child(format_strip_device_badge(track));

    let mut mute_btn =
        StudioButton::new(SharedString::from(format!("mixer-mute-{track_idx}")), "M")
            .size(StudioButtonSize::Compact)
            .active(track.mute)
            .variant(if track.mute {
                StudioButtonVariant::Danger
            } else {
                StudioButtonVariant::Neutral
            });
    if let Some(sel) = mixer_mute_selector(track_idx) {
        mute_btn = mute_btn.debug_selector(sel);
    }
    if let Some(cb) = shared_cmd {
        let cb = Arc::clone(cb);
        let tid = track.id.clone();
        let next_mute = !track.mute;
        mute_btn = mute_btn.on_click(move |_, window, cx| {
            let cmd = ProjectCommand::SetTrackMute {
                track_id: tid.clone(),
                mute: next_mute,
            };
            cb(&cmd, window, cx);
        });
    }

    let mut solo_btn =
        StudioButton::new(SharedString::from(format!("mixer-solo-{track_idx}")), "S")
            .size(StudioButtonSize::Compact)
            .active(track.solo)
            .variant(if track.solo {
                StudioButtonVariant::ToggleActive
            } else {
                StudioButtonVariant::Neutral
            });
    if let Some(sel) = mixer_solo_selector(track_idx) {
        solo_btn = solo_btn.debug_selector(sel);
    }
    if let Some(cb) = shared_cmd {
        let cb = Arc::clone(cb);
        let tid = track.id.clone();
        let next_solo = !track.solo;
        solo_btn = solo_btn.on_click(move |_, window, cx| {
            let cmd = ProjectCommand::SetTrackSolo {
                track_id: tid.clone(),
                solo: next_solo,
            };
            cb(&cmd, window, cx);
        });
    }

    let hpf_label = match track.hpf_hz {
        Some(hz) if hz.is_finite() => SharedString::from(format!("HPF {hz:.0}Hz")),
        _ => SharedString::from("HPF Off"),
    };
    let mut hpf_btn = StudioButton::new(
        SharedString::from(format!("mixer-hpf-{track_idx}")),
        hpf_label,
    )
    .size(StudioButtonSize::Compact)
    .active(track.hpf_hz.is_some())
    .variant(if track.hpf_hz.is_some() {
        StudioButtonVariant::ToggleActive
    } else {
        StudioButtonVariant::Ghost
    });
    if let Some(sel) = mixer_hpf_selector(track_idx) {
        hpf_btn = hpf_btn.debug_selector(sel);
    }
    if let Some(cb) = shared_cmd {
        let cb = Arc::clone(cb);
        let tid = track.id.clone();
        let next_hpf = next_hpf_preset_hz(track.hpf_hz);
        hpf_btn = hpf_btn.on_click(move |_, window, cx| {
            let cmd = ProjectCommand::SetTrackHpfHz {
                track_id: tid.clone(),
                hpf_hz: next_hpf,
            };
            cb(&cmd, window, cx);
        });
    }

    let valid_sc = valid_sidechain_sources(all_tracks, &track.id);
    let sc_disabled = valid_sc.is_empty() && track.sidechain.is_none();
    let sc_label = format_sidechain_label(all_tracks, track.sidechain.as_ref());
    let next_sc = next_acyclic_sidechain_route(all_tracks, track);

    let mut sc_btn = StudioButton::new(
        SharedString::from(format!("mixer-sc-{track_idx}")),
        sc_label,
    )
    .size(StudioButtonSize::Compact)
    .active(track.sidechain.is_some())
    .disabled(sc_disabled)
    .variant(if track.sidechain.is_some() {
        StudioButtonVariant::ToggleActive
    } else {
        StudioButtonVariant::Ghost
    });
    if let Some(sel) = mixer_sidechain_selector(track_idx) {
        sc_btn = sc_btn.debug_selector(sel);
    }
    if let (Some(cb), false) = (shared_cmd, sc_disabled) {
        let cb = Arc::clone(cb);
        let tid = track.id.clone();
        sc_btn = sc_btn.on_click(move |_, window, cx| {
            let cmd = ProjectCommand::SetTrackSidechain {
                track_id: tid.clone(),
                sidechain: next_sc.clone(),
            };
            cb(&cmd, window, cx);
        });
    }

    let mut pan_knob = RotaryKnob::new(
        SharedString::from(format!("mixer-pan-{track_idx}")),
        "Pan",
        RotaryKnob::pan_to_normalized(track.pan).get(),
    )
    .bipolar(true)
    .default_value(0.5)
    .diameter(px(22.0));
    if let Some(sel) = mixer_pan_selector(track_idx) {
        pan_knob = pan_knob.debug_selector(sel);
    }
    if let Some(cb) = shared_cmd {
        let cb = Arc::clone(cb);
        let tid = track.id.clone();
        pan_knob = pan_knob.on_change(move |next_norm, window, cx| {
            let pan = round_norm_f32(RotaryKnob::normalized_to_pan(*next_norm));
            let cmd = ProjectCommand::SetTrackPan {
                track_id: tid.clone(),
                pan,
            };
            cb(&cmd, window, cx);
        });
    }

    let mut fader = Fader::from_db(
        SharedString::from(format!("mixer-fader-{track_idx}")),
        track.gain_db,
    )
    .length(px(64.0))
    .thickness(px(16.0))
    .show_readout(false);
    if let Some(sel) = mixer_fader_selector(track_idx) {
        fader = fader.debug_selector(sel);
    }
    if let Some(cb) = shared_cmd {
        let cb = Arc::clone(cb);
        let tid = track.id.clone();
        fader = fader.on_change(move |evt, window, cx| {
            let cmd = ProjectCommand::SetTrackGainDb {
                track_id: tid.clone(),
                gain_db: evt.gain_db,
            };
            cb(&cmd, window, cx);
        });
    }

    let meter = PeakMeter::from_telemetry(
        SharedString::from(format!("mixer-meter-{track_idx}")),
        telemetry,
        track_idx,
    )
    .w(px(10.0))
    .h(px(64.0));

    let gain_label = SharedString::from(format_gain_db(track.gain_db));

    let mut strip = div()
        .id(SharedString::from(format!(
            "mixer-channel-strip-{track_idx}"
        )))
        .flex()
        .flex_col()
        .items_center()
        .justify_between()
        .w(px(124.0))
        .flex_shrink_0()
        .gap(px(2.0))
        .p(px(4.0))
        .rounded(px(5.0))
        .bg(if is_selected {
            theme.panel_active
        } else {
            theme.surface_elevated
        })
        .border_1()
        .border_color(track_strip_border_color(is_clipping, is_selected, theme))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(4.0))
                .child(select_btn)
                .child(badge),
        );

    if is_clipping || is_masking {
        let mut warnings_row = div().flex().items_center().justify_center().gap(px(4.0));
        if is_clipping {
            let mut clip_badge = div()
                .id(SharedString::from(format!(
                    "mixer-strip-clip-badge-{track_idx}"
                )))
                .px(px(4.0))
                .py(px(1.0))
                .rounded(px(3.0))
                .bg(theme.surface_input)
                .border_1()
                .border_color(theme.accent_danger)
                .text_size(px(8.5))
                .text_color(theme.accent_danger)
                .child("CLIP");
            if let Some(sel) = mixer_clip_badge_selector(track_idx) {
                clip_badge = clip_badge.debug_selector(move || sel.to_owned());
            }
            warnings_row = warnings_row.child(clip_badge);
        }
        if is_masking {
            let mut mask_badge = div()
                .id(SharedString::from(format!(
                    "mixer-strip-mask-badge-{track_idx}"
                )))
                .px(px(4.0))
                .py(px(1.0))
                .rounded(px(3.0))
                .bg(theme.surface_input)
                .border_1()
                .border_color(theme.accent_solo)
                .text_size(px(8.5))
                .text_color(theme.accent_solo)
                .child("LOW-END");
            if let Some(sel) = mixer_masking_badge_selector(track_idx) {
                mask_badge = mask_badge.debug_selector(move || sel.to_owned());
            }
            warnings_row = warnings_row.child(mask_badge);
        }
        strip = strip.child(warnings_row);
    }

    strip = strip
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(3.0))
                .child(mute_btn)
                .child(solo_btn)
                .child(hpf_btn),
        )
        .child(sc_btn)
        .child(pan_knob)
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(fader)
                .child(meter),
        )
        .child(
            div()
                .text_size(px(10.0))
                .text_color(theme.text_secondary)
                .child(gain_label),
        );

    if let Some(sel) = mixer_strip_selector(track_idx) {
        strip = strip.debug_selector(move || sel.to_owned());
    }

    strip
}

fn render_master_strip(
    snapshot: &SessionViewSnapshot,
    telemetry: Arc<dyn RealtimeTelemetryReader>,
    shared_cmd: Option<&Arc<CommandCallback>>,
    theme: &StudioTheme,
) -> gpui::Stateful<gpui::Div> {
    let ceiling_dbtp = snapshot.master.limiter_ceiling_dbtp;
    let master_gain_db = snapshot.master.gain_db;

    let mut ceil_down_btn = StudioButton::new("mixer-master-ceil-down", "-")
        .size(StudioButtonSize::Compact)
        .debug_selector(MIXER_MASTER_CEILING_DOWN_SELECTOR);
    if let Some(cb) = shared_cmd {
        let cb = Arc::clone(cb);
        let next = step_master_ceiling_dbtp(ceiling_dbtp, -0.5);
        ceil_down_btn = ceil_down_btn.on_click(move |_, window, cx| {
            let cmd = ProjectCommand::SetMasterLimiterCeilingDbtp(next);
            cb(&cmd, window, cx);
        });
    }

    let mut ceil_cycle_btn = StudioButton::new(
        "mixer-master-ceil-cycle",
        SharedString::from(format!("Ceil {ceiling_dbtp:.1} dBTP")),
    )
    .size(StudioButtonSize::Compact)
    .variant(StudioButtonVariant::Ghost)
    .debug_selector(MIXER_MASTER_CEILING_CYCLE_SELECTOR);
    if let Some(cb) = shared_cmd {
        let cb = Arc::clone(cb);
        let next = next_master_ceiling_preset_dbtp(ceiling_dbtp);
        ceil_cycle_btn = ceil_cycle_btn.on_click(move |_, window, cx| {
            let cmd = ProjectCommand::SetMasterLimiterCeilingDbtp(next);
            cb(&cmd, window, cx);
        });
    }

    let mut ceil_up_btn = StudioButton::new("mixer-master-ceil-up", "+")
        .size(StudioButtonSize::Compact)
        .debug_selector(MIXER_MASTER_CEILING_UP_SELECTOR);
    if let Some(cb) = shared_cmd {
        let cb = Arc::clone(cb);
        let next = step_master_ceiling_dbtp(ceiling_dbtp, 0.5);
        ceil_up_btn = ceil_up_btn.on_click(move |_, window, cx| {
            let cmd = ProjectCommand::SetMasterLimiterCeilingDbtp(next);
            cb(&cmd, window, cx);
        });
    }

    let mut master_fader = Fader::from_db("mixer-master-fader", master_gain_db)
        .length(px(80.0))
        .thickness(px(18.0))
        .show_readout(false)
        .debug_selector(MIXER_MASTER_FADER_SELECTOR);
    if let Some(cb) = shared_cmd {
        let cb = Arc::clone(cb);
        master_fader = master_fader.on_change(move |evt, window, cx| {
            let cmd = ProjectCommand::SetMasterGainDb(evt.gain_db);
            cb(&cmd, window, cx);
        });
    }

    let master_reader: Arc<dyn RealtimeTelemetryReader> =
        Arc::new(MasterTelemetryMeterView(telemetry));
    let master_meter = PeakMeter::from_telemetry("mixer-master-meter", master_reader, 0)
        .w(px(12.0))
        .h(px(80.0));

    let master_clip_label = snapshot
        .pending_diff
        .as_deref()
        .and_then(format_master_clip_badge_label);
    let has_master_warning = master_clip_label.is_some();

    let mut master_strip = div()
        .id("mixer-master-strip")
        .debug_selector(|| MIXER_MASTER_STRIP_SELECTOR.to_owned())
        .flex()
        .flex_col()
        .items_center()
        .justify_between()
        .w(px(148.0))
        .flex_shrink_0()
        .gap(px(3.0))
        .p(px(6.0))
        .rounded(px(5.0))
        .bg(theme.surface_chrome)
        .border_1()
        .border_color(master_strip_border_color(has_master_warning, theme))
        .child(
            div()
                .text_size(px(11.0))
                .text_color(theme.text_primary)
                .child("MASTER BUS"),
        )
        .child(
            div()
                .px(px(5.0))
                .py(px(1.0))
                .rounded(px(3.0))
                .bg(theme.panel_active)
                .text_size(px(9.0))
                .text_color(theme.accent_play)
                .child("TRUE PEAK LIMITER"),
        );

    if let Some(label) = master_clip_label {
        master_strip = master_strip.child(
            div()
                .id(MIXER_MASTER_CLIP_BADGE_SELECTOR)
                .debug_selector(|| MIXER_MASTER_CLIP_BADGE_SELECTOR.to_owned())
                .px(px(5.0))
                .py(px(1.0))
                .rounded(px(3.0))
                .bg(theme.surface_input)
                .border_1()
                .border_color(theme.accent_danger)
                .text_size(px(9.0))
                .text_color(theme.accent_danger)
                .child(label),
        );
    }

    master_strip
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(2.0))
                .child(ceil_down_btn)
                .child(ceil_cycle_btn)
                .child(ceil_up_btn),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(10.0))
                .child(master_fader)
                .child(master_meter),
        )
        .child(
            div()
                .text_size(px(10.0))
                .text_color(theme.text_secondary)
                .child(SharedString::from(format_gain_db(master_gain_db))),
        )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use isor_core::RevisionId;
    use isor_protocol::{MusicalDiffSummary, TRUE_PEAK_WARNING_THRESHOLD_DBTP};
    use isor_ui_kit::StudioTheme;

    use super::{
        format_master_clip_badge_label, master_strip_border_color, track_strip_border_color,
    };

    fn diff_with(true_peak_dbtp: Option<f32>, clipped_samples: u64) -> MusicalDiffSummary {
        MusicalDiffSummary {
            base_revision: RevisionId::new(1),
            preview_revision: RevisionId::new(2),
            summary: Arc::from("Mix check"),
            integrated_lufs: Some(-14.0),
            true_peak_dbtp,
            clipped_samples,
            base_integrated_lufs: None,
            base_true_peak_dbtp: None,
            low_end_masking_count: 0,
            low_end_masking_summary: None,
            clipping_tracks: Vec::new(),
            masking_tracks: Vec::new(),
        }
    }

    #[test]
    fn strip_and_master_border_colors_prioritize_clipping_accent() {
        let theme = StudioTheme::dark_metal();
        assert_eq!(
            track_strip_border_color(true, false, &theme),
            theme.accent_danger
        );
        assert_eq!(
            track_strip_border_color(true, true, &theme),
            theme.accent_danger
        );
        assert_eq!(
            track_strip_border_color(false, true, &theme),
            theme.border_focus
        );
        assert_eq!(
            track_strip_border_color(false, false, &theme),
            theme.border_subtle
        );
        assert_eq!(master_strip_border_color(true, &theme), theme.accent_danger);
        assert_eq!(
            master_strip_border_color(false, &theme),
            theme.border_strong
        );
    }

    #[test]
    fn master_clip_badge_label_respects_threshold_and_clipped_samples() {
        let clean = diff_with(Some(TRUE_PEAK_WARNING_THRESHOLD_DBTP), 0);
        assert_eq!(format_master_clip_badge_label(&clean), None);

        let tp_only = diff_with(Some(-0.2), 0);
        assert_eq!(format_master_clip_badge_label(&tp_only), Some("TP!"));

        let clip_only = diff_with(Some(-1.0), 4);
        assert_eq!(format_master_clip_badge_label(&clip_only), Some("CLIP"));

        let both = diff_with(Some(0.4), 12);
        assert_eq!(format_master_clip_badge_label(&both), Some("TP! CLIP"));
    }
}
