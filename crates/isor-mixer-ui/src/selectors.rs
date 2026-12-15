//! Static `&'static str` debug selectors for `isor-mixer-ui` (`gpui 0.2.2` `VisualTestContext::debug_bounds`).
//!
//! All selectors are compile-time `'static` string literals (`0` heap leaks, `0` `Box::leak`).

use isor_protocol::{CoreFxKind, CoreInstrumentKind, DRUM_PAD_COUNT, DelaySyncDivision};

/// Root container selector for [`crate::MacroRackView`].
pub const MACRO_RACK_ROOT_SELECTOR: &str = "macro-rack-view";

/// Empty-state banner selector when no track is selected in [`crate::MacroRackView`].
pub const MACRO_RACK_EMPTY_SELECTOR: &str = "macro-rack-empty";

/// Primary instrument card container selector inside [`crate::MacroRackView`].
pub const INSTRUMENT_CARD_SELECTOR: &str = "macro-rack-instrument-card";

/// Maximum FX chain slots indexed by static test selectors (`0..16`).
pub const MAX_SELECTOR_FX_SLOTS: usize = 16;

/// Maximum per-device parameter knobs indexed by static test selectors (`0..8`).
pub const MAX_SELECTOR_DEVICE_PARAMS: usize = 8;

/// Maximum track mixer channel strips indexed by static test selectors (`0..16`).
pub const MAX_SELECTOR_TRACK_STRIPS: usize = 16;

/// Instrument selector button selectors for `CoreInstrumentKind::ALL`.
pub const INSTRUMENT_SELECT_DRUM_SELECTOR: &str = "macro-rack-inst-select-drum";
pub const INSTRUMENT_SELECT_KEYS_SELECTOR: &str = "macro-rack-inst-select-keys";
pub const INSTRUMENT_SELECT_POLY_SELECTOR: &str = "macro-rack-inst-select-poly";
pub const INSTRUMENT_SELECT_LOOP_SELECTOR: &str = "macro-rack-inst-select-loop";

/// Returns the static `debug_selector` for switching a track's instrument to `kind`.
#[must_use]
pub const fn instrument_select_selector(kind: CoreInstrumentKind) -> &'static str {
    match kind {
        CoreInstrumentKind::Drum => INSTRUMENT_SELECT_DRUM_SELECTOR,
        CoreInstrumentKind::Keys => INSTRUMENT_SELECT_KEYS_SELECTOR,
        CoreInstrumentKind::Poly => INSTRUMENT_SELECT_POLY_SELECTOR,
        CoreInstrumentKind::Loop => INSTRUMENT_SELECT_LOOP_SELECTOR,
    }
}

/// 8-Knob Smart Macro Bank selectors (`slots 1..=8`).
pub const MACRO_KNOB_SELECTORS: [&str; 8] = [
    "macro-rack-knob-1",
    "macro-rack-knob-2",
    "macro-rack-knob-3",
    "macro-rack-knob-4",
    "macro-rack-knob-5",
    "macro-rack-knob-6",
    "macro-rack-knob-7",
    "macro-rack-knob-8",
];

/// Returns the static `debug_selector` for 1-indexed Smart Macro slot `1..=8`.
#[must_use]
pub const fn macro_knob_selector(slot: u8) -> Option<&'static str> {
    if slot >= 1 && slot <= 8 {
        Some(MACRO_KNOB_SELECTORS[(slot - 1) as usize])
    } else {
        None
    }
}

/// Primary instrument card featured parameter knob selectors (`0..8`).
pub const INSTRUMENT_PARAM_KNOB_SELECTORS: [&str; MAX_SELECTOR_DEVICE_PARAMS] = [
    "macro-rack-inst-param-0",
    "macro-rack-inst-param-1",
    "macro-rack-inst-param-2",
    "macro-rack-inst-param-3",
    "macro-rack-inst-param-4",
    "macro-rack-inst-param-5",
    "macro-rack-inst-param-6",
    "macro-rack-inst-param-7",
];

/// Returns the static `debug_selector` for instrument parameter knob index `0..8`.
#[must_use]
pub const fn instrument_param_knob_selector(param_idx: usize) -> Option<&'static str> {
    if param_idx < MAX_SELECTOR_DEVICE_PARAMS {
        Some(INSTRUMENT_PARAM_KNOB_SELECTORS[param_idx])
    } else {
        None
    }
}

/// 16-pad `IsorDrum` grid container selector inside [`crate::MacroRackView`].
pub const DRUM_PAD_GRID_SELECTOR: &str = "macro-rack-drum-pad-grid";

