//! Zone 3 Tab 2 — 8-Knob Smart Macro Rack & Horizontal Core Device Chain (`MacroRackView`).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use gpui::prelude::*;
use gpui::{App, CursorStyle, ElementId, SharedString, Window, div, px};
use isor_core::{CoreError, DeviceId, Pitch, TrackId};
use isor_protocol::{
    CoreFxKind, CoreInstrumentKind, CoreRackSpec, DEFAULT_AUDITION_GAIN_DB,
    DEFAULT_DRUM_PAD_LABELS, DRUM_PAD_BASE_MIDI_NOTE, DRUM_PAD_COUNT, DelaySyncDivision,
    LiveMidiMessage, LiveMidiSource, MidiChannel, ProjectCommand, RESERVED_INSTRUMENT_DEVICE_ID,
    RackFxKind, RackFxSpec, RackInstrumentKind, RackInstrumentSpec, RackParamDescriptor,
    SampleDragPayload, TrackKind, TrackSnapshot, round_norm_f64,
};
use isor_ui_kit::{
    NormalizedValue, RotaryKnob, StudioButton, StudioButtonSize, StudioButtonVariant, StudioTheme,
};

use crate::selectors::{
    DRUM_PAD_GRID_SELECTOR, INSTRUMENT_CARD_SELECTOR, MACRO_RACK_EMPTY_SELECTOR,
    MACRO_RACK_ROOT_SELECTOR, add_fx_selector, drum_pad_audition_selector, drum_pad_cell_selector,
    drum_pad_clear_selector, fx_bypass_selector, fx_card_selector, fx_delay_div_selector,
    fx_move_left_selector, fx_move_right_selector, fx_param_knob_selector, fx_remove_selector,
    instrument_param_knob_selector, instrument_select_selector, macro_knob_selector,
};

type CommandCallback = Box<dyn Fn(&ProjectCommand, &mut Window, &mut App) + 'static>;

/// Canonical `CoreFxKind::ChorusDelay` parameter key controlling [`DelaySyncDivision`].
pub const CHORUS_DELAY_SYNC_PARAM_KEY: &str = "note_div";

/// Default 7-bit MIDI velocity emitted when auditioning an unbound default `IsorDrum` studio pad.
pub const DEFAULT_DRUM_PAD_AUDITION_VELOCITY: u8 = 108;

static DRUM_FEATURED_KEYS: [&str; 6] = [
    "punch",
    "decay_scale",
    "pitch_semi",
    "lpf_hz",
    "hpf_hz",
    "level_db",
];
static KEYS_FEATURED_KEYS: [&str; 6] = [
    "tine_bell",
    "brightness",
    "tremolo_depth",
    "tremolo_rate_hz",
    "release_ms",
    "level_db",
];
static POLY_FEATURED_KEYS: [&str; 6] = [
    "cutoff_hz",
    "resonance",
    "filter_env_amt",
    "sub_level",
    "unison_detune",
    "level_db",
];
static LOOP_FEATURED_KEYS: [&str; 6] = [
    "source_bpm",
    "pitch_semi",
    "start_norm",
    "end_norm",
    "lpf_hz",
    "level_db",
];

static EQ4_FEATURED_KEYS: [&str; 6] = [
    "hp_hz",
    "low_gain_db",
    "mid1_gain_db",
    "mid2_gain_db",
    "high_gain_db",
    "output_db",
];
static COMP_FEATURED_KEYS: [&str; 6] = [
    "threshold_db",
    "ratio",
    "attack_ms",
    "release_ms",
    "makeup_db",
    "mix",
];
static SAT_FEATURED_KEYS: [&str; 5] = ["drive", "asymmetry", "tone", "output_db", "mix"];
static DELAY_FEATURED_KEYS: [&str; 5] = [
    "feedback",
    "feedback_cut_hz",
    "chorus_rate_hz",
    "chorus_depth",
    "mix",
];
static REVERB_FEATURED_KEYS: [&str; 6] =
    ["pre_delay_ms", "size", "decay", "damping", "width", "mix"];

/// Resolves the featured canonical parameter descriptors rendered on the Instrument Card for `kind`.
#[must_use]
pub fn featured_instrument_params(kind: CoreInstrumentKind) -> Vec<&'static RackParamDescriptor> {
    let keys: &[&str] = match kind {
        CoreInstrumentKind::Drum => &DRUM_FEATURED_KEYS,
        CoreInstrumentKind::Keys => &KEYS_FEATURED_KEYS,
        CoreInstrumentKind::Poly => &POLY_FEATURED_KEYS,
        CoreInstrumentKind::Loop => &LOOP_FEATURED_KEYS,
    };
    keys.iter()
        .filter_map(|k| kind.param_descriptor(k))
        .collect()
}

/// Resolves the featured canonical knob descriptors rendered on an FX Card for `kind`.
///
/// Note: `CoreFxKind::ChorusDelay`'s `"note_div"` sync parameter is rendered via dedicated
/// `1/4`, `1/8D`, and `1/16` [`DelaySyncDivision`] buttons above the FX parameter knobs.
#[must_use]
pub fn featured_fx_params(kind: CoreFxKind) -> Vec<&'static RackParamDescriptor> {
    let keys: &[&str] = match kind {
        CoreFxKind::ParametricEq4 => &EQ4_FEATURED_KEYS,
        CoreFxKind::SidechainComp => &COMP_FEATURED_KEYS,
        CoreFxKind::TapeSaturator => &SAT_FEATURED_KEYS,
        CoreFxKind::ChorusDelay => &DELAY_FEATURED_KEYS,
        CoreFxKind::LushReverb => &REVERB_FEATURED_KEYS,
    };
    keys.iter()
        .filter_map(|k| kind.param_descriptor(k))
        .collect()
}

