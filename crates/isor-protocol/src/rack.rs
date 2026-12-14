use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;

use isor_core::DeviceId;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::catalog::{DRUM_PAD_COUNT, DrumPadBinding};
use crate::format::{FormatError, MAX_MACRO_SLOTS, round_norm_f64, validate_f64_range};
use crate::snapshot::TrackKind;

/// Canonical 8-Knob Smart Macro labels for slots `1..=8` (`docs/01` & `docs/04` §2.2).
pub const DEFAULT_CORE_MACRO_LABELS: [&str; 8] = [
    "Warmth",
    "Brightness",
    "Punch",
    "Space",
    "Drive",
    "Movement",
    "Width",
    "Air",
];

/// Reserved device identifier addressing a track's primary instrument in macro bindings.
pub const RESERVED_INSTRUMENT_DEVICE_ID: &str = "instrument";

/// Minimum and maximum finite parameter bounds accepted in rack parameter tables.
pub const MIN_RACK_PARAM_VALUE: f64 = -1_000_000.0;
pub const MAX_RACK_PARAM_VALUE: f64 = 1_000_000.0;

fn is_empty_arc_slice<T>(slice: &Arc<[T]>) -> bool {
    slice.is_empty()
}

/// Static metadata and range bounds for a built-in Core Rack parameter.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct RackParamDescriptor {
    pub key: &'static str,
    pub label: &'static str,
    pub min: f64,
    pub max: f64,
    pub default: f64,
    pub unit: &'static str,
}

impl RackParamDescriptor {
    /// Clamps `v` into `[min, max]` (falling back to `default` if `v` is non-finite).
    #[must_use]
    pub fn clamp_value(&self, v: f64) -> f64 {
        if !v.is_finite() {
            return self.default;
        }
        let (lo, hi) = if self.min <= self.max {
            (self.min, self.max)
        } else {
            (self.max, self.min)
        };
        let clamped = v.clamp(lo, hi);
        if clamped == 0.0 { 0.0 } else { clamped }
    }

    /// Maps a physical value in `[min, max]` into normalized `[0.0, 1.0]`.
    #[must_use]
    pub fn normalize(&self, physical: f64) -> f64 {
        let span = self.max - self.min;
        if !span.is_finite() || span.abs() <= f64::EPSILON {
            return 0.0;
        }
        let val = if physical.is_finite() {
            self.clamp_value(physical)
        } else {
            self.default
        };
        let norm = ((val - self.min) / span).clamp(0.0, 1.0);
        if norm == 0.0 { 0.0 } else { norm }
    }

    /// Maps a normalized `[0.0, 1.0]` knob position back into physical `[min, max]`.
    #[must_use]
    pub fn denormalize(&self, norm_0_1: f64) -> f64 {
        if !norm_0_1.is_finite() {
            return self.default;
        }
        let t = norm_0_1.clamp(0.0, 1.0);
        self.clamp_value(self.min + (self.max - self.min) * t)
    }
}

/// BPM-synced Ping-Pong Delay subdivision for `ChorusDelay` (`core.fx.mod_delay`).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DelaySyncDivision {
    /// `1/4` quarter note (`1.0` beat, `note_div = 0`).
    Quarter,
    /// `1/8D` dotted eighth note (`0.75` beat, `note_div = 1`).
    #[default]
    DottedEighth,
    /// `1/16` sixteenth note (`0.25` beat, `note_div = 2`).
    Sixteenth,
}

impl DelaySyncDivision {
    pub const ALL: [Self; 3] = [Self::Quarter, Self::DottedEighth, Self::Sixteenth];

    #[must_use]
    pub fn from_param_value(v: f64) -> Self {
        if !v.is_finite() {
            return Self::DottedEighth;
        }
        match v.clamp(0.0, 2.0).round() as u8 {
            0 => Self::Quarter,
            1 => Self::DottedEighth,
            _ => Self::Sixteenth,
        }
    }

    #[must_use]
    pub const fn to_param_value(self) -> f64 {
        match self {
            Self::Quarter => 0.0,
            Self::DottedEighth => 1.0,
            Self::Sixteenth => 2.0,
        }
    }

    #[must_use]
    pub const fn beats(self) -> f64 {
        match self {
            Self::Quarter => 1.0,
            Self::DottedEighth => 0.75,
            Self::Sixteenth => 0.25,
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Quarter => "1/4",
            Self::DottedEighth => "1/8D",
            Self::Sixteenth => "1/16",
        }
    }
}

impl fmt::Display for DelaySyncDivision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

// ---------------------------------------------------------------------------
// Canonical Parameter Descriptor Tables (4 Core Instruments + 5 Core FX)
// ---------------------------------------------------------------------------

static ISOR_DRUM_PARAMS: [RackParamDescriptor; 10] = [
    RackParamDescriptor {
        key: "attack_ms",
        label: "Attack",
        min: 0.0,
        max: 100.0,
        default: 0.5,
        unit: "ms",
    },
    RackParamDescriptor {
        key: "hold_ms",
        label: "Hold",
        min: 0.0,
        max: 500.0,
        default: 25.0,
        unit: "ms",
    },
    RackParamDescriptor {
        key: "decay_scale",
        label: "Decay",
        min: 0.1,
        max: 4.0,
        default: 1.0,
        unit: "x",
    },
    RackParamDescriptor {
        key: "pitch_semi",
        label: "Pitch",
        min: -24.0,
        max: 24.0,
        default: 0.0,
        unit: "st",
    },
    RackParamDescriptor {
        key: "lpf_hz",
        label: "Low-Pass",
        min: 200.0,
        max: 20_000.0,
        default: 18_500.0,
        unit: "Hz",
    },
    RackParamDescriptor {
        key: "hpf_hz",
        label: "High-Pass",
        min: 20.0,
        max: 2_000.0,
        default: 24.0,
        unit: "Hz",
    },
    RackParamDescriptor {
        key: "punch",
        label: "Punch",
        min: 0.0,
        max: 1.0,
        default: 0.45,
        unit: "",
    },
    RackParamDescriptor {
        key: "hat_choke_group",
        label: "Hat Choke Group",
        min: 0.0,
        max: 8.0,
        default: 1.0,
        unit: "",
    },
    RackParamDescriptor {
        key: "pan_spread",
        label: "Stereo Spread",
        min: 0.0,
        max: 1.0,
        default: 0.5,
        unit: "",
    },
    RackParamDescriptor {
        key: "level_db",
        label: "Output",
        min: -24.0,
        max: 12.0,
        default: 0.0,
        unit: "dB",
    },
];

static ISOR_KEYS_PARAMS: [RackParamDescriptor; 11] = [
    RackParamDescriptor {
        key: "tine_bell",
        label: "Tine Bell",
        min: 0.0,
        max: 1.0,
        default: 0.28,
        unit: "",
    },
    RackParamDescriptor {
        key: "brightness",
        label: "Brightness",
        min: 0.0,
        max: 1.0,
        default: 0.55,
        unit: "",
    },
    RackParamDescriptor {
        key: "tremolo_depth",
        label: "Tremolo Depth",
        min: 0.0,
        max: 1.0,
        default: 0.25,
        unit: "",
    },
    RackParamDescriptor {
        key: "tremolo_rate_hz",
        label: "Tremolo Rate",
        min: 0.1,
        max: 16.0,
        default: 4.2,
        unit: "Hz",
    },
    RackParamDescriptor {
        key: "attack_ms",
        label: "Attack",
        min: 0.5,
        max: 2_000.0,
        default: 4.0,
        unit: "ms",
    },
    RackParamDescriptor {
        key: "decay_ms",
        label: "Decay",
        min: 10.0,
        max: 8_000.0,
        default: 1_400.0,
        unit: "ms",
    },
    RackParamDescriptor {
        key: "sustain",
        label: "Sustain",
        min: 0.0,
        max: 1.0,
        default: 0.65,
        unit: "",
    },
    RackParamDescriptor {
        key: "release_ms",
        label: "Release",
        min: 10.0,
        max: 8_000.0,
        default: 420.0,
        unit: "ms",
    },
    RackParamDescriptor {
        key: "vel_sens",
        label: "Velocity Sens",
        min: 0.0,
        max: 1.0,
        default: 0.75,
        unit: "",
    },
    RackParamDescriptor {
        key: "stereo_width",
        label: "Stereo Width",
        min: 0.0,
        max: 1.0,
        default: 0.6,
        unit: "",
    },
    RackParamDescriptor {
        key: "level_db",
        label: "Output",
        min: -24.0,
        max: 12.0,
        default: 0.0,
        unit: "dB",
    },
];