/// 16-pad `IsorDrum` cell selectors (`0..16`, MIDI `36..=51`).
pub const DRUM_PAD_CELL_SELECTORS: [&str; DRUM_PAD_COUNT] = [
    "macro-rack-drum-pad-0",
    "macro-rack-drum-pad-1",
    "macro-rack-drum-pad-2",
    "macro-rack-drum-pad-3",
    "macro-rack-drum-pad-4",
    "macro-rack-drum-pad-5",
    "macro-rack-drum-pad-6",
    "macro-rack-drum-pad-7",
    "macro-rack-drum-pad-8",
    "macro-rack-drum-pad-9",
    "macro-rack-drum-pad-10",
    "macro-rack-drum-pad-11",
    "macro-rack-drum-pad-12",
    "macro-rack-drum-pad-13",
    "macro-rack-drum-pad-14",
    "macro-rack-drum-pad-15",
];

/// 16-pad `IsorDrum` quick-audition button selectors (`0..16`).
pub const DRUM_PAD_AUDITION_SELECTORS: [&str; DRUM_PAD_COUNT] = [
    "macro-rack-drum-pad-audition-0",
    "macro-rack-drum-pad-audition-1",
    "macro-rack-drum-pad-audition-2",
    "macro-rack-drum-pad-audition-3",
    "macro-rack-drum-pad-audition-4",
    "macro-rack-drum-pad-audition-5",
    "macro-rack-drum-pad-audition-6",
    "macro-rack-drum-pad-audition-7",
    "macro-rack-drum-pad-audition-8",
    "macro-rack-drum-pad-audition-9",
    "macro-rack-drum-pad-audition-10",
    "macro-rack-drum-pad-audition-11",
    "macro-rack-drum-pad-audition-12",
    "macro-rack-drum-pad-audition-13",
    "macro-rack-drum-pad-audition-14",
    "macro-rack-drum-pad-audition-15",
];

/// 16-pad `IsorDrum` revert-to-default clear button selectors (`0..16`).
pub const DRUM_PAD_CLEAR_SELECTORS: [&str; DRUM_PAD_COUNT] = [
    "macro-rack-drum-pad-clear-0",
    "macro-rack-drum-pad-clear-1",
    "macro-rack-drum-pad-clear-2",
    "macro-rack-drum-pad-clear-3",
    "macro-rack-drum-pad-clear-4",
    "macro-rack-drum-pad-clear-5",
    "macro-rack-drum-pad-clear-6",
    "macro-rack-drum-pad-clear-7",
    "macro-rack-drum-pad-clear-8",
    "macro-rack-drum-pad-clear-9",
    "macro-rack-drum-pad-clear-10",
    "macro-rack-drum-pad-clear-11",
    "macro-rack-drum-pad-clear-12",
    "macro-rack-drum-pad-clear-13",
    "macro-rack-drum-pad-clear-14",
    "macro-rack-drum-pad-clear-15",
];

/// Returns the static `debug_selector` for `IsorDrum` pad cell `0..16`.
#[must_use]
pub const fn drum_pad_cell_selector(pad: usize) -> Option<&'static str> {
    if pad < DRUM_PAD_COUNT {
        Some(DRUM_PAD_CELL_SELECTORS[pad])
    } else {
        None
    }
}

/// Returns the static `debug_selector` for `IsorDrum` pad audition button `0..16`.
#[must_use]
pub const fn drum_pad_audition_selector(pad: usize) -> Option<&'static str> {
    if pad < DRUM_PAD_COUNT {
        Some(DRUM_PAD_AUDITION_SELECTORS[pad])
    } else {
        None
    }
}

/// Returns the static `debug_selector` for `IsorDrum` pad revert-to-default button `0..16`.
#[must_use]
pub const fn drum_pad_clear_selector(pad: usize) -> Option<&'static str> {
    if pad < DRUM_PAD_COUNT {
        Some(DRUM_PAD_CLEAR_SELECTORS[pad])
    } else {
        None
    }
}

/// Quick-Add FX palette button selectors for `CoreFxKind::ALL`.
pub const ADD_FX_EQ4_SELECTOR: &str = "macro-rack-add-fx-eq4";
pub const ADD_FX_COMP_SELECTOR: &str = "macro-rack-add-fx-comp";
pub const ADD_FX_SAT_SELECTOR: &str = "macro-rack-add-fx-sat";
pub const ADD_FX_MOD_DELAY_SELECTOR: &str = "macro-rack-add-fx-mod-delay";
pub const ADD_FX_REVERB_SELECTOR: &str = "macro-rack-add-fx-reverb";