/// Computes a deterministic unique [`DeviceId`] not yet present in `rack.fx_chain` (and never `"instrument"`).
pub fn next_unique_fx_device_id(
    rack: &CoreRackSpec,
    kind: CoreFxKind,
) -> Result<DeviceId, CoreError> {
    let prefix = match kind {
        CoreFxKind::ParametricEq4 => "fx_eq4",
        CoreFxKind::SidechainComp => "fx_comp",
        CoreFxKind::TapeSaturator => "fx_sat",
        CoreFxKind::ChorusDelay => "fx_delay",
        CoreFxKind::LushReverb => "fx_reverb",
    };
    let max_probe = rack.fx_chain.len().saturating_add(64);
    for idx in 1..=max_probe {
        let candidate = format!("{prefix}_{idx}");
        if candidate != RESERVED_INSTRUMENT_DEVICE_ID
            && !rack.fx_chain.iter().any(|fx| fx.id.as_str() == candidate)
        {
            return DeviceId::new(candidate);
        }
    }
    DeviceId::new(format!("{prefix}_overflow"))
}

/// Formats a compact parameter value readout with optional unit for device knobs.
#[must_use]
pub fn format_rack_param_value(desc: &RackParamDescriptor, value: f64) -> String {
    let clamped = desc.clamp_value(value);
    if desc.unit == "Hz" {
        if clamped >= 1_000.0 {
            format!("{:.1}kHz", clamped / 1_000.0)
        } else {
            format!("{clamped:.0}Hz")
        }
    } else if desc.unit == "ms" || desc.unit == "BPM" || desc.unit == "ct" {
        format!("{clamped:.0}{}", desc.unit)
    } else if desc.unit == "dB" || desc.unit == "st" || desc.unit == "s" {
        format!("{clamped:+.1}{}", desc.unit)
    } else if desc.unit == ":1" || desc.unit == "x" {
        format!("{clamped:.1}{}", desc.unit)
    } else {
        format!("{:.0}%", desc.normalize(clamped) * 100.0)
    }
}

fn short_fx_add_label(kind: CoreFxKind) -> &'static str {
    match kind {
        CoreFxKind::ParametricEq4 => "+ EQ 4",
        CoreFxKind::SidechainComp => "+ Comp",
        CoreFxKind::TapeSaturator => "+ Tape Sat",
        CoreFxKind::ChorusDelay => "+ Chorus Delay",
        CoreFxKind::LushReverb => "+ Lush Reverb",
    }
}

fn track_kind_badge(kind: TrackKind) -> &'static str {
    match kind {
        TrackKind::Midi => "MIDI",
        TrackKind::Audio => "AUDIO",
        TrackKind::Bus => "BUS",
    }
}

/// Formats the 1-indexed pad number and MIDI note label for `IsorDrum` pad `0..16` (e.g., `"01 / C2"`).
#[must_use]
pub fn drum_pad_midi_note_label(pad: usize) -> String {
    let pad_num = pad.saturating_add(1);
    if pad < DRUM_PAD_COUNT
        && let Ok(pad_u8) = u8::try_from(pad)
        && let Ok(pitch) = Pitch::from_midi(DRUM_PAD_BASE_MIDI_NOTE.saturating_add(pad_u8))
    {
        format!("{pad_num:02} / {pitch}")
    } else {
        format!("{pad_num:02} / --")
    }
}

/// Returns the active display name for `IsorDrum` pad `0..16`: the bound custom sample name
/// when present, or the default `StudioDrumKit` label otherwise.
#[must_use]
pub fn drum_pad_display_label(rack: &CoreRackSpec, pad: usize) -> String {
    if let Ok(pad_u8) = u8::try_from(pad)
        && let Some(binding) = rack.instrument.drum_pad_samples.get(&pad_u8)
    {
        return binding.display_name().to_owned();
    }
    DEFAULT_DRUM_PAD_LABELS
        .get(pad)
        .copied()
        .unwrap_or("Pad")
        .to_owned()
}

/// Zone 3 Tab 2 stateless GPUI component rendering the selected track's 8-Knob Smart Macro Rack
/// and horizontal Core Instrument + Core FX chain strip.
#[derive(IntoElement)]
pub struct MacroRackView {
    id: ElementId,
    track: Option<Arc<TrackSnapshot>>,
    root_selector: &'static str,
    on_command: Option<CommandCallback>,
}

impl MacroRackView {
    #[must_use]
    pub fn new(id: impl Into<ElementId>, track: Option<Arc<TrackSnapshot>>) -> Self {
        Self {
            id: id.into(),
            track,
            root_selector: MACRO_RACK_ROOT_SELECTOR,
            on_command: None,
        }
    }