static ISOR_POLY_PARAMS: [RackParamDescriptor; 27] = [
    RackParamDescriptor {
        key: "osc1_wave",
        label: "Osc 1 Wave",
        min: 0.0,
        max: 3.0,
        default: 0.0,
        unit: "",
    },
    RackParamDescriptor {
        key: "osc2_wave",
        label: "Osc 2 Wave",
        min: 0.0,
        max: 3.0,
        default: 1.0,
        unit: "",
    },
    RackParamDescriptor {
        key: "osc_mix",
        label: "Osc 1/2 Mix",
        min: 0.0,
        max: 1.0,
        default: 0.45,
        unit: "",
    },
    RackParamDescriptor {
        key: "osc2_detune_cents",
        label: "Osc 2 Detune",
        min: -100.0,
        max: 100.0,
        default: 7.0,
        unit: "ct",
    },
    RackParamDescriptor {
        key: "pulse_width",
        label: "Pulse Width",
        min: 0.05,
        max: 0.95,
        default: 0.5,
        unit: "",
    },
    RackParamDescriptor {
        key: "sub_level",
        label: "Sub Osc",
        min: 0.0,
        max: 1.0,
        default: 0.35,
        unit: "",
    },
    RackParamDescriptor {
        key: "noise_level",
        label: "Noise",
        min: 0.0,
        max: 1.0,
        default: 0.04,
        unit: "",
    },
    RackParamDescriptor {
        key: "filter_mode",
        label: "Filter Mode",
        min: 0.0,
        max: 2.0,
        default: 0.0,
        unit: "",
    },
    RackParamDescriptor {
        key: "cutoff_hz",
        label: "Cutoff",
        min: 20.0,
        max: 20_000.0,
        default: 1_800.0,
        unit: "Hz",
    },
    RackParamDescriptor {
        key: "resonance",
        label: "Resonance",
        min: 0.0,
        max: 0.95,
        default: 0.25,
        unit: "",
    },
    RackParamDescriptor {
        key: "filter_env_amt",
        label: "Filter Env",
        min: -1.0,
        max: 1.0,
        default: 0.4,
        unit: "",
    },
    RackParamDescriptor {
        key: "amp_attack_ms",
        label: "Amp Attack",
        min: 0.5,
        max: 5_000.0,
        default: 8.0,
        unit: "ms",
    },
    RackParamDescriptor {
        key: "amp_decay_ms",
        label: "Amp Decay",
        min: 5.0,
        max: 8_000.0,
        default: 450.0,
        unit: "ms",
    },
    RackParamDescriptor {
        key: "amp_sustain",
        label: "Amp Sustain",
        min: 0.0,
        max: 1.0,
        default: 0.7,
        unit: "",
    },
    RackParamDescriptor {
        key: "amp_release_ms",
        label: "Amp Release",
        min: 5.0,
        max: 8_000.0,
        default: 280.0,
        unit: "ms",
    },
    RackParamDescriptor {
        key: "filt_attack_ms",
        label: "Filter Attack",
        min: 0.5,
        max: 5_000.0,
        default: 12.0,
        unit: "ms",
    },
    RackParamDescriptor {
        key: "filt_decay_ms",
        label: "Filter Decay",
        min: 5.0,
        max: 8_000.0,
        default: 360.0,
        unit: "ms",
    },
    RackParamDescriptor {
        key: "filt_sustain",
        label: "Filter Sustain",
        min: 0.0,
        max: 1.0,
        default: 0.25,
        unit: "",
    },
    RackParamDescriptor {
        key: "filt_release_ms",
        label: "Filter Release",
        min: 5.0,
        max: 8_000.0,
        default: 240.0,
        unit: "ms",
    },
    RackParamDescriptor {
        key: "lfo1_rate_beats",
        label: "LFO 1 Rate",
        min: 0.125,
        max: 16.0,
        default: 2.0,
        unit: "beats",
    },
    RackParamDescriptor {
        key: "lfo1_depth",
        label: "LFO 1 Depth",
        min: 0.0,
        max: 1.0,
        default: 0.15,
        unit: "",
    },
    RackParamDescriptor {
        key: "lfo2_rate_beats",
        label: "LFO 2 Rate",
        min: 0.125,
        max: 16.0,
        default: 4.0,
        unit: "beats",
    },
    RackParamDescriptor {
        key: "lfo2_depth",
        label: "LFO 2 Depth",
        min: 0.0,
        max: 1.0,
        default: 0.12,
        unit: "",
    },
    RackParamDescriptor {
        key: "unison_voices",
        label: "Unison Voices",
        min: 1.0,
        max: 4.0,
        default: 2.0,
        unit: "",
    },
    RackParamDescriptor {
        key: "unison_detune",
        label: "Unison Detune",
        min: 0.0,
        max: 1.0,
        default: 0.22,
        unit: "",
    },
    RackParamDescriptor {
        key: "stereo_spread",
        label: "Unison Spread",
        min: 0.0,
        max: 1.0,
        default: 0.5,
        unit: "",
    },
    RackParamDescriptor {
        key: "level_db",
        label: "Output",
        min: -24.0,
        max: 12.0,
        default: 0.0,
        unit: "dB",
    },
];

static ISOR_LOOP_PARAMS: [RackParamDescriptor; 9] = [
    RackParamDescriptor {
        key: "source_bpm",
        label: "Source BPM",
        min: 20.0,
        max: 300.0,
        default: 88.0,
        unit: "BPM",
    },
    RackParamDescriptor {
        key: "start_norm",
        label: "Start Trim",
        min: 0.0,
        max: 0.98,
        default: 0.0,
        unit: "",
    },
    RackParamDescriptor {
        key: "end_norm",
        label: "End Trim",
        min: 0.02,
        max: 1.0,
        default: 1.0,
        unit: "",
    },
    RackParamDescriptor {
        key: "pitch_semi",
        label: "Pitch",
        min: -24.0,
        max: 24.0,
        default: 0.0,
        unit: "st",
    },
    RackParamDescriptor {
        key: "fade_ms",
        label: "Crossfade",
        min: 0.5,
        max: 250.0,
        default: 12.0,
        unit: "ms",
    },
    RackParamDescriptor {
        key: "lpf_hz",
        label: "Low-Pass",
        min: 200.0,
        max: 20_000.0,
        default: 16_000.0,
        unit: "Hz",
    },
    RackParamDescriptor {
        key: "hpf_hz",
        label: "High-Pass",
        min: 20.0,
        max: 2_000.0,
        default: 40.0,
        unit: "Hz",
    },
    RackParamDescriptor {
        key: "width",
        label: "Stereo Width",
        min: 0.0,
        max: 1.0,
        default: 1.0,
        unit: "",
    },
    RackParamDescriptor {
        key: "level_db",
        label: "Output",
        min: -24.0,
        max: 12.0,
        default: 0.0,
        unit: "dB",
    },
];