/// Returns the static `debug_selector` for quick-adding `kind` to the FX chain.
#[must_use]
pub const fn add_fx_selector(kind: CoreFxKind) -> &'static str {
    match kind {
        CoreFxKind::ParametricEq4 => ADD_FX_EQ4_SELECTOR,
        CoreFxKind::SidechainComp => ADD_FX_COMP_SELECTOR,
        CoreFxKind::TapeSaturator => ADD_FX_SAT_SELECTOR,
        CoreFxKind::ChorusDelay => ADD_FX_MOD_DELAY_SELECTOR,
        CoreFxKind::LushReverb => ADD_FX_REVERB_SELECTOR,
    }
}

pub const FX_CARD_SELECTORS: [&str; MAX_SELECTOR_FX_SLOTS] = [
    "macro-rack-fx-card-0",
    "macro-rack-fx-card-1",
    "macro-rack-fx-card-2",
    "macro-rack-fx-card-3",
    "macro-rack-fx-card-4",
    "macro-rack-fx-card-5",
    "macro-rack-fx-card-6",
    "macro-rack-fx-card-7",
    "macro-rack-fx-card-8",
    "macro-rack-fx-card-9",
    "macro-rack-fx-card-10",
    "macro-rack-fx-card-11",
    "macro-rack-fx-card-12",
    "macro-rack-fx-card-13",
    "macro-rack-fx-card-14",
    "macro-rack-fx-card-15",
];

pub const FX_BYPASS_SELECTORS: [&str; MAX_SELECTOR_FX_SLOTS] = [
    "macro-rack-fx-bypass-0",
    "macro-rack-fx-bypass-1",
    "macro-rack-fx-bypass-2",
    "macro-rack-fx-bypass-3",
    "macro-rack-fx-bypass-4",
    "macro-rack-fx-bypass-5",
    "macro-rack-fx-bypass-6",
    "macro-rack-fx-bypass-7",
    "macro-rack-fx-bypass-8",
    "macro-rack-fx-bypass-9",
    "macro-rack-fx-bypass-10",
    "macro-rack-fx-bypass-11",
    "macro-rack-fx-bypass-12",
    "macro-rack-fx-bypass-13",
    "macro-rack-fx-bypass-14",
    "macro-rack-fx-bypass-15",
];

pub const FX_MOVE_LEFT_SELECTORS: [&str; MAX_SELECTOR_FX_SLOTS] = [
    "macro-rack-fx-left-0",
    "macro-rack-fx-left-1",
    "macro-rack-fx-left-2",
    "macro-rack-fx-left-3",
    "macro-rack-fx-left-4",
    "macro-rack-fx-left-5",
    "macro-rack-fx-left-6",
    "macro-rack-fx-left-7",
    "macro-rack-fx-left-8",
    "macro-rack-fx-left-9",
    "macro-rack-fx-left-10",
    "macro-rack-fx-left-11",
    "macro-rack-fx-left-12",
    "macro-rack-fx-left-13",
    "macro-rack-fx-left-14",
    "macro-rack-fx-left-15",
];

pub const FX_MOVE_RIGHT_SELECTORS: [&str; MAX_SELECTOR_FX_SLOTS] = [
    "macro-rack-fx-right-0",
    "macro-rack-fx-right-1",
    "macro-rack-fx-right-2",
    "macro-rack-fx-right-3",
    "macro-rack-fx-right-4",
    "macro-rack-fx-right-5",
    "macro-rack-fx-right-6",
    "macro-rack-fx-right-7",
    "macro-rack-fx-right-8",
    "macro-rack-fx-right-9",
    "macro-rack-fx-right-10",
    "macro-rack-fx-right-11",
    "macro-rack-fx-right-12",
    "macro-rack-fx-right-13",
    "macro-rack-fx-right-14",
    "macro-rack-fx-right-15",
];

pub const FX_REMOVE_SELECTORS: [&str; MAX_SELECTOR_FX_SLOTS] = [
    "macro-rack-fx-remove-0",
    "macro-rack-fx-remove-1",
    "macro-rack-fx-remove-2",
    "macro-rack-fx-remove-3",
    "macro-rack-fx-remove-4",
    "macro-rack-fx-remove-5",
    "macro-rack-fx-remove-6",
    "macro-rack-fx-remove-7",
    "macro-rack-fx-remove-8",
    "macro-rack-fx-remove-9",
    "macro-rack-fx-remove-10",
    "macro-rack-fx-remove-11",
    "macro-rack-fx-remove-12",
    "macro-rack-fx-remove-13",
    "macro-rack-fx-remove-14",
    "macro-rack-fx-remove-15",
];