    #[must_use]
    pub fn debug_selector(mut self, selector: &'static str) -> Self {
        self.root_selector = selector;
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
}

impl RenderOnce for MacroRackView {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = StudioTheme::global_or_default(cx);
        let root_sel = self.root_selector;
        let shared_cb: Option<Arc<CommandCallback>> = self.on_command.map(Arc::new);

        let Some(track) = self.track else {
            return div()
                .id(self.id)
                .debug_selector(move || root_sel.to_owned())
                .flex()
                .flex_col()
                .size_full()
                .p(px(12.0))
                .bg(theme.panel_primary)
                .child(
                    div()
                        .id("macro-rack-empty-banner")
                        .debug_selector(|| MACRO_RACK_EMPTY_SELECTOR.to_owned())
                        .flex()
                        .items_center()
                        .justify_center()
                        .size_full()
                        .rounded(px(6.0))
                        .border_1()
                        .border_color(theme.border_subtle)
                        .bg(theme.surface_elevated)
                        .text_size(px(12.0))
                        .text_color(theme.text_muted)
                        .child("No Track Selected — Select a track to edit its 8-Knob Smart Macro Rack & Device Chain."),
                );
        };

        let rack = track.resolved_rack();
        let track_id = track.id.clone();

        // 1. Top Header: Track + Active Instrument Badge + 4 CoreInstrumentKind Quick Switchers + Quick-Add FX Palette
        let header = render_header(&track, &rack, &track_id, shared_cb.as_ref(), &theme);

        // 2. 8-Knob Smart Macro Bank (Slots 1..=8)
        let macro_bank = render_macro_bank(&rack, &track_id, shared_cb.as_ref(), &theme);

        // 3. Horizontal Device Chain Strip (Instrument Card -> FX Cards [0..k])
        let device_strip = render_device_chain(&rack, &track_id, shared_cb.as_ref(), &theme);

        div()
            .id(self.id)
            .debug_selector(move || root_sel.to_owned())
            .flex()
            .flex_col()
            .size_full()
            .gap(px(4.0))
            .p(px(4.0))
            .bg(theme.panel_primary)
            .overflow_hidden()
            .child(header)
            .child(macro_bank)
            .child(device_strip)
    }
}

fn render_header(
    track: &TrackSnapshot,
    rack: &CoreRackSpec,
    track_id: &TrackId,
    shared_cb: Option<&Arc<CommandCallback>>,
    theme: &StudioTheme,
) -> gpui::Div {
    let active_core_inst = rack.instrument.kind.as_core();
    let active_inst_badge = match &rack.instrument.kind {
        RackInstrumentKind::Core(core) => SharedString::from(core.display_name()),
        RackInstrumentKind::ExternalPlugin(plugin_id) => {
            SharedString::from(format!("EXT {}", plugin_id))
        }
    };

    let mut left_info = div()
        .flex()
        .items_center()
        .gap(px(6.0))
        .child(
            div()
                .text_size(px(12.0))
                .text_color(theme.text_primary)
                .child(SharedString::from(track.name.to_string())),
        )
        .child(
            div()
                .px(px(5.0))
                .py(px(1.0))
                .rounded(px(3.0))
                .bg(theme.surface_elevated)
                .border_1()
                .border_color(theme.border_subtle)
                .text_size(px(10.0))
                .text_color(theme.text_secondary)
                .child(track_kind_badge(track.kind)),
        )
        .child(
            div()
                .px(px(6.0))
                .py(px(1.0))
                .rounded(px(3.0))
                .bg(theme.panel_active)
                .border_1()
                .border_color(theme.border_strong)
                .text_size(px(10.0))
                .text_color(theme.accent_primary)
                .child(active_inst_badge),
        );

    if let Some(ref preset) = rack.instrument.preset {
        left_info = left_info.child(
            div()
                .px(px(6.0))
                .py(px(1.0))
                .rounded(px(3.0))
                .bg(theme.surface_input)
                .text_size(px(10.0))
                .text_color(theme.text_secondary)
                .child(SharedString::from(format!("Preset: {preset}"))),
        );
    }

    let mut inst_buttons = div().flex().items_center().gap(px(4.0));
    for kind in CoreInstrumentKind::ALL {
        let is_active = active_core_inst == Some(kind);
        let selector = instrument_select_selector(kind);
        let mut btn = StudioButton::new(selector, kind.display_name())
            .size(StudioButtonSize::Compact)
            .active(is_active)
            .variant(if is_active {
                StudioButtonVariant::ToggleActive
            } else {
                StudioButtonVariant::Neutral
            })
            .debug_selector(selector);

        if let Some(cb) = shared_cb {
            let cb = Arc::clone(cb);
            let tid = track_id.clone();
            btn = btn.on_click(move |_, window, cx| {
                let cmd = ProjectCommand::SetRackInstrument {
                    track_id: tid.clone(),
                    instrument: RackInstrumentSpec::core(kind),
                };
                cb(&cmd, window, cx);
            });
        }
        inst_buttons = inst_buttons.child(btn);
    }

    let mut fx_palette = div().flex().items_center().gap(px(4.0));
    for fx_kind in CoreFxKind::ALL {
        let selector = add_fx_selector(fx_kind);
        let next_fx_spec = next_unique_fx_device_id(rack, fx_kind).ok().and_then(|id| {
            RackFxSpec::new(id, RackFxKind::Core(fx_kind), true, BTreeMap::new()).ok()
        });
        let mut btn = StudioButton::new(selector, short_fx_add_label(fx_kind))
            .size(StudioButtonSize::Compact)
            .variant(StudioButtonVariant::Ghost)
            .disabled(next_fx_spec.is_none())
            .debug_selector(selector);

        if let (Some(cb), Some(fx_spec)) = (shared_cb, next_fx_spec) {
            let cb = Arc::clone(cb);
            let tid = track_id.clone();
            btn = btn.on_click(move |_, window, cx| {
                let cmd = ProjectCommand::AddRackFx {
                    track_id: tid.clone(),
                    fx: fx_spec.clone(),
                    index: None,
                };
                cb(&cmd, window, cx);
            });
        }
        fx_palette = fx_palette.child(btn);
    }

    div()
        .flex()
        .flex_wrap()
        .flex_shrink_0()
        .items_center()
        .justify_between()
        .gap(px(6.0))
        .px(px(6.0))
        .py(px(3.0))
        .rounded(px(5.0))
        .bg(theme.surface_chrome)
        .border_1()
        .border_color(theme.border_subtle)
        .child(left_info)
        .child(inst_buttons)
        .child(fx_palette)
}