static FX_EQ4_PARAMS: [RackParamDescriptor; 13] = [
    RackParamDescriptor {
        key: "hp_hz",
        label: "High-Pass",
        min: 20.0,
        max: 2_000.0,
        default: 30.0,
        unit: "Hz",
    },
    RackParamDescriptor {
        key: "hp_q",
        label: "HP Q",
        min: 0.3,
        max: 4.0,
        default: 0.71,
        unit: "",
    },
    RackParamDescriptor {
        key: "low_freq_hz",
        label: "Low Shelf Freq",
        min: 30.0,
        max: 600.0,
        default: 110.0,
        unit: "Hz",
    },
    RackParamDescriptor {
        key: "low_gain_db",
        label: "Low Shelf Gain",
        min: -24.0,
        max: 24.0,
        default: 0.0,
        unit: "dB",
    },
    RackParamDescriptor {
        key: "mid1_freq_hz",
        label: "Mid 1 Freq",
        min: 100.0,
        max: 5_000.0,
        default: 650.0,
        unit: "Hz",
    },
    RackParamDescriptor {
        key: "mid1_gain_db",
        label: "Mid 1 Gain",
        min: -24.0,
        max: 24.0,
        default: 0.0,
        unit: "dB",
    },
    RackParamDescriptor {
        key: "mid1_q",
        label: "Mid 1 Q",
        min: 0.2,
        max: 12.0,
        default: 1.0,
        unit: "",
    },
    RackParamDescriptor {
        key: "mid2_freq_hz",
        label: "Mid 2 Freq",
        min: 500.0,
        max: 12_000.0,
        default: 2_800.0,
        unit: "Hz",
    },
    RackParamDescriptor {
        key: "mid2_gain_db",
        label: "Mid 2 Gain",
        min: -24.0,
        max: 24.0,
        default: 0.0,
        unit: "dB",
    },
    RackParamDescriptor {
        key: "mid2_q",
        label: "Mid 2 Q",
        min: 0.2,
        max: 12.0,
        default: 1.0,
        unit: "",
    },
    RackParamDescriptor {
        key: "high_freq_hz",
        label: "High Shelf Freq",
        min: 1_500.0,
        max: 18_000.0,
        default: 8_500.0,
        unit: "Hz",
    },
    RackParamDescriptor {
        key: "high_gain_db",
        label: "High Shelf Gain",
        min: -24.0,
        max: 24.0,
        default: 0.0,
        unit: "dB",
    },
    RackParamDescriptor {
        key: "output_db",
        label: "Output",
        min: -24.0,
        max: 24.0,
        default: 0.0,
        unit: "dB",
    },
];

static FX_COMP_PARAMS: [RackParamDescriptor; 8] = [
    RackParamDescriptor {
        key: "threshold_db",
        label: "Threshold",
        min: -60.0,
        max: 0.0,
        default: -18.0,
        unit: "dB",
    },
    RackParamDescriptor {
        key: "ratio",
        label: "Ratio",
        min: 1.0,
        max: 20.0,
        default: 4.0,
        unit: ":1",
    },
    RackParamDescriptor {
        key: "attack_ms",
        label: "Attack",
        min: 0.1,
        max: 200.0,
        default: 10.0,
        unit: "ms",
    },
    RackParamDescriptor {
        key: "release_ms",
        label: "Release",
        min: 5.0,
        max: 2_000.0,
        default: 140.0,
        unit: "ms",
    },
    RackParamDescriptor {
        key: "knee_db",
        label: "Knee",
        min: 0.0,
        max: 24.0,
        default: 6.0,
        unit: "dB",
    },
    RackParamDescriptor {
        key: "makeup_db",
        label: "Makeup",
        min: -12.0,
        max: 24.0,
        default: 0.0,
        unit: "dB",
    },
    RackParamDescriptor {
        key: "mix",
        label: "Mix",
        min: 0.0,
        max: 1.0,
        default: 1.0,
        unit: "",
    },
    RackParamDescriptor {
        key: "use_sidechain",
        label: "External Sidechain",
        min: 0.0,
        max: 1.0,
        default: 1.0,
        unit: "",
    },
];

static FX_SAT_PARAMS: [RackParamDescriptor; 5] = [
    RackParamDescriptor {
        key: "drive",
        label: "Drive",
        min: 0.0,
        max: 1.0,
        default: 0.22,
        unit: "",
    },
    RackParamDescriptor {
        key: "asymmetry",
        label: "Asymmetry",
        min: -1.0,
        max: 1.0,
        default: 0.15,
        unit: "",
    },
    RackParamDescriptor {
        key: "tone",
        label: "Tone",
        min: -1.0,
        max: 1.0,
        default: 0.0,
        unit: "",
    },
    RackParamDescriptor {
        key: "output_db",
        label: "Output",
        min: -24.0,
        max: 12.0,
        default: 0.0,
        unit: "dB",
    },
    RackParamDescriptor {
        key: "mix",
        label: "Mix",
        min: 0.0,
        max: 1.0,
        default: 0.6,
        unit: "",
    },
];

static FX_MOD_DELAY_PARAMS: [RackParamDescriptor; 7] = [
    RackParamDescriptor {
        key: "note_div",
        label: "Division",
        min: 0.0,
        max: 2.0,
        default: 1.0,
        unit: "div",
    },
    RackParamDescriptor {
        key: "feedback",
        label: "Feedback",
        min: 0.0,
        max: 0.95,
        default: 0.35,
        unit: "",
    },
    RackParamDescriptor {
        key: "feedback_cut_hz",
        label: "Feedback Cut",
        min: 200.0,
        max: 18_000.0,
        default: 4_500.0,
        unit: "Hz",
    },
    RackParamDescriptor {
        key: "chorus_rate_hz",
        label: "Chorus Rate",
        min: 0.05,
        max: 8.0,
        default: 0.85,
        unit: "Hz",
    },
    RackParamDescriptor {
        key: "chorus_depth",
        label: "Chorus Depth",
        min: 0.0,
        max: 1.0,
        default: 0.35,
        unit: "",
    },
    RackParamDescriptor {
        key: "ping_pong",
        label: "Ping-Pong",
        min: 0.0,
        max: 1.0,
        default: 1.0,
        unit: "",
    },
    RackParamDescriptor {
        key: "mix",
        label: "Mix",
        min: 0.0,
        max: 1.0,
        default: 0.25,
        unit: "",
    },
];

static FX_REVERB_PARAMS: [RackParamDescriptor; 6] = [
    RackParamDescriptor {
        key: "pre_delay_ms",
        label: "Pre-Delay",
        min: 0.0,
        max: 250.0,
        default: 18.0,
        unit: "ms",
    },
    RackParamDescriptor {
        key: "size",
        label: "Room Size",
        min: 0.0,
        max: 1.0,
        default: 0.55,
        unit: "",
    },
    RackParamDescriptor {
        key: "decay",
        label: "Decay",
        min: 0.1,
        max: 20.0,
        default: 1.8,
        unit: "s",
    },
    RackParamDescriptor {
        key: "damping",
        label: "Damping",
        min: 0.0,
        max: 1.0,
        default: 0.65,
        unit: "",
    },
    RackParamDescriptor {
        key: "width",
        label: "Stereo Width",
        min: 0.0,
        max: 1.0,
        default: 1.0,
        unit: "",
    },
    RackParamDescriptor {
        key: "mix",
        label: "Mix",
        min: 0.0,
        max: 1.0,
        default: 0.22,
        unit: "",
    },
];

// ---------------------------------------------------------------------------
// Built-in Core Instrument & FX Device Kinds
// ---------------------------------------------------------------------------

/// Built-in 4-Instrument Core Rack identifiers (`docs/02-SYSTEM-ARCHITECTURE.md` §4.2).
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum CoreInstrumentKind {
    /// `core.inst.drum` — 16-pad studio drum sampler with choke groups (`IsorDrum`).
    Drum,
    /// `core.inst.keys` — Polyphonic `.sfz` multi-sample instrument (`IsorKeys`).
    Keys,
    /// `core.inst.poly` — 16-voice 2-osc + sub + 24dB filter polysynth (`IsorPoly`).
    Poly,
    /// `core.inst.loop` — Tempo-locked stereo loop player (`IsorLoop`).
    Loop,
}

impl CoreInstrumentKind {
    pub const ALL: [Self; 4] = [Self::Drum, Self::Keys, Self::Poly, Self::Loop];

    #[must_use]
    pub const fn wire_id(self) -> &'static str {
        match self {
            Self::Drum => "core.inst.drum",
            Self::Keys => "core.inst.keys",
            Self::Poly => "core.inst.poly",
            Self::Loop => "core.inst.loop",
        }
    }

    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Drum => "IsorDrum",
            Self::Keys => "IsorKeys",
            Self::Poly => "IsorPoly",
            Self::Loop => "IsorLoop",
        }
    }

    #[must_use]
    pub fn from_wire_id(raw: &str) -> Option<Self> {
        match raw {
            "core.inst.drum" => Some(Self::Drum),
            "core.inst.keys" => Some(Self::Keys),
            "core.inst.poly" => Some(Self::Poly),
            "core.inst.loop" => Some(Self::Loop),
            _ => None,
        }
    }

    #[must_use]
    pub const fn default_for_track(is_percussion: bool) -> Self {
        if is_percussion {
            Self::Drum
        } else {
            Self::Keys
        }
    }

    #[must_use]
    pub fn canonical_params(self) -> &'static [RackParamDescriptor] {
        match self {
            Self::Drum => &ISOR_DRUM_PARAMS,
            Self::Keys => &ISOR_KEYS_PARAMS,
            Self::Poly => &ISOR_POLY_PARAMS,
            Self::Loop => &ISOR_LOOP_PARAMS,
        }
    }

    #[must_use]
    pub fn param_descriptor(self, key: &str) -> Option<&'static RackParamDescriptor> {
        self.canonical_params().iter().find(|d| d.key == key)
    }
}