const FX_PARAM_KNOB_SELECTORS: [[&str; MAX_SELECTOR_DEVICE_PARAMS]; MAX_SELECTOR_FX_SLOTS] = [
    [
        "macro-rack-fx-0-param-0",
        "macro-rack-fx-0-param-1",
        "macro-rack-fx-0-param-2",
        "macro-rack-fx-0-param-3",
        "macro-rack-fx-0-param-4",
        "macro-rack-fx-0-param-5",
        "macro-rack-fx-0-param-6",
        "macro-rack-fx-0-param-7",
    ],
    [
        "macro-rack-fx-1-param-0",
        "macro-rack-fx-1-param-1",
        "macro-rack-fx-1-param-2",
        "macro-rack-fx-1-param-3",
        "macro-rack-fx-1-param-4",
        "macro-rack-fx-1-param-5",
        "macro-rack-fx-1-param-6",
        "macro-rack-fx-1-param-7",
    ],
    [
        "macro-rack-fx-2-param-0",
        "macro-rack-fx-2-param-1",
        "macro-rack-fx-2-param-2",
        "macro-rack-fx-2-param-3",
        "macro-rack-fx-2-param-4",
        "macro-rack-fx-2-param-5",
        "macro-rack-fx-2-param-6",
        "macro-rack-fx-2-param-7",
    ],
    [
        "macro-rack-fx-3-param-0",
        "macro-rack-fx-3-param-1",
        "macro-rack-fx-3-param-2",
        "macro-rack-fx-3-param-3",
        "macro-rack-fx-3-param-4",
        "macro-rack-fx-3-param-5",
        "macro-rack-fx-3-param-6",
        "macro-rack-fx-3-param-7",
    ],
    [
        "macro-rack-fx-4-param-0",
        "macro-rack-fx-4-param-1",
        "macro-rack-fx-4-param-2",
        "macro-rack-fx-4-param-3",
        "macro-rack-fx-4-param-4",
        "macro-rack-fx-4-param-5",
        "macro-rack-fx-4-param-6",
        "macro-rack-fx-4-param-7",
    ],
    [
        "macro-rack-fx-5-param-0",
        "macro-rack-fx-5-param-1",
        "macro-rack-fx-5-param-2",
        "macro-rack-fx-5-param-3",
        "macro-rack-fx-5-param-4",
        "macro-rack-fx-5-param-5",
        "macro-rack-fx-5-param-6",
        "macro-rack-fx-5-param-7",
    ],
    [
        "macro-rack-fx-6-param-0",
        "macro-rack-fx-6-param-1",
        "macro-rack-fx-6-param-2",
        "macro-rack-fx-6-param-3",
        "macro-rack-fx-6-param-4",
        "macro-rack-fx-6-param-5",
        "macro-rack-fx-6-param-6",
        "macro-rack-fx-6-param-7",
    ],
    [
        "macro-rack-fx-7-param-0",
        "macro-rack-fx-7-param-1",
        "macro-rack-fx-7-param-2",
        "macro-rack-fx-7-param-3",
        "macro-rack-fx-7-param-4",
        "macro-rack-fx-7-param-5",
        "macro-rack-fx-7-param-6",
        "macro-rack-fx-7-param-7",
    ],
    [
        "macro-rack-fx-8-param-0",
        "macro-rack-fx-8-param-1",
        "macro-rack-fx-8-param-2",
        "macro-rack-fx-8-param-3",
        "macro-rack-fx-8-param-4",
        "macro-rack-fx-8-param-5",
        "macro-rack-fx-8-param-6",
        "macro-rack-fx-8-param-7",
    ],
    [
        "macro-rack-fx-9-param-0",
        "macro-rack-fx-9-param-1",
        "macro-rack-fx-9-param-2",
        "macro-rack-fx-9-param-3",
        "macro-rack-fx-9-param-4",
        "macro-rack-fx-9-param-5",
        "macro-rack-fx-9-param-6",
        "macro-rack-fx-9-param-7",
    ],
    [
        "macro-rack-fx-10-param-0",
        "macro-rack-fx-10-param-1",
        "macro-rack-fx-10-param-2",
        "macro-rack-fx-10-param-3",
        "macro-rack-fx-10-param-4",
        "macro-rack-fx-10-param-5",
        "macro-rack-fx-10-param-6",
        "macro-rack-fx-10-param-7",
    ],
    [
        "macro-rack-fx-11-param-0",
        "macro-rack-fx-11-param-1",
        "macro-rack-fx-11-param-2",
        "macro-rack-fx-11-param-3",
        "macro-rack-fx-11-param-4",
        "macro-rack-fx-11-param-5",
        "macro-rack-fx-11-param-6",
        "macro-rack-fx-11-param-7",
    ],
    [
        "macro-rack-fx-12-param-0",
        "macro-rack-fx-12-param-1",
        "macro-rack-fx-12-param-2",
        "macro-rack-fx-12-param-3",
        "macro-rack-fx-12-param-4",
        "macro-rack-fx-12-param-5",
        "macro-rack-fx-12-param-6",
        "macro-rack-fx-12-param-7",
    ],
    [
        "macro-rack-fx-13-param-0",
        "macro-rack-fx-13-param-1",
        "macro-rack-fx-13-param-2",
        "macro-rack-fx-13-param-3",
        "macro-rack-fx-13-param-4",
        "macro-rack-fx-13-param-5",
        "macro-rack-fx-13-param-6",
        "macro-rack-fx-13-param-7",
    ],
    [
        "macro-rack-fx-14-param-0",
        "macro-rack-fx-14-param-1",
        "macro-rack-fx-14-param-2",
        "macro-rack-fx-14-param-3",
        "macro-rack-fx-14-param-4",
        "macro-rack-fx-14-param-5",
        "macro-rack-fx-14-param-6",
        "macro-rack-fx-14-param-7",
    ],
    [
        "macro-rack-fx-15-param-0",
        "macro-rack-fx-15-param-1",
        "macro-rack-fx-15-param-2",
        "macro-rack-fx-15-param-3",
        "macro-rack-fx-15-param-4",
        "macro-rack-fx-15-param-5",
        "macro-rack-fx-15-param-6",
        "macro-rack-fx-15-param-7",
    ],
];