fn render_macro_bank(
    rack: &CoreRackSpec,
    track_id: &TrackId,
    shared_cb: Option<&Arc<CommandCallback>>,
    theme: &StudioTheme,
) -> gpui::Div {
    let mut row = div()
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_between()
        .gap(px(4.0))
        .px(px(8.0))
        .py(px(3.0))
        .rounded(px(5.0))
        .bg(theme.panel_secondary)
        .border_1()
        .border_color(theme.border_subtle);

    for slot in 1_u8..=8_u8 {
        let (label, value) = rack.macro_value_or_default(slot);
        let target_count = rack
            .macro_for_slot(slot)
            .map_or(0, |binding| binding.targets.len());
        let norm_f32 = NormalizedValue::clamped(value as f32).get();
        let selector = macro_knob_selector(slot);

        let mut knob = RotaryKnob::new(
            SharedString::from(format!("macro-slot-knob-{slot}")),
            SharedString::from(label.to_string()),
            norm_f32,
        )
        .default_value(0.5)
        .diameter(px(24.0))
        .value_text(SharedString::from(format!("{value:.2}")));

        if let Some(sel) = selector {
            knob = knob.debug_selector(sel);
        }

        if let Some(cb) = shared_cb {
            let cb = Arc::clone(cb);
            let tid = track_id.clone();
            knob = knob.on_change(move |next_norm, window, cx| {
                let cmd = ProjectCommand::SetMacroValue {
                    track_id: tid.clone(),
                    slot,
                    value: round_norm_f64(f64::from(next_norm.get())),
                };
                cb(&cmd, window, cx);
            });
        }

        let badge_text = if target_count == 1 {
            SharedString::from("1 target")
        } else {
            SharedString::from(format!("{target_count} targets"))
        };

        let cell = div()
            .flex()
            .flex_col()
            .items_center()
            .gap(px(2.0))
            .px(px(4.0))
            .child(knob)
            .child(
                div()
                    .px(px(4.0))
                    .rounded(px(3.0))
                    .bg(theme.surface_elevated)
                    .text_size(px(9.0))
                    .text_color(if target_count > 0 {
                        theme.accent_primary
                    } else {
                        theme.text_muted
                    })
                    .child(badge_text),
            );
        row = row.child(cell);
    }

    row
}

fn render_device_chain(
    rack: &CoreRackSpec,
    track_id: &TrackId,
    shared_cb: Option<&Arc<CommandCallback>>,
    theme: &StudioTheme,
) -> gpui::Stateful<gpui::Div> {
    let mut strip = div()
        .id("macro-rack-device-chain-scroll")
        .flex()
        .flex_1()
        .min_h_0()
        .items_start()
        .gap(px(6.0))
        .overflow_scroll();

    strip = strip.child(render_instrument_card(rack, track_id, shared_cb, theme));

    let chain_len = rack.fx_chain.len();
    for (slot_idx, fx) in rack.fx_chain.iter().enumerate() {
        strip = strip.child(render_fx_card(
            rack, fx, slot_idx, chain_len, track_id, shared_cb, theme,
        ));
    }

    strip
}