impl TryFrom<String> for CoreInstrumentKind {
    type Error = FormatError;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        Self::from_wire_id(&raw).ok_or(FormatError::UnknownCoreDeviceKind(raw))
    }
}

impl From<CoreInstrumentKind> for String {
    fn from(kind: CoreInstrumentKind) -> Self {
        kind.wire_id().to_owned()
    }
}

impl fmt::Display for CoreInstrumentKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.wire_id())
    }
}

/// Built-in 5-FX Core Rack identifiers (`docs/02-SYSTEM-ARCHITECTURE.md` §4.2).
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum CoreFxKind {
    /// `core.fx.eq4` — 4-band Parametric EQ (`Parametric EQ 4`).
    ParametricEq4,
    /// `core.fx.comp` — Internal & external-key compressor (`Sidechain Comp`).
    SidechainComp,
    /// `core.fx.sat` — 2x oversampled asymmetric tape/tube waveshaper (`Tape Saturator`).
    TapeSaturator,
    /// `core.fx.mod_delay` — Stereo chorus + BPM-synced ping-pong delay (`Chorus Delay`).
    ChorusDelay,
    /// `core.fx.reverb` — 8-branch Feedback Delay Network stereo reverb (`Lush Reverb`).
    LushReverb,
}

impl CoreFxKind {
    pub const ALL: [Self; 5] = [
        Self::ParametricEq4,
        Self::SidechainComp,
        Self::TapeSaturator,
        Self::ChorusDelay,
        Self::LushReverb,
    ];

    #[must_use]
    pub const fn wire_id(self) -> &'static str {
        match self {
            Self::ParametricEq4 => "core.fx.eq4",
            Self::SidechainComp => "core.fx.comp",
            Self::TapeSaturator => "core.fx.sat",
            Self::ChorusDelay => "core.fx.mod_delay",
            Self::LushReverb => "core.fx.reverb",
        }
    }

    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::ParametricEq4 => "Parametric EQ 4",
            Self::SidechainComp => "Sidechain Comp",
            Self::TapeSaturator => "Tape Saturator",
            Self::ChorusDelay => "Chorus Delay",
            Self::LushReverb => "Lush Reverb",
        }
    }

    #[must_use]
    pub fn from_wire_id(raw: &str) -> Option<Self> {
        match raw {
            "core.fx.eq4" => Some(Self::ParametricEq4),
            "core.fx.comp" => Some(Self::SidechainComp),
            "core.fx.sat" => Some(Self::TapeSaturator),
            "core.fx.mod_delay" => Some(Self::ChorusDelay),
            "core.fx.reverb" => Some(Self::LushReverb),
            _ => None,
        }
    }

    #[must_use]
    pub fn canonical_params(self) -> &'static [RackParamDescriptor] {
        match self {
            Self::ParametricEq4 => &FX_EQ4_PARAMS,
            Self::SidechainComp => &FX_COMP_PARAMS,
            Self::TapeSaturator => &FX_SAT_PARAMS,
            Self::ChorusDelay => &FX_MOD_DELAY_PARAMS,
            Self::LushReverb => &FX_REVERB_PARAMS,
        }
    }

    #[must_use]
    pub fn param_descriptor(self, key: &str) -> Option<&'static RackParamDescriptor> {
        self.canonical_params().iter().find(|d| d.key == key)
    }
}

impl TryFrom<String> for CoreFxKind {
    type Error = FormatError;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        Self::from_wire_id(&raw).ok_or(FormatError::UnknownCoreDeviceKind(raw))
    }
}

impl From<CoreFxKind> for String {
    fn from(kind: CoreFxKind) -> Self {
        kind.wire_id().to_owned()
    }
}

impl fmt::Display for CoreFxKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.wire_id())
    }
}

// ---------------------------------------------------------------------------
// Extensible Validated Device Kinds (`Core` | `ExternalPlugin`)
// ---------------------------------------------------------------------------

fn validate_external_plugin_wire_id(trimmed: &str) -> bool {
    let Some(plugin_id) = trimmed
        .strip_prefix("clap:")
        .or_else(|| trimmed.strip_prefix("vst3:"))
    else {
        return false;
    };
    !plugin_id.is_empty() && !plugin_id.chars().any(char::is_whitespace)
}

/// Validated rack instrument kind (`"core.inst.*"` or `"clap:<id>"` / `"vst3:<id>"`).
#[derive(
    Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(try_from = "String", into = "String")]
pub enum RackInstrumentKind {
    Core(CoreInstrumentKind),
    ExternalPlugin(Arc<str>),
}

impl RackInstrumentKind {
    pub fn parse(raw: &str) -> Result<Self, FormatError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(FormatError::EmptyField {
                field: "instrument.kind",
            });
        }
        if trimmed != raw {
            return Err(FormatError::UnknownCoreDeviceKind(raw.to_owned()));
        }
        if let Some(core) = CoreInstrumentKind::from_wire_id(trimmed) {
            return Ok(Self::Core(core));
        }
        if validate_external_plugin_wire_id(trimmed) {
            return Ok(Self::ExternalPlugin(Arc::from(trimmed)));
        }
        Err(FormatError::UnknownCoreDeviceKind(raw.to_owned()))
    }

    #[must_use]
    pub fn wire_id(&self) -> &str {
        match self {
            Self::Core(k) => k.wire_id(),
            Self::ExternalPlugin(id) => id.as_ref(),
        }
    }

    #[must_use]
    pub fn display_name(&self) -> &str {
        match self {
            Self::Core(k) => k.display_name(),
            Self::ExternalPlugin(id) => id.as_ref(),
        }
    }

    #[must_use]
    pub const fn as_core(&self) -> Option<CoreInstrumentKind> {
        match self {
            Self::Core(k) => Some(*k),
            Self::ExternalPlugin(_) => None,
        }
    }

    #[must_use]
    pub const fn is_external_plugin(&self) -> bool {
        matches!(self, Self::ExternalPlugin(_))
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        match self {
            Self::Core(_) => Ok(()),
            Self::ExternalPlugin(raw) => {
                if raw.as_ref().trim() == raw.as_ref() && validate_external_plugin_wire_id(raw) {
                    Ok(())
                } else {
                    Err(FormatError::UnknownCoreDeviceKind(raw.to_string()))
                }
            }
        }
    }
}

impl From<CoreInstrumentKind> for RackInstrumentKind {
    fn from(kind: CoreInstrumentKind) -> Self {
        Self::Core(kind)
    }
}

impl TryFrom<String> for RackInstrumentKind {
    type Error = FormatError;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        Self::parse(&raw)
    }
}

impl TryFrom<&str> for RackInstrumentKind {
    type Error = FormatError;

    fn try_from(raw: &str) -> Result<Self, Self::Error> {
        Self::parse(raw)
    }
}

impl From<RackInstrumentKind> for String {
    fn from(kind: RackInstrumentKind) -> Self {
        kind.wire_id().to_owned()
    }
}

impl fmt::Display for RackInstrumentKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.wire_id())
    }
}

/// Validated rack FX kind (`"core.fx.*"` or `"clap:<id>"` / `"vst3:<id>"`).
#[derive(
    Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(try_from = "String", into = "String")]
pub enum RackFxKind {
    Core(CoreFxKind),
    ExternalPlugin(Arc<str>),
}