const FX_DELAY_DIV_SELECTORS: [[&str; 3]; MAX_SELECTOR_FX_SLOTS] = [
    [
        "macro-rack-fx-0-div-quarter",
        "macro-rack-fx-0-div-dotted-eighth",
        "macro-rack-fx-0-div-sixteenth",
    ],
    [
        "macro-rack-fx-1-div-quarter",
        "macro-rack-fx-1-div-dotted-eighth",
        "macro-rack-fx-1-div-sixteenth",
    ],
    [
        "macro-rack-fx-2-div-quarter",
        "macro-rack-fx-2-div-dotted-eighth",
        "macro-rack-fx-2-div-sixteenth",
    ],
    [
        "macro-rack-fx-3-div-quarter",
        "macro-rack-fx-3-div-dotted-eighth",
        "macro-rack-fx-3-div-sixteenth",
    ],
    [
        "macro-rack-fx-4-div-quarter",
        "macro-rack-fx-4-div-dotted-eighth",
        "macro-rack-fx-4-div-sixteenth",
    ],
    [
        "macro-rack-fx-5-div-quarter",
        "macro-rack-fx-5-div-dotted-eighth",
        "macro-rack-fx-5-div-sixteenth",
    ],
    [
        "macro-rack-fx-6-div-quarter",
        "macro-rack-fx-6-div-dotted-eighth",
        "macro-rack-fx-6-div-sixteenth",
    ],
    [
        "macro-rack-fx-7-div-quarter",
        "macro-rack-fx-7-div-dotted-eighth",
        "macro-rack-fx-7-div-sixteenth",
    ],
    [
        "macro-rack-fx-8-div-quarter",
        "macro-rack-fx-8-div-dotted-eighth",
        "macro-rack-fx-8-div-sixteenth",
    ],
    [
        "macro-rack-fx-9-div-quarter",
        "macro-rack-fx-9-div-dotted-eighth",
        "macro-rack-fx-9-div-sixteenth",
    ],
    [
        "macro-rack-fx-10-div-quarter",
        "macro-rack-fx-10-div-dotted-eighth",
        "macro-rack-fx-10-div-sixteenth",
    ],
    [
        "macro-rack-fx-11-div-quarter",
        "macro-rack-fx-11-div-dotted-eighth",
        "macro-rack-fx-11-div-sixteenth",
    ],
    [
        "macro-rack-fx-12-div-quarter",
        "macro-rack-fx-12-div-dotted-eighth",
        "macro-rack-fx-12-div-sixteenth",
    ],
    [
        "macro-rack-fx-13-div-quarter",
        "macro-rack-fx-13-div-dotted-eighth",
        "macro-rack-fx-13-div-sixteenth",
    ],
    [
        "macro-rack-fx-14-div-quarter",
        "macro-rack-fx-14-div-dotted-eighth",
        "macro-rack-fx-14-div-sixteenth",
    ],
    [
        "macro-rack-fx-15-div-quarter",
        "macro-rack-fx-15-div-dotted-eighth",
        "macro-rack-fx-15-div-sixteenth",
    ],
];