fn render_instrument_card(
    rack: &CoreRackSpec,
    track_id: &TrackId,
    shared_cb: Option<&Arc<CommandCallback>>,
    theme: &StudioTheme,
) -> gpui::Stateful<gpui::Div> {
    let title = SharedString::from(rack.instrument.kind.display_name().to_owned());
    let effective_params = rack.effective_instrument_params();

    let mut header = div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(6.0))
        .child(
            div()
                .text_size(px(11.0))
                .text_color(theme.text_primary)
                .child(title),
        )
        .child(
            div()
                .px(px(4.0))
                .rounded(px(3.0))
                .bg(theme.panel_active)
                .text_size(px(9.0))
                .text_color(theme.accent_play)
                .child("INST"),
        );

    if let Some(ref preset) = rack.instrument.preset {
        header = header.child(
            div()
                .text_size(px(9.0))
                .text_color(theme.text_muted)
                .child(SharedString::from(preset.to_string())),
        );
    }

    let is_drum = rack.instrument.kind == RackInstrumentKind::Core(CoreInstrumentKind::Drum);
    let knob_diameter = if is_drum { px(16.0) } else { px(22.0) };
    let mut params_grid =
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(if is_drum { px(4.0) } else { px(6.0) });
    if let Some(core_kind) = rack.instrument.kind.as_core() {
        for (param_idx, desc) in featured_instrument_params(core_kind)
            .into_iter()
            .enumerate()
        {
            let current_val = rack
                .instrument
                .params
                .get(desc.key)
                .copied()
                .or_else(|| effective_params.get(desc.key).copied())
                .unwrap_or(desc.default);
            let norm_f32 = NormalizedValue::clamped(desc.normalize(current_val) as f32).get();
            let default_norm = NormalizedValue::clamped(desc.normalize(desc.default) as f32).get();

            let mut knob = RotaryKnob::new(
                SharedString::from(format!("inst-param-{param_idx}-{}", desc.key)),
                desc.label,
                norm_f32,
            )
            .default_value(default_norm)
            .diameter(knob_diameter)
            .value_text(SharedString::from(format_rack_param_value(
                desc,
                current_val,
            )));

            if let Some(sel) = instrument_param_knob_selector(param_idx) {
                knob = knob.debug_selector(sel);
            }

            if let Some(cb) = shared_cb {
                let cb = Arc::clone(cb);
                let tid = track_id.clone();
                let key = desc.key;
                let desc_copy = *desc;
                knob = knob.on_change(move |next_norm, window, cx| {
                    let physical =
                        round_norm_f64(desc_copy.denormalize(f64::from(next_norm.get())));
                    let cmd = ProjectCommand::SetRackInstrumentParam {
                        track_id: tid.clone(),
                        param: key.to_owned(),
                        value: physical,
                    };
                    cb(&cmd, window, cx);
                });
            }

            params_grid = params_grid.child(knob);
        }
    } else {
        params_grid = params_grid.child(
            div()
                .text_size(px(10.0))
                .text_color(theme.text_muted)
                .child("Floating OS Plugin Window (Out-of-Process Bridge)"),
        );
    }

    if is_drum {
        let custom_count = rack.instrument.drum_pad_samples.len();
        let pad_summary = if custom_count > 0 {
            SharedString::from(format!("{custom_count}/{DRUM_PAD_COUNT} custom"))
        } else {
            SharedString::from("16 Pads")
        };
        header = header.child(
            div()
                .px(px(4.0))
                .rounded(px(3.0))
                .bg(if custom_count > 0 {
                    theme.panel_active
                } else {
                    theme.surface_input
                })
                .text_size(px(9.0))
                .text_color(if custom_count > 0 {
                    theme.accent_primary
                } else {
                    theme.text_muted
                })
                .child(pad_summary),
        );

        let drum_grid = render_drum_pad_grid(rack, track_id, shared_cb, theme);
        let body = div()
            .flex()
            .items_start()
            .gap(px(6.0))
            .child(div().w(px(196.0)).flex_shrink_0().child(params_grid))
            .child(drum_grid);

        return div()
            .id("macro-rack-instrument-card")
            .debug_selector(|| INSTRUMENT_CARD_SELECTOR.to_owned())
            .flex()
            .flex_col()
            .w(px(756.0))
            .flex_shrink_0()
            .gap(px(2.0))
            .px(px(5.0))
            .py(px(3.0))
            .rounded(px(5.0))
            .bg(theme.surface_elevated)
            .border_1()
            .border_color(theme.border_strong)
            .child(header.h(px(14.0)))
            .child(body);
    }

    div()
        .id("macro-rack-instrument-card")
        .debug_selector(|| INSTRUMENT_CARD_SELECTOR.to_owned())
        .flex()
        .flex_col()
        .w(px(192.0))
        .flex_shrink_0()
        .gap(px(4.0))
        .p(px(6.0))
        .rounded(px(5.0))
        .bg(theme.surface_elevated)
        .border_1()
        .border_color(theme.border_strong)
        .child(header)
        .child(params_grid)
}

fn render_drum_pad_grid(
    rack: &CoreRackSpec,
    track_id: &TrackId,
    shared_cb: Option<&Arc<CommandCallback>>,
    theme: &StudioTheme,
) -> gpui::Stateful<gpui::Div> {
    const GRID_COLUMNS: usize = 4;
    const GRID_ROWS: usize = 4;

    let mut grid = div()
        .id("macro-rack-drum-pad-grid")
        .debug_selector(|| DRUM_PAD_GRID_SELECTOR.to_owned())
        .flex()
        .flex_col()
        .gap(px(2.0))
        .flex_shrink_0();

    for row_idx in 0..GRID_ROWS {
        let mut row = div().flex().items_center().gap(px(2.0));
        for col_idx in 0..GRID_COLUMNS {
            let pad = row_idx * GRID_COLUMNS + col_idx;
            row = row.child(render_drum_pad_cell(rack, pad, track_id, shared_cb, theme));
        }
        grid = grid.child(row);
    }

    grid
}