impl RackFxKind {
    pub fn parse(raw: &str) -> Result<Self, FormatError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(FormatError::EmptyField {
                field: "fx_chain.kind",
            });
        }
        if trimmed != raw {
            return Err(FormatError::UnknownCoreDeviceKind(raw.to_owned()));
        }
        if let Some(core) = CoreFxKind::from_wire_id(trimmed) {
            return Ok(Self::Core(core));
        }
        if validate_external_plugin_wire_id(trimmed) {
            return Ok(Self::ExternalPlugin(Arc::from(trimmed)));
        }
        Err(FormatError::UnknownCoreDeviceKind(raw.to_owned()))
    }

    #[must_use]
    pub fn wire_id(&self) -> &str {
        match self {
            Self::Core(k) => k.wire_id(),
            Self::ExternalPlugin(id) => id.as_ref(),
        }
    }

    #[must_use]
    pub fn display_name(&self) -> &str {
        match self {
            Self::Core(k) => k.display_name(),
            Self::ExternalPlugin(id) => id.as_ref(),
        }
    }

    #[must_use]
    pub const fn as_core(&self) -> Option<CoreFxKind> {
        match self {
            Self::Core(k) => Some(*k),
            Self::ExternalPlugin(_) => None,
        }
    }

    #[must_use]
    pub const fn is_external_plugin(&self) -> bool {
        matches!(self, Self::ExternalPlugin(_))
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        match self {
            Self::Core(_) => Ok(()),
            Self::ExternalPlugin(raw) => {
                if raw.as_ref().trim() == raw.as_ref() && validate_external_plugin_wire_id(raw) {
                    Ok(())
                } else {
                    Err(FormatError::UnknownCoreDeviceKind(raw.to_string()))
                }
            }
        }
    }
}

impl From<CoreFxKind> for RackFxKind {
    fn from(kind: CoreFxKind) -> Self {
        Self::Core(kind)
    }
}

impl TryFrom<String> for RackFxKind {
    type Error = FormatError;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        Self::parse(&raw)
    }
}

impl TryFrom<&str> for RackFxKind {
    type Error = FormatError;

    fn try_from(raw: &str) -> Result<Self, Self::Error> {
        Self::parse(raw)
    }
}

impl From<RackFxKind> for String {
    fn from(kind: RackFxKind) -> Self {
        kind.wire_id().to_owned()
    }
}

impl fmt::Display for RackFxKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.wire_id())
    }
}

// ---------------------------------------------------------------------------
// Rack Specs & 8-Knob Smart Macro Bindings
// ---------------------------------------------------------------------------

fn validate_and_normalize_params(
    raw_params: &BTreeMap<String, f64>,
    key_field: &'static str,
    val_field: &'static str,
) -> Result<BTreeMap<String, f64>, FormatError> {
    let mut normalized = BTreeMap::new();
    for (key, val) in raw_params {
        let trimmed = key.trim();
        if trimmed.is_empty() {
            return Err(FormatError::EmptyField { field: key_field });
        }
        validate_f64_range(val_field, *val, MIN_RACK_PARAM_VALUE, MAX_RACK_PARAM_VALUE)?;
        if normalized
            .insert(trimmed.to_owned(), round_norm_f64(*val))
            .is_some()
        {
            return Err(FormatError::DuplicateId {
                kind: key_field,
                id: trimmed.to_owned(),
            });
        }
    }
    Ok(normalized)
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawRackInstrumentSpec {
    kind: RackInstrumentKind,
    #[serde(default)]
    preset: Option<Arc<str>>,
    #[serde(default)]
    sfz: Option<Arc<str>>,
    #[serde(default)]
    params: BTreeMap<String, f64>,
    #[serde(default)]
    drum_pad_samples: BTreeMap<u8, DrumPadBinding>,
}

/// Validated primary instrument configuration for a track's [`CoreRackSpec`].
///
/// Scalar fields (`kind`, `preset`, `sfz`) precede `params` and `drum_pad_samples` so TOML output never triggers `ValueAfterTable`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawRackInstrumentSpec")]
pub struct RackInstrumentSpec {
    pub kind: RackInstrumentKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<Arc<str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sfz: Option<Arc<str>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, f64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub drum_pad_samples: BTreeMap<u8, DrumPadBinding>,
}

impl RackInstrumentSpec {
    pub fn new(
        kind: RackInstrumentKind,
        preset: Option<Arc<str>>,
        sfz: Option<Arc<str>>,
        params: BTreeMap<String, f64>,
    ) -> Result<Self, FormatError> {
        Self::with_drum_pad_samples(kind, preset, sfz, params, BTreeMap::new())
    }

    pub fn with_drum_pad_samples(
        kind: RackInstrumentKind,
        preset: Option<Arc<str>>,
        sfz: Option<Arc<str>>,
        params: BTreeMap<String, f64>,
        drum_pad_samples: BTreeMap<u8, DrumPadBinding>,
    ) -> Result<Self, FormatError> {
        kind.validate()?;
        let normalized_preset = match preset {
            Some(p) => {
                let trimmed = p.trim();
                if trimmed.is_empty() {
                    return Err(FormatError::EmptyField {
                        field: "instrument.preset",
                    });
                }
                if trimmed.len() == p.len() {
                    Some(p)
                } else {
                    Some(Arc::from(trimmed))
                }
            }
            None => None,
        };
        let normalized_sfz = match sfz {
            Some(s) => {
                if s.trim().is_empty() {
                    return Err(FormatError::EmptyField {
                        field: "instrument.sfz",
                    });
                }
                Some(s)
            }
            None => None,
        };
        let normalized_params =
            validate_and_normalize_params(&params, "instrument.params.key", "instrument.params")?;
        let mut normalized_pads = BTreeMap::new();
        for (pad_key, binding) in drum_pad_samples {
            if usize::from(pad_key) >= DRUM_PAD_COUNT {
                return Err(FormatError::OutOfRange {
                    field: "instrument.drum_pad_samples.pad_index",
                    value: f64::from(pad_key),
                    min: 0.0,
                    max: (DRUM_PAD_COUNT - 1) as f64,
                });
            }
            let clean = DrumPadBinding::new(
                binding.pad_index,
                binding.sample_path,
                binding.sample_name,
                binding.sample_sha256,
            )?;
            if clean.pad_index != pad_key {
                return Err(FormatError::InvalidToolArguments {
                    field: "instrument.drum_pad_samples",
                    reason: "drum pad map key must match binding.pad_index",
                });
            }
            normalized_pads.insert(pad_key, clean);
        }
        Ok(Self {
            kind,
            preset: normalized_preset,
            sfz: normalized_sfz,
            params: normalized_params,
            drum_pad_samples: normalized_pads,
        })
    }

    #[must_use]
    pub fn core(kind: CoreInstrumentKind) -> Self {
        Self {
            kind: RackInstrumentKind::Core(kind),
            preset: None,
            sfz: None,
            params: BTreeMap::new(),
            drum_pad_samples: BTreeMap::new(),
        }
    }

    /// Assigns a validated custom sample binding to `binding.pad_index` (`0..16`).
    pub fn set_drum_pad_sample(&mut self, binding: DrumPadBinding) -> Result<(), FormatError> {
        binding.validate()?;
        self.drum_pad_samples.insert(binding.pad_index, binding);
        Ok(())
    }

    /// Clears a custom sample override on `pad_index` (`0..16`), returning `true` if one was removed.
    pub fn clear_drum_pad_sample(&mut self, pad_index: u8) -> Result<bool, FormatError> {
        if usize::from(pad_index) >= DRUM_PAD_COUNT {
            return Err(FormatError::OutOfRange {
                field: "instrument.drum_pad_samples.pad_index",
                value: f64::from(pad_index),
                min: 0.0,
                max: (DRUM_PAD_COUNT - 1) as f64,
            });
        }
        Ok(self.drum_pad_samples.remove(&pad_index).is_some())
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        let _ = Self::with_drum_pad_samples(
            self.kind.clone(),
            self.preset.clone(),
            self.sfz.clone(),
            self.params.clone(),
            self.drum_pad_samples.clone(),
        )?;
        Ok(())
    }
}

impl TryFrom<RawRackInstrumentSpec> for RackInstrumentSpec {
    type Error = FormatError;

    fn try_from(raw: RawRackInstrumentSpec) -> Result<Self, Self::Error> {
        Self::with_drum_pad_samples(
            raw.kind,
            raw.preset,
            raw.sfz,
            raw.params,
            raw.drum_pad_samples,
        )
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawRackFxSpec {
    id: DeviceId,
    kind: RackFxKind,
    enabled: bool,
    #[serde(default)]
    params: BTreeMap<String, f64>,
}

/// Validated FX processor slot inside [`CoreRackSpec::fx_chain`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawRackFxSpec")]
pub struct RackFxSpec {
    pub id: DeviceId,
    pub kind: RackFxKind,
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, f64>,
}

impl RackFxSpec {
    pub fn new(
        id: DeviceId,
        kind: RackFxKind,
        enabled: bool,
        params: BTreeMap<String, f64>,
    ) -> Result<Self, FormatError> {
        if id.as_str() == RESERVED_INSTRUMENT_DEVICE_ID {
            return Err(FormatError::ReservedDeviceId(id.to_string()));
        }
        kind.validate()?;
        let normalized_params =
            validate_and_normalize_params(&params, "fx_chain.params.key", "fx_chain.params")?;
        Ok(Self {
            id,
            kind,
            enabled,
            params: normalized_params,
        })
    }

    pub fn core(id: DeviceId, kind: CoreFxKind, enabled: bool) -> Result<Self, FormatError> {
        Self::new(id, RackFxKind::Core(kind), enabled, BTreeMap::new())
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        let _ = Self::new(
            self.id.clone(),
            self.kind.clone(),
            self.enabled,
            self.params.clone(),
        )?;
        Ok(())
    }
}

impl TryFrom<RawRackFxSpec> for RackFxSpec {
    type Error = FormatError;

    fn try_from(raw: RawRackFxSpec) -> Result<Self, Self::Error> {
        Self::new(raw.id, raw.kind, raw.enabled, raw.params)
    }
}

/// Target device addressed by a [`MacroTargetRef`] (`"instrument"` or an FX [`DeviceId`]).
#[derive(
    Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(try_from = "String", into = "String")]
pub enum MacroTargetDevice {
    Instrument,
    Fx(DeviceId),
}

impl MacroTargetDevice {
    pub fn parse(raw: &str) -> Result<Self, FormatError> {
        if raw.trim().is_empty() {
            return Err(FormatError::EmptyField {
                field: "macros.targets.device",
            });
        }
        if raw == RESERVED_INSTRUMENT_DEVICE_ID {
            return Ok(Self::Instrument);
        }
        let id = DeviceId::new(raw)?;
        if id.as_str() == RESERVED_INSTRUMENT_DEVICE_ID {
            return Ok(Self::Instrument);
        }
        Ok(Self::Fx(id))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Instrument => RESERVED_INSTRUMENT_DEVICE_ID,
            Self::Fx(id) => id.as_str(),
        }
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        match self {
            Self::Instrument => Ok(()),
            Self::Fx(id) => {
                if id.as_str() == RESERVED_INSTRUMENT_DEVICE_ID {
                    Err(FormatError::ReservedDeviceId(id.to_string()))
                } else {
                    Ok(())
                }
            }
        }
    }
}

impl TryFrom<String> for MacroTargetDevice {
    type Error = FormatError;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        Self::parse(&raw)
    }
}