#[must_use]
pub const fn fx_card_selector(slot_idx: usize) -> Option<&'static str> {
    if slot_idx < MAX_SELECTOR_FX_SLOTS {
        Some(FX_CARD_SELECTORS[slot_idx])
    } else {
        None
    }
}

#[must_use]
pub const fn fx_bypass_selector(slot_idx: usize) -> Option<&'static str> {
    if slot_idx < MAX_SELECTOR_FX_SLOTS {
        Some(FX_BYPASS_SELECTORS[slot_idx])
    } else {
        None
    }
}

#[must_use]
pub const fn fx_move_left_selector(slot_idx: usize) -> Option<&'static str> {
    if slot_idx < MAX_SELECTOR_FX_SLOTS {
        Some(FX_MOVE_LEFT_SELECTORS[slot_idx])
    } else {
        None
    }
}

#[must_use]
pub const fn fx_move_right_selector(slot_idx: usize) -> Option<&'static str> {
    if slot_idx < MAX_SELECTOR_FX_SLOTS {
        Some(FX_MOVE_RIGHT_SELECTORS[slot_idx])
    } else {
        None
    }
}

#[must_use]
pub const fn fx_remove_selector(slot_idx: usize) -> Option<&'static str> {
    if slot_idx < MAX_SELECTOR_FX_SLOTS {
        Some(FX_REMOVE_SELECTORS[slot_idx])
    } else {
        None
    }
}

#[must_use]
pub const fn fx_param_knob_selector(slot_idx: usize, param_idx: usize) -> Option<&'static str> {
    if slot_idx < MAX_SELECTOR_FX_SLOTS && param_idx < MAX_SELECTOR_DEVICE_PARAMS {
        Some(FX_PARAM_KNOB_SELECTORS[slot_idx][param_idx])
    } else {
        None
    }
}