fn render_drum_pad_cell(
    rack: &CoreRackSpec,
    pad: usize,
    track_id: &TrackId,
    shared_cb: Option<&Arc<CommandCallback>>,
    theme: &StudioTheme,
) -> gpui::Stateful<gpui::Div> {
    let pad_u8 = u8::try_from(pad).unwrap_or(0);
    let binding = rack.instrument.drum_pad_samples.get(&pad_u8);
    let is_custom = binding.is_some();
    let midi_header = SharedString::from(drum_pad_midi_note_label(pad));
    let display_label = SharedString::from(drum_pad_display_label(rack, pad));

    let audition_bg = if is_custom {
        theme.accent_play
    } else {
        theme.surface_chrome
    };
    let audition_fg = if is_custom {
        theme.text_on_accent
    } else {
        theme.text_secondary
    };
    let audition_border = if is_custom {
        theme.accent_play
    } else {
        theme.border_strong
    };
    let audition_hover_bg = if is_custom {
        theme.accent_play
    } else {
        theme.panel_hover
    };

    let mut audition_btn = div()
        .id(SharedString::from(format!(
            "macro-rack-drum-pad-audition-btn-{pad}"
        )))
        .h(px(13.0))
        .px(px(3.5))
        .rounded(px(2.5))
        .border_1()
        .border_color(audition_border)
        .bg(audition_bg)
        .text_size(px(7.5))
        .text_color(audition_fg)
        .flex()
        .items_center()
        .justify_center()
        .cursor(CursorStyle::PointingHand)
        .hover(move |style| style.bg(audition_hover_bg))
        .child("▶");

    if let Some(sel) = drum_pad_audition_selector(pad) {
        audition_btn = audition_btn.debug_selector(move || sel.to_owned());
    }

    if let Some(cb) = shared_cb {
        let cb = Arc::clone(cb);
        let tid = track_id.clone();
        let bound_path = binding.map(|b| Arc::clone(&b.sample_path));
        audition_btn = audition_btn.on_click(move |_, window, cx| {
            if let Some(ref sample_path) = bound_path {
                let cmd = ProjectCommand::AuditionSample {
                    sample_id: None,
                    path: PathBuf::from(sample_path.as_ref()),
                    gain_db: DEFAULT_AUDITION_GAIN_DB,
                };
                cb(&cmd, window, cx);
            } else if let Ok(pitch) =
                Pitch::from_midi(DRUM_PAD_BASE_MIDI_NOTE.saturating_add(pad_u8))
            {
                let cmd = ProjectCommand::SendLiveMidi {
                    target_track_id: Some(tid.clone()),
                    message: LiveMidiMessage::NoteOn {
                        channel: MidiChannel::CH1,
                        pitch,
                        velocity: DEFAULT_DRUM_PAD_AUDITION_VELOCITY,
                    },
                    source: LiveMidiSource::ComputerKeyboard,
                };
                cb(&cmd, window, cx);
            }
        });
    }

    let mut controls = div()
        .flex()
        .items_center()
        .gap(px(2.0))
        .flex_shrink_0()
        .child(audition_btn);

    if is_custom {
        let danger_bg = theme.accent_danger;
        let danger_fg = theme.text_on_accent;
        let mut clear_btn = div()
            .id(SharedString::from(format!(
                "macro-rack-drum-pad-clear-btn-{pad}"
            )))
            .h(px(13.0))
            .px(px(3.5))
            .rounded(px(2.5))
            .border_1()
            .border_color(danger_bg)
            .bg(theme.surface_chrome)
            .text_size(px(7.5))
            .text_color(danger_bg)
            .flex()
            .items_center()
            .justify_center()
            .cursor(CursorStyle::PointingHand)
            .hover(move |style| style.bg(danger_bg).text_color(danger_fg))
            .child("x");

        if let Some(sel) = drum_pad_clear_selector(pad) {
            clear_btn = clear_btn.debug_selector(move || sel.to_owned());
        }

        if let Some(cb) = shared_cb {
            let cb = Arc::clone(cb);
            let tid = track_id.clone();
            clear_btn = clear_btn.on_click(move |_, window, cx| {
                let cmd = ProjectCommand::ClearDrumPadSample {
                    track_id: tid.clone(),
                    pad_index: pad_u8,
                };
                cb(&cmd, window, cx);
            });
        }

        controls = controls.child(clear_btn);
    }

    let mut info_row = div()
        .flex()
        .flex_1()
        .min_w_0()
        .items_center()
        .gap(px(3.0))
        .overflow_hidden()
        .child(
            div()
                .flex_shrink_0()
                .text_size(px(8.0))
                .text_color(if is_custom {
                    theme.text_secondary
                } else {
                    theme.text_muted
                })
                .whitespace_nowrap()
                .child(midi_header),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_size(px(9.0))
                .text_color(if is_custom {
                    theme.text_primary
                } else {
                    theme.text_secondary
                })
                .child(display_label),
        );

    if is_custom {
        info_row = info_row.child(
            div()
                .flex_shrink_0()
                .px(px(2.5))
                .rounded(px(2.0))
                .bg(theme.accent_primary)
                .text_size(px(7.0))
                .text_color(theme.text_on_accent)
                .child("CUSTOM"),
        );
    }

    let focus_border = theme.border_focus;
    let drag_hover_bg = theme.panel_hover;
    let mut cell = div()
        .id(SharedString::from(format!(
            "macro-rack-drum-pad-cell-{pad}"
        )))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .h(px(19.0))
        .w(px(134.0))
        .flex_shrink_0()
        .gap(px(3.0))
        .px(px(4.0))
        .rounded(px(3.0))
        .bg(if is_custom {
            theme.panel_active
        } else {
            theme.panel_secondary
        })
        .border_1()
        .border_color(if is_custom {
            theme.accent_primary
        } else {
            theme.border_subtle
        })
        .drag_over::<SampleDragPayload>(move |style, _, _, _| {
            style.border_color(focus_border).bg(drag_hover_bg)
        })
        .child(info_row)
        .child(controls);

    if let Some(sel) = drum_pad_cell_selector(pad) {
        cell = cell.debug_selector(move || sel.to_owned());
    }

    if let Some(cb) = shared_cb {
        let cb = Arc::clone(cb);
        let tid = track_id.clone();
        cell = cell.on_drop::<SampleDragPayload>(move |payload, window, cx| {
            if payload.path.as_os_str().is_empty() {
                return;
            }
            let sample_name = {
                let trimmed = payload.name.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_owned())
                }
            };
            let sample_sha256 = payload
                .sha256
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let cmd = ProjectCommand::SetDrumPadSample {
                track_id: tid.clone(),
                pad_index: pad_u8,
                sample_path: payload.path.clone(),
                sample_name,
                sample_sha256,
            };
            cb(&cmd, window, cx);
        });
    }

    cell
}