impl TryFrom<&str> for MacroTargetDevice {
    type Error = FormatError;

    fn try_from(raw: &str) -> Result<Self, Self::Error> {
        Self::parse(raw)
    }
}

impl From<MacroTargetDevice> for String {
    fn from(device: MacroTargetDevice) -> Self {
        device.as_str().to_owned()
    }
}

impl fmt::Display for MacroTargetDevice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawMacroTargetRef {
    device: MacroTargetDevice,
    param: Arc<str>,
    min: f64,
    max: f64,
}

/// Parameter range mapping driven by one of the 8 Smart Macro knobs.
///
/// Inverted ranges (`min > max`) are explicitly supported (`docs/04` §2.2).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawMacroTargetRef")]
pub struct MacroTargetRef {
    pub device: MacroTargetDevice,
    pub param: Arc<str>,
    pub min: f64,
    pub max: f64,
}

impl MacroTargetRef {
    pub fn new(
        device: MacroTargetDevice,
        param: impl Into<Arc<str>>,
        min: f64,
        max: f64,
    ) -> Result<Self, FormatError> {
        device.validate()?;
        let param = param.into();
        let trimmed = param.trim();
        if trimmed.is_empty() {
            return Err(FormatError::EmptyField {
                field: "macros.targets.param",
            });
        }
        validate_f64_range(
            "macros.targets.min",
            min,
            MIN_RACK_PARAM_VALUE,
            MAX_RACK_PARAM_VALUE,
        )?;
        validate_f64_range(
            "macros.targets.max",
            max,
            MIN_RACK_PARAM_VALUE,
            MAX_RACK_PARAM_VALUE,
        )?;
        let normalized_param = if trimmed.len() == param.len() {
            param
        } else {
            Arc::from(trimmed)
        };
        Ok(Self {
            device,
            param: normalized_param,
            min: round_norm_f64(min),
            max: round_norm_f64(max),
        })
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        let _ = Self::new(
            self.device.clone(),
            Arc::clone(&self.param),
            self.min,
            self.max,
        )?;
        Ok(())
    }

    /// Evaluates the physical parameter value at normalized `macro_value` (`0.0..=1.0`).
    #[must_use]
    pub fn evaluate(&self, macro_value: f64) -> f64 {
        let t = if macro_value.is_finite() {
            macro_value.clamp(0.0, 1.0)
        } else {
            0.0
        };
        round_norm_f64(self.min + (self.max - self.min) * t)
    }
}

impl TryFrom<RawMacroTargetRef> for MacroTargetRef {
    type Error = FormatError;