#[must_use]
pub const fn fx_delay_div_selector(
    slot_idx: usize,
    division: DelaySyncDivision,
) -> Option<&'static str> {
    if slot_idx < MAX_SELECTOR_FX_SLOTS {
        let div_idx = match division {
            DelaySyncDivision::Quarter => 0,
            DelaySyncDivision::DottedEighth => 1,
            DelaySyncDivision::Sixteenth => 2,
        };
        Some(FX_DELAY_DIV_SELECTORS[slot_idx][div_idx])
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Mixer Console Selectors (Tab 3)
// ---------------------------------------------------------------------------

/// Root container selector for [`crate::MixerConsoleView`].
pub const MIXER_CONSOLE_ROOT_SELECTOR: &str = "mixer-console-view";

/// Master bus strip container selector.
pub const MIXER_MASTER_STRIP_SELECTOR: &str = "mixer-master-strip";

/// Master bus fader selector.
pub const MIXER_MASTER_FADER_SELECTOR: &str = "mixer-master-fader";

/// Master bus limiter ceiling `-` step selector.
pub const MIXER_MASTER_CEILING_DOWN_SELECTOR: &str = "mixer-master-ceiling-down";

/// Master bus limiter ceiling `+` step selector.
pub const MIXER_MASTER_CEILING_UP_SELECTOR: &str = "mixer-master-ceiling-up";

/// Master bus limiter ceiling preset cycle selector.
pub const MIXER_MASTER_CEILING_CYCLE_SELECTOR: &str = "mixer-master-ceiling-cycle";

/// Master bus acoustic clipping / true-peak warning badge selector.
pub const MIXER_MASTER_CLIP_BADGE_SELECTOR: &str = "mixer-master-clip-badge";

pub const MIXER_STRIP_SELECTORS: [&str; MAX_SELECTOR_TRACK_STRIPS] = [
    "mixer-strip-0",
    "mixer-strip-1",
    "mixer-strip-2",
    "mixer-strip-3",
    "mixer-strip-4",
    "mixer-strip-5",
    "mixer-strip-6",
    "mixer-strip-7",
    "mixer-strip-8",
    "mixer-strip-9",
    "mixer-strip-10",
    "mixer-strip-11",
    "mixer-strip-12",
    "mixer-strip-13",
    "mixer-strip-14",
    "mixer-strip-15",
];

pub const MIXER_SELECT_SELECTORS: [&str; MAX_SELECTOR_TRACK_STRIPS] = [
    "mixer-strip-select-0",
    "mixer-strip-select-1",
    "mixer-strip-select-2",
    "mixer-strip-select-3",
    "mixer-strip-select-4",
    "mixer-strip-select-5",
    "mixer-strip-select-6",
    "mixer-strip-select-7",
    "mixer-strip-select-8",
    "mixer-strip-select-9",
    "mixer-strip-select-10",
    "mixer-strip-select-11",
    "mixer-strip-select-12",
    "mixer-strip-select-13",
    "mixer-strip-select-14",
    "mixer-strip-select-15",
];

pub const MIXER_MUTE_SELECTORS: [&str; MAX_SELECTOR_TRACK_STRIPS] = [
    "mixer-strip-mute-0",
    "mixer-strip-mute-1",
    "mixer-strip-mute-2",
    "mixer-strip-mute-3",
    "mixer-strip-mute-4",
    "mixer-strip-mute-5",
    "mixer-strip-mute-6",
    "mixer-strip-mute-7",
    "mixer-strip-mute-8",
    "mixer-strip-mute-9",
    "mixer-strip-mute-10",
    "mixer-strip-mute-11",
    "mixer-strip-mute-12",
    "mixer-strip-mute-13",
    "mixer-strip-mute-14",
    "mixer-strip-mute-15",
];

pub const MIXER_SOLO_SELECTORS: [&str; MAX_SELECTOR_TRACK_STRIPS] = [
    "mixer-strip-solo-0",
    "mixer-strip-solo-1",
    "mixer-strip-solo-2",
    "mixer-strip-solo-3",
    "mixer-strip-solo-4",
    "mixer-strip-solo-5",
    "mixer-strip-solo-6",
    "mixer-strip-solo-7",
    "mixer-strip-solo-8",
    "mixer-strip-solo-9",
    "mixer-strip-solo-10",
    "mixer-strip-solo-11",
    "mixer-strip-solo-12",
    "mixer-strip-solo-13",
    "mixer-strip-solo-14",
    "mixer-strip-solo-15",
];

pub const MIXER_HPF_SELECTORS: [&str; MAX_SELECTOR_TRACK_STRIPS] = [
    "mixer-strip-hpf-0",
    "mixer-strip-hpf-1",
    "mixer-strip-hpf-2",
    "mixer-strip-hpf-3",
    "mixer-strip-hpf-4",
    "mixer-strip-hpf-5",
    "mixer-strip-hpf-6",
    "mixer-strip-hpf-7",
    "mixer-strip-hpf-8",
    "mixer-strip-hpf-9",
    "mixer-strip-hpf-10",
    "mixer-strip-hpf-11",
    "mixer-strip-hpf-12",
    "mixer-strip-hpf-13",
    "mixer-strip-hpf-14",
    "mixer-strip-hpf-15",
];

pub const MIXER_SIDECHAIN_SELECTORS: [&str; MAX_SELECTOR_TRACK_STRIPS] = [
    "mixer-strip-sidechain-0",
    "mixer-strip-sidechain-1",
    "mixer-strip-sidechain-2",
    "mixer-strip-sidechain-3",
    "mixer-strip-sidechain-4",
    "mixer-strip-sidechain-5",
    "mixer-strip-sidechain-6",
    "mixer-strip-sidechain-7",
    "mixer-strip-sidechain-8",
    "mixer-strip-sidechain-9",
    "mixer-strip-sidechain-10",
    "mixer-strip-sidechain-11",
    "mixer-strip-sidechain-12",
    "mixer-strip-sidechain-13",
    "mixer-strip-sidechain-14",
    "mixer-strip-sidechain-15",
];

pub const MIXER_PAN_SELECTORS: [&str; MAX_SELECTOR_TRACK_STRIPS] = [
    "mixer-strip-pan-0",
    "mixer-strip-pan-1",
    "mixer-strip-pan-2",
    "mixer-strip-pan-3",
    "mixer-strip-pan-4",
    "mixer-strip-pan-5",
    "mixer-strip-pan-6",
    "mixer-strip-pan-7",
    "mixer-strip-pan-8",
    "mixer-strip-pan-9",
    "mixer-strip-pan-10",
    "mixer-strip-pan-11",
    "mixer-strip-pan-12",
    "mixer-strip-pan-13",
    "mixer-strip-pan-14",
    "mixer-strip-pan-15",
];

pub const MIXER_FADER_SELECTORS: [&str; MAX_SELECTOR_TRACK_STRIPS] = [
    "mixer-strip-fader-0",
    "mixer-strip-fader-1",
    "mixer-strip-fader-2",
    "mixer-strip-fader-3",
    "mixer-strip-fader-4",
    "mixer-strip-fader-5",
    "mixer-strip-fader-6",
    "mixer-strip-fader-7",
    "mixer-strip-fader-8",
    "mixer-strip-fader-9",
    "mixer-strip-fader-10",
    "mixer-strip-fader-11",
    "mixer-strip-fader-12",
    "mixer-strip-fader-13",
    "mixer-strip-fader-14",
    "mixer-strip-fader-15",
];

pub const MIXER_CLIP_BADGE_SELECTORS: [&str; MAX_SELECTOR_TRACK_STRIPS] = [
    "mixer-strip-clip-0",
    "mixer-strip-clip-1",
    "mixer-strip-clip-2",
    "mixer-strip-clip-3",
    "mixer-strip-clip-4",
    "mixer-strip-clip-5",
    "mixer-strip-clip-6",
    "mixer-strip-clip-7",
    "mixer-strip-clip-8",
    "mixer-strip-clip-9",
    "mixer-strip-clip-10",
    "mixer-strip-clip-11",
    "mixer-strip-clip-12",
    "mixer-strip-clip-13",
    "mixer-strip-clip-14",
    "mixer-strip-clip-15",
];

pub const MIXER_MASKING_BADGE_SELECTORS: [&str; MAX_SELECTOR_TRACK_STRIPS] = [
    "mixer-strip-mask-0",
    "mixer-strip-mask-1",
    "mixer-strip-mask-2",
    "mixer-strip-mask-3",
    "mixer-strip-mask-4",
    "mixer-strip-mask-5",
    "mixer-strip-mask-6",
    "mixer-strip-mask-7",
    "mixer-strip-mask-8",
    "mixer-strip-mask-9",
    "mixer-strip-mask-10",
    "mixer-strip-mask-11",
    "mixer-strip-mask-12",
    "mixer-strip-mask-13",
    "mixer-strip-mask-14",
    "mixer-strip-mask-15",
];

#[must_use]
pub const fn mixer_strip_selector(track_idx: usize) -> Option<&'static str> {
    if track_idx < MAX_SELECTOR_TRACK_STRIPS {
        Some(MIXER_STRIP_SELECTORS[track_idx])
    } else {
        None
    }
}

