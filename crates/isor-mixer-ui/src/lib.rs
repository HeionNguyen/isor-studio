//! 8-Knob Smart Macro Rack, device strip, and multi-bus Mixer Console views.

pub mod macro_rack;
pub mod meter_probe;
pub mod mixer_console;
pub mod selectors;

pub use macro_rack::{
    CHORUS_DELAY_SYNC_PARAM_KEY, DEFAULT_DRUM_PAD_AUDITION_VELOCITY, MacroRackView,
    drum_pad_display_label, drum_pad_midi_note_label, featured_fx_params,
    featured_instrument_params, format_rack_param_value, next_unique_fx_device_id,
};
pub use meter_probe::{
    MAX_PROBE_TRACK_SLOTS, MixerMeterPaintElement, MixerMeterPaintProbe, arm_mixer_wake_frames,
    consume_mixer_wake_frame,
};
pub use mixer_console::{
    DEFAULT_SIDECHAIN_AMOUNT_DB, DEFAULT_SIDECHAIN_RELEASE_MS, HPF_PRESET_CYCLE_HZ,
    MASTER_CEILING_PRESETS_DBTP, MixerConsoleView, next_acyclic_sidechain_route,
    next_hpf_preset_hz, next_master_ceiling_preset_dbtp, step_master_ceiling_dbtp,
};
pub use selectors::{
    ADD_FX_COMP_SELECTOR, ADD_FX_EQ4_SELECTOR, ADD_FX_MOD_DELAY_SELECTOR, ADD_FX_REVERB_SELECTOR,
    ADD_FX_SAT_SELECTOR, DRUM_PAD_AUDITION_SELECTORS, DRUM_PAD_CELL_SELECTORS,
    DRUM_PAD_CLEAR_SELECTORS, DRUM_PAD_GRID_SELECTOR, FX_BYPASS_SELECTORS, FX_CARD_SELECTORS,
    FX_MOVE_LEFT_SELECTORS, FX_MOVE_RIGHT_SELECTORS, FX_REMOVE_SELECTORS, INSTRUMENT_CARD_SELECTOR,
    INSTRUMENT_PARAM_KNOB_SELECTORS, INSTRUMENT_SELECT_DRUM_SELECTOR,
    INSTRUMENT_SELECT_KEYS_SELECTOR, INSTRUMENT_SELECT_LOOP_SELECTOR,
    INSTRUMENT_SELECT_POLY_SELECTOR, MACRO_KNOB_SELECTORS, MACRO_RACK_EMPTY_SELECTOR,
    MACRO_RACK_ROOT_SELECTOR, MAX_SELECTOR_DEVICE_PARAMS, MAX_SELECTOR_FX_SLOTS,
    MAX_SELECTOR_TRACK_STRIPS, MIXER_CLIP_BADGE_SELECTORS, MIXER_CONSOLE_ROOT_SELECTOR,
    MIXER_FADER_SELECTORS, MIXER_HPF_SELECTORS, MIXER_MASKING_BADGE_SELECTORS,
    MIXER_MASTER_CEILING_CYCLE_SELECTOR, MIXER_MASTER_CEILING_DOWN_SELECTOR,
    MIXER_MASTER_CEILING_UP_SELECTOR, MIXER_MASTER_CLIP_BADGE_SELECTOR,
    MIXER_MASTER_FADER_SELECTOR, MIXER_MASTER_STRIP_SELECTOR, MIXER_MUTE_SELECTORS,
    MIXER_PAN_SELECTORS, MIXER_SELECT_SELECTORS, MIXER_SIDECHAIN_SELECTORS, MIXER_SOLO_SELECTORS,
    MIXER_STRIP_SELECTORS, add_fx_selector, drum_pad_audition_selector, drum_pad_cell_selector,
    drum_pad_clear_selector, fx_bypass_selector, fx_card_selector, fx_delay_div_selector,
    fx_move_left_selector, fx_move_right_selector, fx_param_knob_selector, fx_remove_selector,
    instrument_param_knob_selector, instrument_select_selector, macro_knob_selector,
    mixer_clip_badge_selector, mixer_fader_selector, mixer_hpf_selector,
    mixer_masking_badge_selector, mixer_mute_selector, mixer_pan_selector, mixer_select_selector,
    mixer_sidechain_selector, mixer_solo_selector, mixer_strip_selector,
};