fn render_fx_card(
    rack: &CoreRackSpec,
    fx: &RackFxSpec,
    slot_idx: usize,
    chain_len: usize,
    track_id: &TrackId,
    shared_cb: Option<&Arc<CommandCallback>>,
    theme: &StudioTheme,
) -> gpui::Stateful<gpui::Div> {
    let effective_fx = rack.effective_fx_params(&fx.id);

    let mut bypass_btn = StudioButton::new(
        SharedString::from(format!("fx-bypass-{slot_idx}")),
        if fx.enabled { "ON" } else { "BYP" },
    )
    .size(StudioButtonSize::Compact)
    .active(fx.enabled)
    .variant(if fx.enabled {
        StudioButtonVariant::ToggleActive
    } else {
        StudioButtonVariant::Neutral
    });
    if let Some(sel) = fx_bypass_selector(slot_idx) {
        bypass_btn = bypass_btn.debug_selector(sel);
    }
    if let Some(cb) = shared_cb {
        let cb = Arc::clone(cb);
        let tid = track_id.clone();
        let dev_id = fx.id.clone();
        let next_enabled = !fx.enabled;
        bypass_btn = bypass_btn.on_click(move |_, window, cx| {
            let cmd = ProjectCommand::SetRackFxEnabled {
                track_id: tid.clone(),
                device_id: dev_id.clone(),
                enabled: next_enabled,
            };
            cb(&cmd, window, cx);
        });
    }

    let can_move_left = slot_idx > 0;
    let mut left_btn = StudioButton::new(SharedString::from(format!("fx-left-{slot_idx}")), "<")
        .size(StudioButtonSize::Compact)
        .disabled(!can_move_left);
    if let Some(sel) = fx_move_left_selector(slot_idx) {
        left_btn = left_btn.debug_selector(sel);
    }
    if let (Some(cb), true) = (shared_cb, can_move_left) {
        let cb = Arc::clone(cb);
        let tid = track_id.clone();
        let dev_id = fx.id.clone();
        let target_index = slot_idx - 1;
        left_btn = left_btn.on_click(move |_, window, cx| {
            let cmd = ProjectCommand::ReorderRackFx {
                track_id: tid.clone(),
                device_id: dev_id.clone(),
                target_index,
            };
            cb(&cmd, window, cx);
        });
    }

    let can_move_right = slot_idx + 1 < chain_len;
    let mut right_btn = StudioButton::new(SharedString::from(format!("fx-right-{slot_idx}")), ">")
        .size(StudioButtonSize::Compact)
        .disabled(!can_move_right);
    if let Some(sel) = fx_move_right_selector(slot_idx) {
        right_btn = right_btn.debug_selector(sel);
    }
    if let (Some(cb), true) = (shared_cb, can_move_right) {
        let cb = Arc::clone(cb);
        let tid = track_id.clone();
        let dev_id = fx.id.clone();
        let target_index = slot_idx + 1;
        right_btn = right_btn.on_click(move |_, window, cx| {
            let cmd = ProjectCommand::ReorderRackFx {
                track_id: tid.clone(),
                device_id: dev_id.clone(),
                target_index,
            };
            cb(&cmd, window, cx);
        });
    }

    let mut remove_btn =
        StudioButton::new(SharedString::from(format!("fx-remove-{slot_idx}")), "X")
            .size(StudioButtonSize::Compact)
            .variant(StudioButtonVariant::Danger);
    if let Some(sel) = fx_remove_selector(slot_idx) {
        remove_btn = remove_btn.debug_selector(sel);
    }
    if let Some(cb) = shared_cb {
        let cb = Arc::clone(cb);
        let tid = track_id.clone();
        let dev_id = fx.id.clone();
        remove_btn = remove_btn.on_click(move |_, window, cx| {
            let cmd = ProjectCommand::RemoveRackFx {
                track_id: tid.clone(),
                device_id: dev_id.clone(),
            };
            cb(&cmd, window, cx);
        });
    }

    let card_header = div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(4.0))
        .child(
            div()
                .text_size(px(11.0))
                .text_color(if fx.enabled {
                    theme.text_primary
                } else {
                    theme.text_muted
                })
                .child(SharedString::from(fx.kind.display_name().to_owned())),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(2.0))
                .child(bypass_btn)
                .child(left_btn)
                .child(right_btn)
                .child(remove_btn),
        );

    let mut body = div().flex().flex_col().gap(px(6.0));

    if let Some(core_fx) = fx.kind.as_core() {
        if core_fx == CoreFxKind::ChorusDelay {
            let raw_div = fx
                .params
                .get(CHORUS_DELAY_SYNC_PARAM_KEY)
                .copied()
                .or_else(|| {
                    effective_fx
                        .as_ref()
                        .and_then(|m| m.get(CHORUS_DELAY_SYNC_PARAM_KEY).copied())
                })
                .unwrap_or_else(|| DelaySyncDivision::DottedEighth.to_param_value());
            let active_div = DelaySyncDivision::from_param_value(raw_div);

            let mut div_row = div().flex().items_center().gap(px(4.0)).child(
                div()
                    .text_size(px(10.0))
                    .text_color(theme.text_secondary)
                    .child("Sync:"),
            );

            for division in DelaySyncDivision::ALL {
                let is_div_active = active_div == division;
                let mut div_btn = StudioButton::new(
                    SharedString::from(format!("fx-{slot_idx}-div-{}", division.label())),
                    division.label(),
                )
                .size(StudioButtonSize::Compact)
                .active(is_div_active)
                .variant(if is_div_active {
                    StudioButtonVariant::ToggleActive
                } else {
                    StudioButtonVariant::Neutral
                });

                if let Some(sel) = fx_delay_div_selector(slot_idx, division) {
                    div_btn = div_btn.debug_selector(sel);
                }

                if let Some(cb) = shared_cb {
                    let cb = Arc::clone(cb);
                    let tid = track_id.clone();
                    let dev_id = fx.id.clone();
                    div_btn = div_btn.on_click(move |_, window, cx| {
                        let cmd = ProjectCommand::SetRackFxParam {
                            track_id: tid.clone(),
                            device_id: dev_id.clone(),
                            param: CHORUS_DELAY_SYNC_PARAM_KEY.to_owned(),
                            value: division.to_param_value(),
                        };
                        cb(&cmd, window, cx);
                    });
                }

                div_row = div_row.child(div_btn);
            }
            body = body.child(div_row);
        }

        let mut knobs_row = div().flex().flex_wrap().items_center().gap(px(6.0));
        for (param_idx, desc) in featured_fx_params(core_fx).into_iter().enumerate() {
            let current_val = fx
                .params
                .get(desc.key)
                .copied()
                .or_else(|| effective_fx.as_ref().and_then(|m| m.get(desc.key).copied()))
                .unwrap_or(desc.default);
            let norm_f32 = NormalizedValue::clamped(desc.normalize(current_val) as f32).get();
            let default_norm = NormalizedValue::clamped(desc.normalize(desc.default) as f32).get();

            let mut knob = RotaryKnob::new(
                SharedString::from(format!("fx-{slot_idx}-param-{param_idx}-{}", desc.key)),
                desc.label,
                norm_f32,
            )
            .default_value(default_norm)
            .diameter(px(22.0))
            .disabled(!fx.enabled)
            .value_text(SharedString::from(format_rack_param_value(
                desc,
                current_val,
            )));

            if let Some(sel) = fx_param_knob_selector(slot_idx, param_idx) {
                knob = knob.debug_selector(sel);
            }

            if let Some(cb) = shared_cb {
                let cb = Arc::clone(cb);
                let tid = track_id.clone();
                let dev_id = fx.id.clone();
                let key = desc.key;
                let desc_copy = *desc;
                knob = knob.on_change(move |next_norm, window, cx| {
                    let physical =
                        round_norm_f64(desc_copy.denormalize(f64::from(next_norm.get())));
                    let cmd = ProjectCommand::SetRackFxParam {
                        track_id: tid.clone(),
                        device_id: dev_id.clone(),
                        param: key.to_owned(),
                        value: physical,
                    };
                    cb(&cmd, window, cx);
                });
            }

            knobs_row = knobs_row.child(knob);
        }
        body = body.child(knobs_row);
    } else {
        body = body.child(
            div()
                .text_size(px(10.0))
                .text_color(theme.text_muted)
                .child("External Plugin (Floating Bridge Window)"),
        );
    }

    let mut card = div()
        .id(SharedString::from(format!("macro-rack-fx-card-{slot_idx}")))
        .flex()
        .flex_col()
        .w(px(192.0))
        .flex_shrink_0()
        .gap(px(4.0))
        .p(px(6.0))
        .rounded(px(5.0))
        .bg(if fx.enabled {
            theme.surface_elevated
        } else {
            theme.panel_secondary
        })
        .border_1()
        .border_color(if fx.enabled {
            theme.border_strong
        } else {
            theme.border_subtle
        })
        .child(card_header)
        .child(body);

    if let Some(sel) = fx_card_selector(slot_idx) {
        card = card.debug_selector(move || sel.to_owned());
    }

    card
}