#[must_use]
pub const fn mixer_select_selector(track_idx: usize) -> Option<&'static str> {
    if track_idx < MAX_SELECTOR_TRACK_STRIPS {
        Some(MIXER_SELECT_SELECTORS[track_idx])
    } else {
        None
    }
}

#[must_use]
pub const fn mixer_mute_selector(track_idx: usize) -> Option<&'static str> {
    if track_idx < MAX_SELECTOR_TRACK_STRIPS {
        Some(MIXER_MUTE_SELECTORS[track_idx])
    } else {
        None
    }
}

#[must_use]
pub const fn mixer_solo_selector(track_idx: usize) -> Option<&'static str> {
    if track_idx < MAX_SELECTOR_TRACK_STRIPS {
        Some(MIXER_SOLO_SELECTORS[track_idx])
    } else {
        None
    }
}

#[must_use]
pub const fn mixer_hpf_selector(track_idx: usize) -> Option<&'static str> {
    if track_idx < MAX_SELECTOR_TRACK_STRIPS {
        Some(MIXER_HPF_SELECTORS[track_idx])
    } else {
        None
    }
}

#[must_use]
pub const fn mixer_sidechain_selector(track_idx: usize) -> Option<&'static str> {
    if track_idx < MAX_SELECTOR_TRACK_STRIPS {
        Some(MIXER_SIDECHAIN_SELECTORS[track_idx])
    } else {
        None
    }
}

#[must_use]
pub const fn mixer_pan_selector(track_idx: usize) -> Option<&'static str> {
    if track_idx < MAX_SELECTOR_TRACK_STRIPS {
        Some(MIXER_PAN_SELECTORS[track_idx])
    } else {
        None
    }
}

#[must_use]
pub const fn mixer_fader_selector(track_idx: usize) -> Option<&'static str> {
    if track_idx < MAX_SELECTOR_TRACK_STRIPS {
        Some(MIXER_FADER_SELECTORS[track_idx])
    } else {
        None
    }
}

#[must_use]
pub const fn mixer_clip_badge_selector(track_idx: usize) -> Option<&'static str> {
    if track_idx < MAX_SELECTOR_TRACK_STRIPS {
        Some(MIXER_CLIP_BADGE_SELECTORS[track_idx])
    } else {
        None
    }
}

#[must_use]
pub const fn mixer_masking_badge_selector(track_idx: usize) -> Option<&'static str> {
    if track_idx < MAX_SELECTOR_TRACK_STRIPS {
        Some(MIXER_MASKING_BADGE_SELECTORS[track_idx])
    } else {
        None
    }
}