    fn try_from(raw: RawMacroTargetRef) -> Result<Self, Self::Error> {
        Self::new(raw.device, raw.param, raw.min, raw.max)
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawMacroBinding {
    #[schemars(range(min = 1, max = 8))]
    slot: u8,
    label: Arc<str>,
    #[schemars(range(min = 0.0, max = 1.0))]
    value: f64,
    #[serde(default)]
    targets: Vec<MacroTargetRef>,
}

/// Validated 8-Knob Smart Macro slot (`slot` in `1..=8`, `value` in `0.0..=1.0`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawMacroBinding")]
pub struct MacroBinding {
    pub slot: u8,
    pub label: Arc<str>,
    pub value: f64,
    #[serde(default, skip_serializing_if = "is_empty_arc_slice")]
    pub targets: Arc<[MacroTargetRef]>,
}

impl MacroBinding {
    pub fn new(
        slot: u8,
        label: impl Into<Arc<str>>,
        value: f64,
        targets: Vec<MacroTargetRef>,
    ) -> Result<Self, FormatError> {
        if slot == 0 || slot > MAX_MACRO_SLOTS {
            return Err(FormatError::InvalidMacroSlot(slot));
        }
        let label = label.into();
        let trimmed = label.trim();
        if trimmed.is_empty() {
            return Err(FormatError::EmptyField {
                field: "macros.label",
            });
        }
        validate_f64_range("macros.value", value, 0.0, 1.0)?;
        for target in &targets {
            target.validate()?;
        }
        let normalized_label = if trimmed.len() == label.len() {
            label
        } else {
            Arc::from(trimmed)
        };
        Ok(Self {
            slot,
            label: normalized_label,
            value: round_norm_f64(value),
            targets: Arc::from(targets),
        })
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        let _ = Self::new(
            self.slot,
            Arc::clone(&self.label),
            self.value,
            self.targets.to_vec(),
        )?;
        Ok(())
    }
}

impl TryFrom<RawMacroBinding> for MacroBinding {
    type Error = FormatError;

    fn try_from(raw: RawMacroBinding) -> Result<Self, Self::Error> {
        Self::new(raw.slot, raw.label, raw.value, raw.targets)
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawCoreRackSpec {
    instrument: RackInstrumentSpec,
    #[serde(default)]
    fx_chain: Vec<RackFxSpec>,
    #[serde(default)]
    macros: Vec<MacroBinding>,
}

/// Complete validated instrument, FX chain, and 8-Knob Smart Macro rack for a track.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawCoreRackSpec")]
pub struct CoreRackSpec {
    pub instrument: RackInstrumentSpec,
    #[serde(default, skip_serializing_if = "is_empty_arc_slice")]
    pub fx_chain: Arc<[RackFxSpec]>,
    #[serde(default, skip_serializing_if = "is_empty_arc_slice")]
    pub macros: Arc<[MacroBinding]>,
}

impl CoreRackSpec {
    pub fn new(
        instrument: RackInstrumentSpec,
        fx_chain: Vec<RackFxSpec>,
        mut macros: Vec<MacroBinding>,
    ) -> Result<Self, FormatError> {
        macros.sort_by_key(|m| m.slot);
        let spec = Self {
            instrument,
            fx_chain: Arc::from(fx_chain),
            macros: Arc::from(macros),
        };
        spec.validate()?;
        Ok(spec)
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        self.instrument.validate()?;
        let mut fx_ids = BTreeSet::new();
        for fx in self.fx_chain.iter() {
            fx.validate()?;
            if !fx_ids.insert(fx.id.clone()) {
                return Err(FormatError::DuplicateId {
                    kind: "DeviceId",
                    id: fx.id.to_string(),
                });
            }
        }
        let mut seen_slots = BTreeSet::new();
        let mut prev_slot = 0_u8;
        for mac in self.macros.iter() {
            mac.validate()?;
            if !seen_slots.insert(mac.slot) || mac.slot <= prev_slot {
                return Err(FormatError::InvalidMacroSlot(mac.slot));
            }
            prev_slot = mac.slot;
            for target in mac.targets.iter() {
                if let MacroTargetDevice::Fx(ref dev_id) = target.device
                    && !fx_ids.contains(dev_id)
                {
                    return Err(FormatError::UnknownMacroTargetDevice {
                        slot: mac.slot,
                        device: dev_id.to_string(),
                    });
                }
            }
        }
        Ok(())
    }

    /// Builds a musical out-of-the-box Core Rack with 8 labeled Smart Macro bindings.
    #[must_use]
    pub fn default_for_track(kind: TrackKind, is_percussion: bool) -> Self {
        let inst_kind = if is_percussion {
            CoreInstrumentKind::Drum
        } else if kind == TrackKind::Audio {
            CoreInstrumentKind::Loop
        } else {
            CoreInstrumentKind::Keys
        };
        let preset = match inst_kind {
            CoreInstrumentKind::Drum => "studio-boombap-kit",
            CoreInstrumentKind::Keys => "vintage-mk1-warm",
            CoreInstrumentKind::Poly => "warm-analog-poly",
            CoreInstrumentKind::Loop => "vinyl-atmos-loop",
        };
        let instrument = RackInstrumentSpec {
            kind: RackInstrumentKind::Core(inst_kind),
            preset: Some(Arc::from(preset)),
            sfz: None,
            params: BTreeMap::new(),
            drum_pad_samples: BTreeMap::new(),
        };

        match inst_kind {
            CoreInstrumentKind::Drum => build_default_drum_rack(instrument),
            CoreInstrumentKind::Loop => build_default_loop_rack(instrument),
            CoreInstrumentKind::Keys | CoreInstrumentKind::Poly => {
                build_default_keys_rack(instrument)
            }
        }
    }

    /// Evaluates effective instrument parameters: canonical `Core` defaults -> explicit overrides -> macro slots `1..=8`.
    #[must_use]
    pub fn effective_instrument_params(&self) -> BTreeMap<String, f64> {
        let mut out = BTreeMap::new();
        if let RackInstrumentKind::Core(core_kind) = self.instrument.kind {
            for desc in core_kind.canonical_params() {
                out.insert(desc.key.to_owned(), round_norm_f64(desc.default));
            }
        }
        for (k, v) in &self.instrument.params {
            out.insert(k.clone(), round_norm_f64(*v));
        }
        for slot in 1..=MAX_MACRO_SLOTS {
            if let Some(binding) = self.macro_for_slot(slot) {
                for target in binding.targets.iter() {
                    if target.device == MacroTargetDevice::Instrument {
                        out.insert(target.param.to_string(), target.evaluate(binding.value));
                    }
                }
            }
        }
        out
    }

    /// Evaluates effective FX parameters for `device_id`: canonical `Core` defaults -> explicit overrides -> macro slots `1..=8`.
    #[must_use]
    pub fn effective_fx_params(&self, device_id: &DeviceId) -> Option<BTreeMap<String, f64>> {
        let fx = self.fx_chain.iter().find(|f| f.id == *device_id)?;
        let mut out = BTreeMap::new();
        if let RackFxKind::Core(core_kind) = fx.kind {
            for desc in core_kind.canonical_params() {
                out.insert(desc.key.to_owned(), round_norm_f64(desc.default));
            }
        }
        for (k, v) in &fx.params {
            out.insert(k.clone(), round_norm_f64(*v));
        }
        for slot in 1..=MAX_MACRO_SLOTS {
            if let Some(binding) = self.macro_for_slot(slot) {
                for target in binding.targets.iter() {
                    if let MacroTargetDevice::Fx(ref target_id) = target.device
                        && target_id == device_id
                    {
                        out.insert(target.param.to_string(), target.evaluate(binding.value));
                    }
                }
            }
        }
        Some(out)
    }

    #[must_use]
    pub fn macro_for_slot(&self, slot: u8) -> Option<&MacroBinding> {
        self.macros.iter().find(|m| m.slot == slot)
    }

    #[must_use]
    pub fn macro_value_or_default(&self, slot: u8) -> (Arc<str>, f64) {
        if let Some(binding) = self.macro_for_slot(slot) {
            return (Arc::clone(&binding.label), binding.value);
        }
        let label = slot
            .checked_sub(1)
            .and_then(|idx| DEFAULT_CORE_MACRO_LABELS.get(usize::from(idx)))
            .copied()
            .unwrap_or("Macro");
        (Arc::from(label), 0.5)
    }
}

impl TryFrom<RawCoreRackSpec> for CoreRackSpec {
    type Error = FormatError;

    fn try_from(raw: RawCoreRackSpec) -> Result<Self, Self::Error> {
        Self::new(raw.instrument, raw.fx_chain, raw.macros)
    }
}

fn fallback_empty_macros_rack(instrument: RackInstrumentSpec) -> CoreRackSpec {
    let macros: Vec<MacroBinding> = DEFAULT_CORE_MACRO_LABELS
        .iter()
        .enumerate()
        .map(|(idx, label)| MacroBinding {
            slot: (idx as u8).saturating_add(1),
            label: Arc::from(*label),
            value: 0.5,
            targets: Arc::from([]),
        })
        .collect();
    CoreRackSpec {
        instrument,
        fx_chain: Arc::from([]),
        macros: Arc::from(macros),
    }
}

fn target_ref(
    device: MacroTargetDevice,
    param: &'static str,
    min: f64,
    max: f64,
) -> MacroTargetRef {
    MacroTargetRef {
        device,
        param: Arc::from(param),
        min,
        max,
    }
}

fn macro_slot(slot: u8, value: f64, targets: Vec<MacroTargetRef>) -> MacroBinding {
    let label = DEFAULT_CORE_MACRO_LABELS
        .get(usize::from(slot.saturating_sub(1)))
        .copied()
        .unwrap_or("Macro");
    MacroBinding {
        slot,
        label: Arc::from(label),
        value,
        targets: Arc::from(targets),
    }
}

fn build_default_drum_rack(instrument: RackInstrumentSpec) -> CoreRackSpec {
    let (Ok(fx_eq), Ok(fx_comp), Ok(fx_sat), Ok(fx_reverb)) = (
        DeviceId::new("fx_eq"),
        DeviceId::new("fx_comp"),
        DeviceId::new("fx_sat"),
        DeviceId::new("fx_reverb"),
    ) else {
        return fallback_empty_macros_rack(instrument);
    };

    let mut comp_params = BTreeMap::new();
    comp_params.insert("use_sidechain".to_owned(), 0.0);

    let mut reverb_params = BTreeMap::new();
    reverb_params.insert("mix".to_owned(), 0.08);

    let fx_chain = vec![
        RackFxSpec {
            id: fx_eq.clone(),
            kind: RackFxKind::Core(CoreFxKind::ParametricEq4),
            enabled: true,
            params: BTreeMap::new(),
        },
        RackFxSpec {
            id: fx_comp.clone(),
            kind: RackFxKind::Core(CoreFxKind::SidechainComp),
            enabled: true,
            params: comp_params,
        },
        RackFxSpec {
            id: fx_sat.clone(),
            kind: RackFxKind::Core(CoreFxKind::TapeSaturator),
            enabled: true,
            params: BTreeMap::new(),
        },
        RackFxSpec {
            id: fx_reverb.clone(),
            kind: RackFxKind::Core(CoreFxKind::LushReverb),
            enabled: true,
            params: reverb_params,
        },
    ];

    let macros = vec![
        macro_slot(
            1,
            0.45,
            vec![
                target_ref(MacroTargetDevice::Fx(fx_sat.clone()), "tone", 0.2, -0.35),
                target_ref(
                    MacroTargetDevice::Fx(fx_eq.clone()),
                    "low_gain_db",
                    -1.5,
                    3.5,
                ),
            ],
        ),
        macro_slot(
            2,
            0.5,
            vec![target_ref(
                MacroTargetDevice::Instrument,
                "lpf_hz",
                4_000.0,
                19_500.0,
            )],
        ),
        macro_slot(
            3,
            0.55,
            vec![
                target_ref(MacroTargetDevice::Instrument, "punch", 0.15, 0.9),
                target_ref(MacroTargetDevice::Fx(fx_comp), "ratio", 1.5, 6.0),
            ],
        ),
        macro_slot(
            4,
            0.2,
            vec![target_ref(
                MacroTargetDevice::Fx(fx_reverb.clone()),
                "mix",
                0.0,
                0.35,
            )],
        ),
        macro_slot(
            5,
            0.3,
            vec![target_ref(
                MacroTargetDevice::Fx(fx_sat),
                "drive",
                0.05,
                0.7,
            )],
        ),
        macro_slot(
            6,
            0.4,
            vec![target_ref(
                MacroTargetDevice::Instrument,
                "decay_scale",
                0.5,
                1.8,
            )],
        ),
        macro_slot(
            7,
            0.5,
            vec![
                target_ref(MacroTargetDevice::Instrument, "pan_spread", 0.0, 1.0),
                target_ref(MacroTargetDevice::Fx(fx_reverb), "width", 0.3, 1.0),
            ],
        ),
        macro_slot(
            8,
            0.4,
            vec![target_ref(
                MacroTargetDevice::Fx(fx_eq),
                "high_gain_db",
                -2.0,
                4.5,
            )],
        ),
    ];

    CoreRackSpec {
        instrument,
        fx_chain: Arc::from(fx_chain),
        macros: Arc::from(macros),
    }
}

fn build_default_keys_rack(instrument: RackInstrumentSpec) -> CoreRackSpec {
    let (Ok(fx_eq), Ok(fx_sat), Ok(fx_delay), Ok(fx_reverb)) = (
        DeviceId::new("fx_eq"),
        DeviceId::new("fx_sat"),
        DeviceId::new("fx_delay"),
        DeviceId::new("fx_reverb"),
    ) else {
        return fallback_empty_macros_rack(instrument);
    };

    let fx_chain = vec![
        RackFxSpec {
            id: fx_eq.clone(),
            kind: RackFxKind::Core(CoreFxKind::ParametricEq4),
            enabled: true,
            params: BTreeMap::new(),
        },
        RackFxSpec {
            id: fx_sat.clone(),
            kind: RackFxKind::Core(CoreFxKind::TapeSaturator),
            enabled: true,
            params: BTreeMap::new(),
        },
        RackFxSpec {
            id: fx_delay.clone(),
            kind: RackFxKind::Core(CoreFxKind::ChorusDelay),
            enabled: true,
            params: BTreeMap::new(),
        },
        RackFxSpec {
            id: fx_reverb.clone(),
            kind: RackFxKind::Core(CoreFxKind::LushReverb),
            enabled: true,
            params: BTreeMap::new(),
        },
    ];

    let macros = vec![
        macro_slot(
            1,
            0.45,
            vec![
                target_ref(MacroTargetDevice::Fx(fx_sat.clone()), "tone", 0.2, -0.35),
                target_ref(MacroTargetDevice::Instrument, "tine_bell", 0.5, 0.15),
            ],
        ),
        macro_slot(
            2,
            0.5,
            vec![target_ref(
                MacroTargetDevice::Instrument,
                "brightness",
                0.15,
                0.95,
            )],
        ),
        macro_slot(
            3,
            0.45,
            vec![target_ref(
                MacroTargetDevice::Instrument,
                "vel_sens",
                0.25,
                1.0,
            )],
        ),
        macro_slot(
            4,
            0.3,
            vec![
                target_ref(MacroTargetDevice::Fx(fx_reverb.clone()), "mix", 0.0, 0.48),
                target_ref(MacroTargetDevice::Fx(fx_reverb.clone()), "decay", 0.8, 3.6),
            ],
        ),
        macro_slot(
            5,
            0.25,
            vec![target_ref(
                MacroTargetDevice::Fx(fx_sat),
                "drive",
                0.05,
                0.65,
            )],
        ),
        macro_slot(
            6,
            0.35,
            vec![
                target_ref(MacroTargetDevice::Instrument, "tremolo_depth", 0.0, 0.75),
                target_ref(MacroTargetDevice::Fx(fx_delay), "chorus_depth", 0.05, 0.65),
            ],
        ),
        macro_slot(
            7,
            0.6,
            vec![
                target_ref(MacroTargetDevice::Instrument, "stereo_width", 0.1, 1.0),
                target_ref(MacroTargetDevice::Fx(fx_reverb), "width", 0.3, 1.0),
            ],
        ),
        macro_slot(
            8,
            0.4,
            vec![target_ref(
                MacroTargetDevice::Fx(fx_eq),
                "high_gain_db",
                -2.0,
                5.0,
            )],
        ),
    ];

    CoreRackSpec {
        instrument,
        fx_chain: Arc::from(fx_chain),
        macros: Arc::from(macros),
    }
}

fn build_default_loop_rack(instrument: RackInstrumentSpec) -> CoreRackSpec {
    let (Ok(fx_eq), Ok(fx_sat), Ok(fx_delay), Ok(fx_reverb)) = (
        DeviceId::new("fx_eq"),
        DeviceId::new("fx_sat"),
        DeviceId::new("fx_delay"),
        DeviceId::new("fx_reverb"),
    ) else {
        return fallback_empty_macros_rack(instrument);
    };

    let fx_chain = vec![
        RackFxSpec {
            id: fx_eq.clone(),
            kind: RackFxKind::Core(CoreFxKind::ParametricEq4),
            enabled: true,
            params: BTreeMap::new(),
        },
        RackFxSpec {
            id: fx_sat.clone(),
            kind: RackFxKind::Core(CoreFxKind::TapeSaturator),
            enabled: true,
            params: BTreeMap::new(),
        },
        RackFxSpec {
            id: fx_delay.clone(),
            kind: RackFxKind::Core(CoreFxKind::ChorusDelay),
            enabled: true,
            params: BTreeMap::new(),
        },
        RackFxSpec {
            id: fx_reverb.clone(),
            kind: RackFxKind::Core(CoreFxKind::LushReverb),
            enabled: true,
            params: BTreeMap::new(),
        },
    ];

    let macros = vec![
        macro_slot(
            1,
            0.45,
            vec![
                target_ref(MacroTargetDevice::Fx(fx_sat.clone()), "tone", 0.2, -0.35),
                target_ref(
                    MacroTargetDevice::Fx(fx_eq.clone()),
                    "low_gain_db",
                    -2.0,
                    3.0,
                ),
            ],
        ),
        macro_slot(
            2,
            0.55,
            vec![target_ref(
                MacroTargetDevice::Instrument,
                "lpf_hz",
                2_500.0,
                19_000.0,
            )],
        ),
        macro_slot(
            3,
            0.4,
            vec![target_ref(
                MacroTargetDevice::Fx(fx_eq.clone()),
                "mid1_gain_db",
                -2.0,
                4.0,
            )],
        ),
        macro_slot(
            4,
            0.3,
            vec![target_ref(
                MacroTargetDevice::Fx(fx_reverb.clone()),
                "mix",
                0.0,
                0.5,
            )],
        ),
        macro_slot(
            5,
            0.25,
            vec![target_ref(
                MacroTargetDevice::Fx(fx_sat),
                "drive",
                0.05,
                0.65,
            )],
        ),
        macro_slot(
            6,
            0.3,
            vec![
                target_ref(MacroTargetDevice::Fx(fx_delay.clone()), "mix", 0.0, 0.4),
                target_ref(MacroTargetDevice::Fx(fx_delay), "chorus_depth", 0.05, 0.7),
            ],
        ),
        macro_slot(
            7,
            0.7,
            vec![
                target_ref(MacroTargetDevice::Instrument, "width", 0.0, 1.0),
                target_ref(MacroTargetDevice::Fx(fx_reverb), "width", 0.3, 1.0),
            ],
        ),
        macro_slot(
            8,
            0.4,
            vec![target_ref(
                MacroTargetDevice::Fx(fx_eq),
                "high_gain_db",
                -2.0,
                5.0,
            )],
        ),
    ];

    CoreRackSpec {
        instrument,
        fx_chain: Arc::from(fx_chain),
        macros: Arc::from(macros),
    }
}
