//! Control-plane pre-synthesized audio buffers, `.sfz` subset parser, and pre-allocated delay lines.
//!
//! Everything in this module executes exclusively on non-RT control threads during [`crate::GraphCompiler::compile`].
//! Real-time callbacks only read immutable sample slices or mutate pre-allocated delay buffers in place.

use crate::error::EngineError;
use core::f32::consts::TAU;
use isor_core::{CoreError, MAX_SAMPLE_RATE, MIN_SAMPLE_RATE};
use isor_protocol::DecodedAudioBuffer;
use rubato::audioadapter_buffers::direct::SequentialSliceOfVecs;
use rubato::{
    Async, Fft, FixedAsync, FixedSync, Resampler, SincInterpolationParameters,
    SincInterpolationType, WindowFunction,
};
use std::collections::{HashMap, VecDeque};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::UNIX_EPOCH;
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;

/// Maximum supported hardware sample rate for pre-allocated RT delay lines (`192 kHz`).
pub const MAX_RT_SAMPLE_RATE: u32 = 192_000;

/// Canonical base sample rate of pre-synthesized drum, wavetable, and loop PCM assets (`48 kHz`).
pub const ASSET_SAMPLE_RATE: f32 = 48_000.0;

/// Number of pads in [`StudioDrumKit`] (`MIDI 36..=51`).
pub const DRUM_PAD_COUNT: usize = 16;

/// Maximum pre-allocated delay frames per channel for `ChorusDelay` ping-pong delay (`~1.36s @ 192kHz`, `~5.46s @ 48kHz`).
pub const MAX_PING_PONG_DELAY_FRAMES: usize = 262_144;

/// Maximum pre-allocated chorus modulation delay frames per channel (`~42ms @ 192kHz`).
pub const MAX_CHORUS_DELAY_FRAMES: usize = 8_192;

/// Maximum pre-allocated reverb pre-delay frames per channel (`> 250ms @ 192kHz`).
pub const MAX_REVERB_PREDELAY_FRAMES: usize = 48_128;

/// Maximum pre-allocated frames per FDN-8 branch (`> 85ms @ 192kHz`).
pub const MAX_FDN_BRANCH_FRAMES: usize = 16_384;

/// Number of feedback branches in `LushReverb` (`FDN-8`).
pub const FDN_BRANCH_COUNT: usize = 8;

/// Pre-synthesized mono PCM drum pad with natural studio pan and default hi-hat choke membership.
#[derive(Clone, Debug)]
pub struct DrumPadSample {
    pub samples: Arc<[f32]>,
    pub sample_rate: f32,
    pub base_pan: f32,
    pub is_hihat: bool,
}

/// Complete 16-pad deterministic studio drum kit (`Kick`, `Rim`, `Snare`, `Clap`, `Hats`, `Toms`, `Cymbals`, `Percs`).
#[derive(Clone, Debug)]
pub struct StudioDrumKit {
    pub pads: [DrumPadSample; DRUM_PAD_COUNT],
}

static STUDIO_DRUM_KIT: OnceLock<StudioDrumKit> = OnceLock::new();

/// Returns the process-wide cached 16-pad deterministic [`StudioDrumKit`].
#[must_use]
pub fn default_studio_drum_kit() -> &'static StudioDrumKit {
    STUDIO_DRUM_KIT.get_or_init(synthesize_studio_drum_kit)
}

/// Maps any 7-bit MIDI note (`0..=127`) onto one of the 16 `IsorDrum` pads (`0..16`).
///
/// - `36..=51` (`C2..=D#3`): Direct 1-to-1 pad mapping (`0..=15`).
/// - `35` (GM Acoustic Bass Drum): Pad `0` (Kick).
/// - `24..=34` (`C1..=A#1` score grid notation): Maps octave-shifted to `0..=10` (`C1` -> Kick, `D1` -> Snare, `F#1` -> Closed HH, `A#1` -> Open HH).
/// - `52..=59` (GM extended cymbals/percussion): Maps to Crash (`13`), Perc (`14`), or Ride (`15`).
/// - All other notes wrap cleanly modulo `16`.
#[inline]
#[must_use]
pub const fn map_midi_note_to_drum_pad(note: u8) -> usize {
    match note {
        36..=51 => (note - 36) as usize,
        35 => 0,
        24..=34 => (note - 24) as usize,
        52 | 55 | 57 => 13,
        53 | 59 => 15,
        54 | 56 | 58 => 14,
        other => (other as usize) & 0x0F,
    }
}

#[inline]
fn next_noise(state: &mut u32) -> f32 {
    let mut x = if *state == 0 { 0x9E37_79B9 } else { *state };
    x ^= x << 13;
    x ^= x >> 17;
    x ^= x << 5;
    *state = x;
    ((x >> 8) as f32) * (1.0 / 8_388_608.0) - 1.0
}

fn synthesize_studio_drum_kit() -> StudioDrumKit {
    let sr = ASSET_SAMPLE_RATE;
    StudioDrumKit {
        pads: [
            // 0: MIDI 36 (C2) - Kick
            DrumPadSample {
                samples: synth_kick(sr),
                sample_rate: sr,
                base_pan: 0.0,
                is_hihat: false,
            },
            // 1: MIDI 37 (C#2) - Rimshot
            DrumPadSample {
                samples: synth_rim(sr),
                sample_rate: sr,
                base_pan: -0.08,
                is_hihat: false,
            },
            // 2: MIDI 38 (D2) - Studio Snare
            DrumPadSample {
                samples: synth_snare(sr, 185.0, 0.34, 0x1357_2468),
                sample_rate: sr,
                base_pan: 0.0,
                is_hihat: false,
            },
            // 3: MIDI 39 (D#2) - Hand Clap
            DrumPadSample {
                samples: synth_clap(sr),
                sample_rate: sr,
                base_pan: 0.10,
                is_hihat: false,
            },
            // 4: MIDI 40 (E2) - Tight Snare
            DrumPadSample {
                samples: synth_snare(sr, 232.0, 0.24, 0x2468_ACE1),
                sample_rate: sr,
                base_pan: 0.05,
                is_hihat: false,
            },
            // 5: MIDI 41 (F2) - Low Tom
            DrumPadSample {
                samples: synth_tom(sr, 128.0, 78.0, 0.38),
                sample_rate: sr,
                base_pan: -0.36,
                is_hihat: false,
            },
            // 6: MIDI 42 (F#2) - Closed Hi-Hat (Choke Group)
            DrumPadSample {
                samples: synth_hihat(sr, 0.065, 28.0, 0x51A7_C105),
                sample_rate: sr,
                base_pan: 0.22,
                is_hihat: true,
            },
            // 7: MIDI 43 (G2) - Floor Tom
            DrumPadSample {
                samples: synth_tom(sr, 106.0, 64.0, 0.42),
                sample_rate: sr,
                base_pan: -0.45,
                is_hihat: false,
            },
            // 8: MIDI 44 (G#2) - Pedal Hi-Hat (Choke Group)
            DrumPadSample {
                samples: synth_hihat(sr, 0.085, 22.0, 0x77AA_33CC),
                sample_rate: sr,
                base_pan: 0.20,
                is_hihat: true,
            },
            // 9: MIDI 45 (A2) - Mid Tom
            DrumPadSample {
                samples: synth_tom(sr, 176.0, 112.0, 0.34),
                sample_rate: sr,
                base_pan: -0.10,
                is_hihat: false,
            },
            // 10: MIDI 46 (A#2) - Open Hi-Hat (Choke Group — long ring for choke contrast)
            DrumPadSample {
                samples: synth_hihat(sr, 0.68, 4.2, 0x0FE2_8899),
                sample_rate: sr,
                base_pan: 0.24,
                is_hihat: true,
            },
            // 11: MIDI 47 (B2) - High-Mid Tom
            DrumPadSample {
                samples: synth_tom(sr, 216.0, 142.0, 0.30),
                sample_rate: sr,
                base_pan: 0.16,
                is_hihat: false,
            },
            // 12: MIDI 48 (C3) - High Tom
            DrumPadSample {
                samples: synth_tom(sr, 268.0, 178.0, 0.28),
                sample_rate: sr,
                base_pan: 0.34,
                is_hihat: false,
            },
            // 13: MIDI 49 (C#3) - Crash Cymbal
            DrumPadSample {
                samples: synth_cymbal(sr, 0.95, 3.1, 410.0, 0xC2A5_4411),
                sample_rate: sr,
                base_pan: -0.42,
                is_hihat: false,
            },
            // 14: MIDI 50 (D3) - Studio Perc / Clav-Bell
            DrumPadSample {
                samples: synth_perc(sr),
                sample_rate: sr,
                base_pan: -0.22,
                is_hihat: false,
            },
            // 15: MIDI 51 (D#3) - Ride Cymbal
            DrumPadSample {
                samples: synth_cymbal(sr, 0.88, 3.6, 565.0, 0x21DE_9977),
                sample_rate: sr,
                base_pan: 0.44,
                is_hihat: false,
            },
        ],
    }
}

fn synth_kick(sr: f32) -> Arc<[f32]> {
    let len = (0.42 * sr) as usize;
    let mut out = Vec::with_capacity(len);
    let mut phase = 0.0_f32;
    let mut rng = 0x4B1C_CAFE_u32;
    for i in 0..len {
        let t = (i as f32) / sr;
        let freq = 48.0 + 122.0 * (-t * 48.0).exp();
        phase = (phase + freq / sr).fract();
        let body = (TAU * phase).sin() * (-t * 7.8).exp();
        let click = next_noise(&mut rng) * (-t * 240.0).exp() * 0.28;
        let sample = ((body * 1.25 + click).tanh() * 0.88).clamp(-1.0, 1.0);
        out.push(apply_tail_fade(sample, i, len));
    }
    Arc::from(out)
}

fn synth_rim(sr: f32) -> Arc<[f32]> {
    let len = (0.11 * sr) as usize;
    let mut out = Vec::with_capacity(len);
    let mut rng = 0x21AA_7711_u32;
    for i in 0..len {
        let t = (i as f32) / sr;
        let woody =
            ((TAU * 465.0 * t).sin() * 0.55 + (TAU * 1_190.0 * t).sin() * 0.45) * (-t * 58.0).exp();
        let snap = next_noise(&mut rng) * (-t * 165.0).exp() * 0.45;
        let sample = ((woody + snap) * 1.3).tanh() * 0.82;
        out.push(apply_tail_fade(sample, i, len));
    }
    Arc::from(out)
}

fn synth_snare(sr: f32, body_hz: f32, dur_s: f32, seed: u32) -> Arc<[f32]> {
    let len = (dur_s * sr) as usize;
    let mut out = Vec::with_capacity(len);
    let mut phase1 = 0.0_f32;
    let mut phase2 = 0.0_f32;
    let mut rng = seed;
    let mut hp_prev = 0.0_f32;
    for i in 0..len {
        let t = (i as f32) / sr;
        let f1 = body_hz + 55.0 * (-t * 60.0).exp();
        let f2 = body_hz * 1.78;
        phase1 = (phase1 + f1 / sr).fract();
        phase2 = (phase2 + f2 / sr).fract();
        let drum = ((TAU * phase1).sin() * 0.65 + (TAU * phase2).sin() * 0.35) * (-t * 24.0).exp();
        let raw_n = next_noise(&mut rng);
        let wire_n = raw_n - 0.72 * hp_prev;
        hp_prev = raw_n;
        let wires = wire_n * (-t * 13.5).exp() * 0.58;
        let sample = ((drum + wires) * 1.2).tanh() * 0.85;
        out.push(apply_tail_fade(sample, i, len));
    }
    Arc::from(out)
}

fn synth_clap(sr: f32) -> Arc<[f32]> {
    let len = (0.30 * sr) as usize;
    let mut out = Vec::with_capacity(len);
    let mut rng = 0xC1A9_5533_u32;
    let mut bp = 0.0_f32;
    for i in 0..len {
        let t = (i as f32) / sr;
        let env = if t < 0.010 {
            (-(t) * 160.0).exp()
        } else if t < 0.021 {
            (-(t - 0.010) * 160.0).exp() * 0.92
        } else if t < 0.032 {
            (-(t - 0.021) * 150.0).exp() * 0.88
        } else {
            (-(t - 0.032) * 16.0).exp() * 0.72
        };
        let n = next_noise(&mut rng);
        bp = 0.45 * bp + 0.55 * n;
        let crisp = n - bp * 0.65;
        let sample = (crisp * env * 1.35).tanh() * 0.82;
        out.push(apply_tail_fade(sample, i, len));
    }
    Arc::from(out)
}

fn synth_tom(sr: f32, start_hz: f32, end_hz: f32, dur_s: f32) -> Arc<[f32]> {
    let len = (dur_s * sr) as usize;
    let mut out = Vec::with_capacity(len);
    let mut phase = 0.0_f32;
    for i in 0..len {
        let t = (i as f32) / sr;
        let freq = end_hz + (start_hz - end_hz) * (-t * 26.0).exp();
        phase = (phase + freq / sr).fract();
        let body = ((TAU * phase).sin() + 0.18 * (2.0 * TAU * phase).sin()) * (-t * 9.5).exp();
        let sample = (body * 1.1).tanh() * 0.84;
        out.push(apply_tail_fade(sample, i, len));
    }
    Arc::from(out)
}

fn synth_hihat(sr: f32, dur_s: f32, decay_rate: f32, seed: u32) -> Arc<[f32]> {
    const RATIOS: [f32; 6] = [1.0, 1.4471, 1.6170, 1.9265, 2.5028, 2.6637];
    let len = (dur_s * sr) as usize;
    let mut out = Vec::with_capacity(len);
    let mut phases = [0.0_f32; 6];
    let mut rng = seed;
    let mut prev_x = 0.0_f32;
    let mut prev_y = 0.0_f32;
    let base_hz = 3_420.0_f32;
    for i in 0..len {
        let t = (i as f32) / sr;
        let mut metal = 0.0_f32;
        for (p, &ratio) in phases.iter_mut().zip(RATIOS.iter()) {
            let f = (base_hz * ratio).min(0.44 * sr);
            *p = (*p + f / sr).fract();
            metal += if *p < 0.5 { 1.0 } else { -1.0 };
        }
        let air = next_noise(&mut rng) * 0.45;
        let raw = metal * (1.0 / 6.0) + air;
        // High-pass metallic sheen around 4.5 kHz.
        let hp = 0.72 * (prev_y + raw - prev_x);
        prev_x = raw;
        prev_y = hp;
        let attack = (t * 1_200.0).min(1.0);
        let env = attack * (-t * decay_rate).exp();
        let sample = (hp * env * 1.25).tanh() * 0.76;
        out.push(apply_tail_fade(sample, i, len));
    }
    Arc::from(out)
}

fn synth_cymbal(sr: f32, dur_s: f32, decay_rate: f32, base_hz: f32, seed: u32) -> Arc<[f32]> {
    const RATIOS: [f32; 6] = [1.0, 1.372, 1.791, 2.418, 3.164, 4.087];
    let len = (dur_s * sr) as usize;
    let mut out = Vec::with_capacity(len);
    let mut phases = [0.0_f32; 6];
    let mut rng = seed;
    let mut prev = 0.0_f32;
    for i in 0..len {
        let t = (i as f32) / sr;
        let mut sum = 0.0_f32;
        for (idx, (p, &ratio)) in phases.iter_mut().zip(RATIOS.iter()).enumerate() {
            let f = (base_hz * ratio * (1.0 + 0.004 * (idx as f32))).min(0.44 * sr);
            *p = (*p + f / sr).fract();
            sum += (TAU * *p).sin();
        }
        let n = next_noise(&mut rng);
        let hp_n = n - 0.65 * prev;
        prev = n;
        let env = (t * 900.0).min(1.0) * (-t * decay_rate).exp();
        let sample = ((sum * 0.14 + hp_n * 0.28) * env * 1.35).tanh() * 0.78;
        out.push(apply_tail_fade(sample, i, len));
    }
    Arc::from(out)
}

fn synth_perc(sr: f32) -> Arc<[f32]> {
    let len = (0.19 * sr) as usize;
    let mut out = Vec::with_capacity(len);
    for i in 0..len {
        let t = (i as f32) / sr;
        let c1 = (TAU * 542.0 * t).sin();
        let c2 = (TAU * 814.0 * t).sin();
        let env = (-t * 21.0).exp();
        let sample = ((c1 * 0.62 + c2 * 0.38) * env * 1.15).tanh() * 0.80;
        out.push(apply_tail_fade(sample, i, len));
    }
    Arc::from(out)
}

#[inline]
fn apply_tail_fade(sample: f32, idx: usize, len: usize) -> f32 {
    let fade = 128usize.min(len / 4).max(1);
    let rem = len.saturating_sub(1).saturating_sub(idx);
    if rem < fade {
        sample * ((rem as f32) / (fade as f32))
    } else {
        sample
    }
}

// ---------------------------------------------------------------------------
// Control-Plane `.sfz` Subset Parser & Multi-Harmonic Sample Generators
// ---------------------------------------------------------------------------

/// Loop playback mode for an [`SfzRegion`].
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum SfzLoopMode {
    NoLoop,
    #[default]
    LoopContinuous,
    LoopSustain,
    OneShot,
}

/// Built-in multi-harmonic waveform/sample generator backing [`SfzRegion::sample`].
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum SfzBuiltinSample {
    #[default]
    Rhodes,
    Piano,
    Bass,
    Strings,
    Sine,
    Triangle,
    Saw,
}

/// Pre-synthesized single/multi-cycle looped PCM buffer for an [`SfzBuiltinSample`].
#[derive(Clone, Debug)]
pub struct SfzSampleData {
    pub pcm: Arc<[f32]>,
    pub sample_rate: f32,
    pub base_freq_hz: f32,
    pub default_loop_start: usize,
    pub default_loop_end: usize,
}

/// Compiled, validated `.sfz` region ready for zero-allocation RT lookup in `IsorKeys`.
#[derive(Clone, Debug)]
pub struct SfzRegion {
    pub lokey: u8,
    pub hikey: u8,
    pub lovel: u8,
    pub hivel: u8,
    pub pitch_keycenter: u8,
    pub tune_cents: f32,
    pub loop_mode: SfzLoopMode,
    pub loop_start: usize,
    pub loop_end: usize,
    pub ampeg_attack_s: Option<f32>,
    pub ampeg_hold_s: f32,
    pub ampeg_decay_s: Option<f32>,
    pub ampeg_sustain: Option<f32>,
    pub ampeg_release_s: Option<f32>,
    pub pan: f32,
    pub volume_db: f32,
    pub sample_kind: SfzBuiltinSample,
    pub sample_data: SfzSampleData,
}

#[derive(Clone, Debug)]
struct SfzOpcodes {
    lokey: u8,
    hikey: u8,
    lovel: u8,
    hivel: u8,
    pitch_keycenter: u8,
    tune_cents: f32,
    loop_mode: Option<SfzLoopMode>,
    loop_start: Option<usize>,
    loop_end: Option<usize>,
    ampeg_attack_s: Option<f32>,
    ampeg_hold_s: f32,
    ampeg_decay_s: Option<f32>,
    ampeg_sustain: Option<f32>,
    ampeg_release_s: Option<f32>,
    pan: f32,
    volume_db: f32,
    sample_kind: SfzBuiltinSample,
}

impl Default for SfzOpcodes {
    fn default() -> Self {
        Self {
            lokey: 0,
            hikey: 127,
            lovel: 0,
            hivel: 127,
            pitch_keycenter: 60,
            tune_cents: 0.0,
            loop_mode: None,
            loop_start: None,
            loop_end: None,
            ampeg_attack_s: None,
            ampeg_hold_s: 0.0,
            ampeg_decay_s: None,
            ampeg_sustain: None,
            ampeg_release_s: None,
            pan: 0.0,
            volume_db: 0.0,
            sample_kind: SfzBuiltinSample::Rhodes,
        }
    }
}

struct BuiltinWaveBank {
    rhodes: SfzSampleData,
    piano: SfzSampleData,
    bass: SfzSampleData,
    strings: SfzSampleData,
    sine: SfzSampleData,
    triangle: SfzSampleData,
    saw: SfzSampleData,
}

static BUILTIN_WAVE_BANK: OnceLock<BuiltinWaveBank> = OnceLock::new();

fn builtin_wave_bank() -> &'static BuiltinWaveBank {
    BUILTIN_WAVE_BANK.get_or_init(|| BuiltinWaveBank {
        rhodes: build_periodic_table(SfzBuiltinSample::Rhodes),
        piano: build_periodic_table(SfzBuiltinSample::Piano),
        bass: build_periodic_table(SfzBuiltinSample::Bass),
        strings: build_periodic_table(SfzBuiltinSample::Strings),
        sine: build_periodic_table(SfzBuiltinSample::Sine),
        triangle: build_periodic_table(SfzBuiltinSample::Triangle),
        saw: build_periodic_table(SfzBuiltinSample::Saw),
    })
}

/// Returns the pre-synthesized [`SfzSampleData`] for a built-in generator kind.
#[must_use]
pub fn builtin_sfz_sample(kind: SfzBuiltinSample) -> SfzSampleData {
    let bank = builtin_wave_bank();
    match kind {
        SfzBuiltinSample::Rhodes => bank.rhodes.clone(),
        SfzBuiltinSample::Piano => bank.piano.clone(),
        SfzBuiltinSample::Bass => bank.bass.clone(),
        SfzBuiltinSample::Strings => bank.strings.clone(),
        SfzBuiltinSample::Sine => bank.sine.clone(),
        SfzBuiltinSample::Triangle => bank.triangle.clone(),
        SfzBuiltinSample::Saw => bank.saw.clone(),
    }
}

fn build_periodic_table(kind: SfzBuiltinSample) -> SfzSampleData {
    // 2048-sample single-cycle / multi-cycle exact-integer-period wavetable (`f0 = 48_000 / 256 = 187.5 Hz`,
    // 8 exact cycles in 2048 samples so ensemble chorus beating in `*strings` / `*piano` loops seamlessly!).
    const TABLE_LEN: usize = 2_048;
    const CYCLES: f32 = 8.0;
    let base_freq_hz = ASSET_SAMPLE_RATE * (CYCLES / (TABLE_LEN as f32));
    let mut buf = Vec::with_capacity(TABLE_LEN);
    let mut peak = 1e-4_f32;

    for i in 0..TABLE_LEN {
        let norm = (i as f32) / (TABLE_LEN as f32);
        let ph = TAU * CYCLES * norm;
        let s = match kind {
            SfzBuiltinSample::Rhodes => {
                (ph).sin() * 0.78
                    + (2.0 * ph).sin() * 0.18
                    + (3.0 * ph).sin() * 0.06
                    + (4.0 * ph).sin() * 0.025
            }
            SfzBuiltinSample::Piano => {
                (ph).sin() * 0.58
                    + (2.0 * ph + 0.2).sin() * 0.26
                    + (3.0 * ph + 0.5).sin() * 0.14
                    + (4.0 * ph).sin() * 0.08
                    + (5.0 * ph).sin() * 0.045
                    + (6.0 * ph).sin() * 0.025
            }
            SfzBuiltinSample::Bass => {
                (ph).sin() * 0.72
                    + (2.0 * ph).sin() * 0.31
                    + (3.0 * ph).sin() * 0.12
                    + (4.0 * ph).sin() * 0.04
            }
            SfzBuiltinSample::Strings => {
                // Rich ensemble harmonics with subtle exact-integer sub-cycle phasing across 8 cycles.
                let mut v = 0.0_f32;
                for h in 1..=10_u32 {
                    let hf = h as f32;
                    let chorus_phase = TAU * norm * ((h & 3) as f32);
                    v += ((hf * ph) + chorus_phase).sin() / (hf.powf(1.08));
                }
                v * 0.52
            }
            SfzBuiltinSample::Sine => ph.sin(),
            SfzBuiltinSample::Triangle => {
                let c = (CYCLES * norm).fract();
                if c < 0.25 {
                    4.0 * c
                } else if c < 0.75 {
                    2.0 - 4.0 * c
                } else {
                    4.0 * c - 4.0
                }
            }
            SfzBuiltinSample::Saw => {
                // Additive band-limited sawtooth (12 harmonics, clean up to high registers).
                let mut v = 0.0_f32;
                for h in 1..=12_u32 {
                    let hf = h as f32;
                    let sign = if h % 2 == 0 { -1.0 } else { 1.0 };
                    v += sign * (hf * ph).sin() / hf;
                }
                v * 0.62
            }
        };
        peak = peak.max(s.abs());
        buf.push(s);
    }

    let scale = 0.92 / peak;
    for s in &mut buf {
        *s *= scale;
    }

    SfzSampleData {
        pcm: Arc::from(buf),
        sample_rate: ASSET_SAMPLE_RATE,
        base_freq_hz,
        default_loop_start: 0,
        default_loop_end: TABLE_LEN,
    }
}

/// Resolves built-in `.sfz` text for a named preset, falling back to `"vintage-mk1-warm"`.
#[must_use]
pub fn builtin_sfz_preset_source(preset: Option<&str>) -> &'static str {
    match preset.map(str::trim) {
        Some("studio-grand") => PRESET_STUDIO_GRAND_SFZ,
        Some("upright-bass") => PRESET_UPRIGHT_BASS_SFZ,
        Some("chamber-strings") => PRESET_CHAMBER_STRINGS_SFZ,
        _ => PRESET_VINTAGE_MK1_WARM_SFZ,
    }
}

const PRESET_VINTAGE_MK1_WARM_SFZ: &str = r#"
<group> loop_mode=loop_continuous sample=*rhodes pitch_keycenter=60
<region> lokey=0 hikey=53 lovel=0 hivel=95 pan=-8 volume=0.5
<region> lokey=0 hikey=53 lovel=96 hivel=127 pan=-8 volume=1.5
<region> lokey=54 hikey=74 lovel=0 hivel=95 pan=2 volume=0.0
<region> lokey=54 hikey=74 lovel=96 hivel=127 pan=2 volume=1.2
<region> lokey=75 hikey=127 lovel=0 hivel=127 pan=12 volume=-0.5
"#;

const PRESET_STUDIO_GRAND_SFZ: &str = r#"
<group> loop_mode=loop_sustain sample=*piano pitch_keycenter=60 ampeg_attack=0.002 ampeg_decay=1.8 ampeg_sustain=45 ampeg_release=0.38
<region> lokey=0 hikey=55 pan=-14 volume=0.5
<region> lokey=56 hikey=76 pan=0 volume=0.0
<region> lokey=77 hikey=127 pan=14 volume=-0.5
"#;

const PRESET_UPRIGHT_BASS_SFZ: &str = r#"
<group> loop_mode=loop_sustain sample=*bass pitch_keycenter=60 ampeg_attack=0.005 ampeg_decay=0.85 ampeg_sustain=35 ampeg_release=0.18
<region> lokey=0 hikey=52 pan=0 volume=1.5
<region> lokey=53 hikey=127 pan=0 volume=0.0
"#;

const PRESET_CHAMBER_STRINGS_SFZ: &str = r#"
<group> loop_mode=loop_continuous sample=*strings pitch_keycenter=60 ampeg_attack=0.14 ampeg_decay=1.2 ampeg_sustain=88 ampeg_release=0.55
<region> lokey=0 hikey=59 pan=-18 volume=0.0
<region> lokey=60 hikey=127 pan=18 volume=0.0
"#;

/// Compiles inline `.sfz` text (or a built-in preset fallback) into validated [`SfzRegion`]s on the control plane.
#[must_use]
pub fn compile_keys_sfz_regions(
    preset: Option<&str>,
    inline_sfz: Option<&str>,
) -> Box<[SfzRegion]> {
    if let Some(sfz_text) = inline_sfz {
        let parsed = parse_sfz_regions(sfz_text);
        if !parsed.is_empty() {
            return parsed.into_boxed_slice();
        }
    }
    parse_sfz_regions(builtin_sfz_preset_source(preset)).into_boxed_slice()
}

/// Parses an `.sfz` subset document supporting `<global>`, `<group>`, and `<region>` headers.
#[must_use]
pub fn parse_sfz_regions(source: &str) -> Vec<SfzRegion> {
    let cleaned = strip_sfz_comments(source);
    let mut global_defaults = SfzOpcodes::default();
    let mut group_defaults = SfzOpcodes::default();
    let mut active_region: Option<SfzOpcodes> = None;
    let mut section = SfzSection::None;
    let mut regions = Vec::new();

    let mut idx = 0usize;
    let bytes = cleaned.as_bytes();
    while idx < bytes.len() {
        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        if idx >= bytes.len() {
            break;
        }

        if bytes[idx] == b'<'
            && let Some(close_rel) = cleaned[idx..].find('>')
        {
            let header = cleaned[idx + 1..idx + close_rel].trim();
            if let Some(reg) = active_region.take() {
                regions.push(finalize_sfz_region(reg));
            }
            if header.eq_ignore_ascii_case("global") {
                section = SfzSection::Global;
            } else if header.eq_ignore_ascii_case("group") {
                group_defaults = global_defaults.clone();
                section = SfzSection::Group;
            } else if header.eq_ignore_ascii_case("region") {
                active_region = Some(group_defaults.clone());
                section = SfzSection::Region;
            } else {
                section = SfzSection::Other;
            }
            idx += close_rel + 1;
            continue;
        }

        let token_end = find_next_token_end(&cleaned, idx);
        let token = &cleaned[idx..token_end];
        idx = token_end;

        if let Some(eq_pos) = token.find('=') {
            let key = token[..eq_pos].trim();
            let val = token[eq_pos + 1..].trim();
            match section {
                SfzSection::Global => {
                    apply_sfz_opcode(&mut global_defaults, key, val);
                    group_defaults = global_defaults.clone();
                }
                SfzSection::Group => apply_sfz_opcode(&mut group_defaults, key, val),
                SfzSection::Region => {
                    if let Some(ref mut reg) = active_region {
                        apply_sfz_opcode(reg, key, val);
                    }
                }
                SfzSection::None | SfzSection::Other => {}
            }
        }
    }

    if let Some(reg) = active_region.take() {
        regions.push(finalize_sfz_region(reg));
    }
    regions
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum SfzSection {
    None,
    Global,
    Group,
    Region,
    Other,
}

fn strip_sfz_comments(source: &str) -> String {
    let mut no_block = String::with_capacity(source.len());
    let mut rest = source;
    while let Some(open_idx) = rest.find("/*") {
        no_block.push_str(&rest[..open_idx]);
        no_block.push(' ');
        let after_open = &rest[open_idx + 2..];
        if let Some(close_idx) = after_open.find("*/") {
            rest = &after_open[close_idx + 2..];
        } else {
            rest = "";
            break;
        }
    }
    no_block.push_str(rest);

    let mut out = String::with_capacity(no_block.len());
    for line in no_block.lines() {
        let code = match line.find("//") {
            Some(pos) => &line[..pos],
            None => line,
        };
        out.push_str(code);
        out.push('\n');
    }
    out
}

fn find_next_token_end(s: &str, start: usize) -> usize {
    let bytes = s.as_bytes();
    let mut i = start;
    while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'<' {
        i += 1;
    }
    i
}

fn apply_sfz_opcode(dst: &mut SfzOpcodes, raw_key: &str, val: &str) {
    if raw_key.eq_ignore_ascii_case("lokey") {
        if let Some(k) = parse_sfz_key(val) {
            dst.lokey = k;
        }
    } else if raw_key.eq_ignore_ascii_case("hikey") {
        if let Some(k) = parse_sfz_key(val) {
            dst.hikey = k;
        }
    } else if raw_key.eq_ignore_ascii_case("key") {
        if let Some(k) = parse_sfz_key(val) {
            dst.lokey = k;
            dst.hikey = k;
            dst.pitch_keycenter = k;
        }
    } else if raw_key.eq_ignore_ascii_case("lovel") {
        if let Ok(v) = val.parse::<u16>() {
            dst.lovel = v.min(127) as u8;
        }
    } else if raw_key.eq_ignore_ascii_case("hivel") {
        if let Ok(v) = val.parse::<u16>() {
            dst.hivel = v.min(127) as u8;
        }
    } else if raw_key.eq_ignore_ascii_case("pitch_keycenter") {
        if let Some(k) = parse_sfz_key(val) {
            dst.pitch_keycenter = k;
        }
    } else if raw_key.eq_ignore_ascii_case("tune") {
        if let Ok(v) = val.parse::<f32>()
            && v.is_finite()
        {
            dst.tune_cents = v.clamp(-2_400.0, 2_400.0);
        }
    } else if raw_key.eq_ignore_ascii_case("loop_mode") {
        dst.loop_mode = Some(if val.eq_ignore_ascii_case("no_loop") {
            SfzLoopMode::NoLoop
        } else if val.eq_ignore_ascii_case("loop_sustain") {
            SfzLoopMode::LoopSustain
        } else if val.eq_ignore_ascii_case("one_shot") {
            SfzLoopMode::OneShot
        } else {
            SfzLoopMode::LoopContinuous
        });
    } else if raw_key.eq_ignore_ascii_case("loop_start") {
        if let Ok(v) = val.parse::<usize>() {
            dst.loop_start = Some(v);
        }
    } else if raw_key.eq_ignore_ascii_case("loop_end") {
        if let Ok(v) = val.parse::<usize>() {
            dst.loop_end = Some(v);
        }
    } else if raw_key.eq_ignore_ascii_case("ampeg_attack") {
        if let Ok(v) = val.parse::<f32>()
            && v.is_finite()
        {
            dst.ampeg_attack_s = Some(v.clamp(0.0002, 10.0));
        }
    } else if raw_key.eq_ignore_ascii_case("ampeg_hold") {
        if let Ok(v) = val.parse::<f32>()
            && v.is_finite()
        {
            dst.ampeg_hold_s = v.clamp(0.0, 10.0);
        }
    } else if raw_key.eq_ignore_ascii_case("ampeg_decay") {
        if let Ok(v) = val.parse::<f32>()
            && v.is_finite()
        {
            dst.ampeg_decay_s = Some(v.clamp(0.001, 20.0));
        }
    } else if raw_key.eq_ignore_ascii_case("ampeg_sustain") {
        if let Ok(v) = val.parse::<f32>()
            && v.is_finite()
        {
            let norm = if v > 1.0 { v / 100.0 } else { v };
            dst.ampeg_sustain = Some(norm.clamp(0.0, 1.0));
        }
    } else if raw_key.eq_ignore_ascii_case("ampeg_release") {
        if let Ok(v) = val.parse::<f32>()
            && v.is_finite()
        {
            dst.ampeg_release_s = Some(v.clamp(0.001, 20.0));
        }
    } else if raw_key.eq_ignore_ascii_case("pan") {
        if let Ok(v) = val.parse::<f32>()
            && v.is_finite()
        {
            let norm = if v.abs() > 1.0 { v / 100.0 } else { v };
            dst.pan = norm.clamp(-1.0, 1.0);
        }
    } else if raw_key.eq_ignore_ascii_case("volume") {
        if let Ok(v) = val.parse::<f32>()
            && v.is_finite()
        {
            dst.volume_db = v.clamp(-60.0, 24.0);
        }
    } else if raw_key.eq_ignore_ascii_case("sample") {
        dst.sample_kind = parse_sfz_builtin_sample(val);
    }
}

fn parse_sfz_key(raw: &str) -> Option<u8> {
    let trimmed = raw.trim();
    if let Ok(num) = trimmed.parse::<i16>() {
        return Some(num.clamp(0, 127) as u8);
    }
    if let Ok(pitch) = isor_core::Pitch::parse(trimmed) {
        return Some(pitch.midi());
    }
    // Case-insensitive SFZ note name fallback (e.g. `c4`, `f#3`, `bb2`).
    let mut chars = trimmed.chars();
    let first = chars.next()?.to_ascii_uppercase();
    let mut upper = String::with_capacity(trimmed.len());
    upper.push(first);
    for c in chars {
        upper.push(c);
    }
    isor_core::Pitch::parse(&upper)
        .ok()
        .map(isor_core::Pitch::midi)
}

fn parse_sfz_builtin_sample(raw: &str) -> SfzBuiltinSample {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.contains("piano") || lower.contains("grand") {
        SfzBuiltinSample::Piano
    } else if lower.contains("bass") {
        SfzBuiltinSample::Bass
    } else if lower.contains("string") {
        SfzBuiltinSample::Strings
    } else if lower.contains("sine") {
        SfzBuiltinSample::Sine
    } else if lower.contains("tri") {
        SfzBuiltinSample::Triangle
    } else if lower.contains("saw") {
        SfzBuiltinSample::Saw
    } else {
        SfzBuiltinSample::Rhodes
    }
}

fn finalize_sfz_region(op: SfzOpcodes) -> SfzRegion {
    let (lokey, hikey) = if op.lokey <= op.hikey {
        (op.lokey, op.hikey)
    } else {
        (op.hikey, op.lokey)
    };
    let (lovel, hivel) = if op.lovel <= op.hivel {
        (op.lovel, op.hivel)
    } else {
        (op.hivel, op.lovel)
    };
    let sample_data = builtin_sfz_sample(op.sample_kind);
    let max_idx = sample_data.pcm.len();
    let loop_mode = op.loop_mode.unwrap_or(SfzLoopMode::LoopContinuous);
    let raw_start = op
        .loop_start
        .unwrap_or(sample_data.default_loop_start)
        .min(max_idx.saturating_sub(2));
    let raw_end = op
        .loop_end
        .map_or(sample_data.default_loop_end, |e| e.saturating_add(1))
        .clamp(raw_start.saturating_add(2), max_idx.max(2));

    SfzRegion {
        lokey,
        hikey,
        lovel,
        hivel,
        pitch_keycenter: op.pitch_keycenter.min(127),
        tune_cents: op.tune_cents,
        loop_mode,
        loop_start: raw_start,
        loop_end: raw_end.min(max_idx),
        ampeg_attack_s: op.ampeg_attack_s,
        ampeg_hold_s: op.ampeg_hold_s,
        ampeg_decay_s: op.ampeg_decay_s,
        ampeg_sustain: op.ampeg_sustain,
        ampeg_release_s: op.ampeg_release_s,
        pan: op.pan,
        volume_db: op.volume_db,
        sample_kind: op.sample_kind,
        sample_data,
    }
}

// ---------------------------------------------------------------------------
// Pre-Synthesized Tempo-Locked Stereo Loop Buffer (`IsorLoop`)
// ---------------------------------------------------------------------------

/// Immutable stereo PCM loop buffer shared with `IsorLoop`.
#[derive(Clone, Debug)]
pub struct LoopAudioBuffer {
    pub left: Arc<[f32]>,
    pub right: Arc<[f32]>,
    pub sample_rate: f32,
}

impl LoopAudioBuffer {
    /// Constructs a validated non-empty stereo [`LoopAudioBuffer`] (for custom loop injection in tests).
    #[must_use]
    pub fn from_stereo(left: Vec<f32>, right: Vec<f32>, sample_rate: u32) -> Self {
        let sr = (sample_rate.max(1)) as f32;
        let len = left.len().min(right.len());
        if len < 64 {
            let fallback_l = vec![0.0_f32; 256];
            let fallback_r = vec![0.0_f32; 256];
            return Self {
                left: Arc::from(fallback_l),
                right: Arc::from(fallback_r),
                sample_rate: sr,
            };
        }
        Self {
            left: Arc::from(&left[..len]),
            right: Arc::from(&right[..len]),
            sample_rate: sr,
        }
    }

    #[inline]
    #[must_use]
    pub fn frame_len(&self) -> usize {
        self.left.len().min(self.right.len())
    }
}

static DEFAULT_LOOP_BUFFER: OnceLock<LoopAudioBuffer> = OnceLock::new();

/// Returns the default deterministic musical stereo loop buffer (`88.0 BPM`, 1-bar rhythmic F-minor texture).
#[must_use]
pub fn default_loop_audio_buffer() -> LoopAudioBuffer {
    DEFAULT_LOOP_BUFFER
        .get_or_init(|| {
            let sr = ASSET_SAMPLE_RATE;
            // 1 bar of 4/4 at 88.0 BPM = 4 * (60 / 88) = 2.7272727s = 130_909 frames.
            let frames = ((4.0 * 60.0 / 88.0) * sr) as usize;
            let mut left = Vec::with_capacity(frames);
            let mut right = Vec::with_capacity(frames);
            let mut rng = 0xA740_55EE_u32;
            let mut lp_n_l = 0.0_f32;
            let mut lp_n_r = 0.0_f32;

            // Warm F-minor atmospheric fifth/ninth harmonic bed (F3=174.61Hz, C4=261.63Hz, G4=392.00Hz, Ab4=415.30Hz)
            // with 1/8th rhythmic pulse + subtle vinyl/air shimmer.
            for i in 0..frames {
                let t = (i as f32) / sr;
                let bar_norm = (i as f32) / (frames as f32);
                let pulse = 0.62 + 0.38 * (0.5 - 0.5 * (TAU * 8.0 * bar_norm).cos());
                let swell = 0.78 + 0.22 * (TAU * bar_norm).sin();

                let f_root = (TAU * 174.614 * t).sin() * 0.34;
                let c_fifth = (TAU * 261.626 * t + 0.3).sin() * 0.28;
                let g_ninth_l = (TAU * 391.995 * t + 0.6 * (TAU * bar_norm).sin()).sin() * 0.18;
                let g_ninth_r = (TAU * 391.995 * t - 0.6 * (TAU * bar_norm).sin()).sin() * 0.18;
                let ab_third = (TAU * 415.305 * t).sin() * 0.16;

                lp_n_l = 0.92 * lp_n_l + 0.08 * next_noise(&mut rng);
                lp_n_r = 0.92 * lp_n_r + 0.08 * next_noise(&mut rng);

                let l = (f_root + c_fifth + g_ninth_l + ab_third * 0.85) * pulse * swell
                    + lp_n_l * 0.05 * pulse;
                let r = (f_root + c_fifth + g_ninth_r + ab_third * 1.15) * pulse * swell
                    + lp_n_r * 0.05 * pulse;
                left.push((l * 0.75).clamp(-0.95, 0.95));
                right.push((r * 0.75).clamp(-0.95, 0.95));
            }

            LoopAudioBuffer {
                left: Arc::from(left),
                right: Arc::from(right),
                sample_rate: sr,
            }
        })
        .clone()
}

// ---------------------------------------------------------------------------
// Pre-Allocated Delay Buffer Builders for RT Core FX
// ---------------------------------------------------------------------------

/// Pre-allocated delay memory for `ChorusDelay` constructed on the control plane.
#[derive(Clone, Debug)]
pub struct ChorusDelayBuffers {
    pub chorus_l: Box<[f32]>,
    pub chorus_r: Box<[f32]>,
    pub delay_l: Box<[f32]>,
    pub delay_r: Box<[f32]>,
}

impl ChorusDelayBuffers {
    #[must_use]
    pub fn allocate() -> Self {
        Self {
            chorus_l: vec![0.0_f32; MAX_CHORUS_DELAY_FRAMES].into_boxed_slice(),
            chorus_r: vec![0.0_f32; MAX_CHORUS_DELAY_FRAMES].into_boxed_slice(),
            delay_l: vec![0.0_f32; MAX_PING_PONG_DELAY_FRAMES].into_boxed_slice(),
            delay_r: vec![0.0_f32; MAX_PING_PONG_DELAY_FRAMES].into_boxed_slice(),
        }
    }
}

/// Pre-allocated delay memory for `LushReverb` (`FDN-8`) constructed on the control plane.
#[derive(Clone, Debug)]
pub struct LushReverbBuffers {
    pub predelay_l: Box<[f32]>,
    pub predelay_r: Box<[f32]>,
    pub branches: [Box<[f32]>; FDN_BRANCH_COUNT],
}

impl LushReverbBuffers {
    #[must_use]
    pub fn allocate() -> Self {
        Self {
            predelay_l: vec![0.0_f32; MAX_REVERB_PREDELAY_FRAMES].into_boxed_slice(),
            predelay_r: vec![0.0_f32; MAX_REVERB_PREDELAY_FRAMES].into_boxed_slice(),
            branches: core::array::from_fn(|_| {
                vec![0.0_f32; MAX_FDN_BRANCH_FRAMES].into_boxed_slice()
            }),
        }
    }
}

// ---------------------------------------------------------------------------
// Control-Plane Sample Decoding, Offline Resampling & Bounded Pad Cache
// ---------------------------------------------------------------------------

const RUBATO_CHUNK_SIZE: usize = 1_024;
const MAX_CUSTOM_PAD_CACHE_ENTRIES: usize = 256;
const MAX_CONTROL_SAMPLE_ABS: f32 = 16.0;

#[inline]
fn sanitize_control_f32(sample: f32) -> f32 {
    if sample.is_finite() {
        sample.clamp(-MAX_CONTROL_SAMPLE_ABS, MAX_CONTROL_SAMPLE_ABS)
    } else {
        0.0
    }
}

#[inline]
fn needs_control_sanitize(sample: f32) -> bool {
    !sample.is_finite() || sample.abs() > MAX_CONTROL_SAMPLE_ABS
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct CustomPadCacheKey {
    path: PathBuf,
    file_len: u64,
    modified_nanos: Option<u128>,
    target_sample_rate: u32,
}

#[derive(Default)]
struct CustomPadCache {
    entries: HashMap<CustomPadCacheKey, Arc<[f32]>>,
    order: VecDeque<CustomPadCacheKey>,
}

impl CustomPadCache {
    fn get(&self, key: &CustomPadCacheKey) -> Option<Arc<[f32]>> {
        self.entries.get(key).map(Arc::clone)
    }

    fn insert(&mut self, key: CustomPadCacheKey, pcm: Arc<[f32]>) {
        if let Some(existing) = self.entries.get_mut(&key) {
            *existing = pcm;
            return;
        }
        while self.entries.len() >= MAX_CUSTOM_PAD_CACHE_ENTRIES {
            if let Some(evicted) = self.order.pop_front() {
                self.entries.remove(&evicted);
            } else {
                break;
            }
        }
        self.order.push_back(key.clone());
        self.entries.insert(key, pcm);
    }
}

static CUSTOM_PAD_CACHE: OnceLock<Mutex<CustomPadCache>> = OnceLock::new();

fn custom_pad_cache() -> &'static Mutex<CustomPadCache> {
    CUSTOM_PAD_CACHE.get_or_init(|| Mutex::new(CustomPadCache::default()))
}

/// Offline high-quality resampling (`rubato 5.1.0`) for planar `f32` audio on control threads.
///
/// Uses linear-phase `Fft` resampling for standard rational sample-rate ratios, falling back to
/// `Async::new_sinc` for exotic ratios, and truncates to the exact integer-rational frame count
/// so IEEE-754 `.ceil()` never adds a spurious trailing sample.
pub fn resample_planar_f32(
    planar_in: &[Vec<f32>],
    sr_in: u32,
    sr_out: u32,
) -> Result<Vec<Vec<f32>>, EngineError> {
    if !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&sr_in) {
        return Err(EngineError::Core(CoreError::InvalidSampleRate(sr_in)));
    }
    if !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&sr_out) {
        return Err(EngineError::Core(CoreError::InvalidSampleRate(sr_out)));
    }

    let channels = planar_in.len();
    let Some(first_channel) = planar_in.first() else {
        return Ok(Vec::new());
    };
    let input_len = first_channel.len();
    if planar_in.iter().any(|ch| ch.len() != input_len) {
        return Err(EngineError::AudioDecode(
            "planar channels have mismatched frame lengths".to_owned(),
        ));
    }
    if input_len == 0 {
        return Ok(vec![Vec::new(); channels]);
    }
    if sr_in == sr_out {
        return Ok(planar_in
            .iter()
            .map(|ch| ch.iter().copied().map(sanitize_control_f32).collect())
            .collect());
    }

    let sanitized_input = planar_in
        .iter()
        .flat_map(|ch| ch.iter().copied())
        .any(needs_control_sanitize)
        .then(|| {
            planar_in
                .iter()
                .map(|ch| ch.iter().copied().map(sanitize_control_f32).collect())
                .collect::<Vec<Vec<f32>>>()
        });
    let resampler_in = sanitized_input.as_deref().unwrap_or(planar_in);

    let (mut planar_out, produced) = match Fft::<f32>::new(
        sr_in as usize,
        sr_out as usize,
        RUBATO_CHUNK_SIZE,
        channels,
        FixedSync::Both,
    ) {
        Ok(mut resampler) => run_resampler_all(&mut resampler, resampler_in, channels, input_len)?,
        Err(_) => {
            let ratio = f64::from(sr_out) / f64::from(sr_in);
            let params = SincInterpolationParameters {
                sinc_len: 128,
                f_cutoff: None,
                interpolation: SincInterpolationType::Linear,
                oversampling_factor: 128,
                window: WindowFunction::BlackmanHarris2,
            };
            let mut resampler = Async::<f32>::new_sinc(
                ratio,
                1.1,
                &params,
                RUBATO_CHUNK_SIZE,
                channels,
                FixedAsync::Input,
            )
            .map_err(|err| {
                EngineError::AudioDecode(format!("failed to construct rubato resampler: {err}"))
            })?;
            run_resampler_all(&mut resampler, resampler_in, channels, input_len)?
        }
    };

    // Exact integer-rational frame count avoids +1 IEEE-754 ceil() overshoot.
    let exact_u128 = (u128::from(input_len as u64) * u128::from(sr_out) + u128::from(sr_in / 2))
        / u128::from(sr_in);
    let exact_len = usize::try_from(exact_u128).unwrap_or(produced);
    let final_len = produced.min(exact_len).max(1);
    for ch in &mut planar_out {
        ch.truncate(final_len);
        for s in ch.iter_mut() {
            *s = sanitize_control_f32(*s);
        }
    }

    Ok(planar_out)
}

fn run_resampler_all<R: Resampler<f32>>(
    resampler: &mut R,
    planar_in: &[Vec<f32>],
    channels: usize,
    input_len: usize,
) -> Result<(Vec<Vec<f32>>, usize), EngineError> {
    let needed = resampler.process_all_needed_output_len(input_len);
    let mut planar_out = vec![vec![0.0_f32; needed]; channels];

    let adapter_in = SequentialSliceOfVecs::new(planar_in, channels, input_len)
        .map_err(|err| EngineError::AudioDecode(format!("rubato input adapter error: {err}")))?;
    let mut adapter_out = SequentialSliceOfVecs::new_mut(&mut planar_out, channels, needed)
        .map_err(|err| EngineError::AudioDecode(format!("rubato output adapter error: {err}")))?;

    let (_consumed, produced) = resampler
        .process_all_into_buffer(&adapter_in, &mut adapter_out, input_len, None)
        .map_err(|err| EngineError::AudioDecode(format!("rubato resampling error: {err}")))?;

    Ok((planar_out, produced))
}

/// Immutable stereo PCM slices (`(left, right)`) prepared on the control plane for RT playback.
pub type StereoPcmSlices = (Arc<[f32]>, Arc<[f32]>);

/// Resamples a [`DecodedAudioBuffer`] to `target_sample_rate` on the control plane, returning
/// zero-copy `Arc<[f32]>` stereo slices when `buffer.sample_rate == target_sample_rate`.
pub fn resample_decoded_audio_buffer(
    buffer: &DecodedAudioBuffer,
    target_sample_rate: u32,
) -> Result<StereoPcmSlices, EngineError> {
    if buffer.left.is_empty() || buffer.right.is_empty() || buffer.left.len() != buffer.right.len()
    {
        return Err(EngineError::AudioDecode(
            "decoded audio buffer must contain non-empty matched stereo frames".to_owned(),
        ));
    }
    if !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&buffer.sample_rate) {
        return Err(EngineError::Core(CoreError::InvalidSampleRate(
            buffer.sample_rate,
        )));
    }
    if !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&target_sample_rate) {
        return Err(EngineError::Core(CoreError::InvalidSampleRate(
            target_sample_rate,
        )));
    }

    if buffer.sample_rate == target_sample_rate {
        return Ok((Arc::clone(&buffer.left), Arc::clone(&buffer.right)));
    }

    if Arc::ptr_eq(&buffer.left, &buffer.right) {
        let planar_in = vec![
            buffer
                .left
                .iter()
                .copied()
                .map(sanitize_control_f32)
                .collect(),
        ];
        let mut resampled =
            resample_planar_f32(&planar_in, buffer.sample_rate, target_sample_rate)?;
        let mono_vec = resampled.pop().unwrap_or_default();
        if mono_vec.is_empty() {
            return Err(EngineError::AudioDecode(
                "resampled mono audition buffer is empty".to_owned(),
            ));
        }
        let mono: Arc<[f32]> = Arc::from(mono_vec);
        return Ok((Arc::clone(&mono), mono));
    }

    let planar_in = vec![
        buffer
            .left
            .iter()
            .copied()
            .map(sanitize_control_f32)
            .collect(),
        buffer
            .right
            .iter()
            .copied()
            .map(sanitize_control_f32)
            .collect(),
    ];
    let mut resampled = resample_planar_f32(&planar_in, buffer.sample_rate, target_sample_rate)?;
    if resampled.len() < 2 {
        return Err(EngineError::AudioDecode(
            "resampled stereo buffer missing channel".to_owned(),
        ));
    }
    let right_vec = resampled.pop().unwrap_or_default();
    let left_vec = resampled.pop().unwrap_or_default();
    if left_vec.is_empty() || right_vec.is_empty() {
        return Err(EngineError::AudioDecode(
            "resampled stereo audition buffer is empty".to_owned(),
        ));
    }
    Ok((Arc::from(left_vec), Arc::from(right_vec)))
}

/// Decodes an audio file (`.wav`, `.flac`, `.mp3`) on the control plane into mono `Arc<[f32]>`
/// PCM resampled to `target_sample_rate`, backed by a bounded `(path, len, mtime, sample_rate)` cache.
pub fn decode_audio_file_to_mono_pcm(
    path: &Path,
    target_sample_rate: u32,
) -> Result<Arc<[f32]>, EngineError> {
    if !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&target_sample_rate) {
        return Err(EngineError::Core(CoreError::InvalidSampleRate(
            target_sample_rate,
        )));
    }

    let meta = std::fs::metadata(path).map_err(|err| {
        EngineError::AudioDecode(format!("failed to stat '{}': {err}", path.display()))
    })?;
    if !meta.is_file() {
        return Err(EngineError::AudioDecode(format!(
            "'{}' is not a regular audio file",
            path.display()
        )));
    }
    let modified_nanos = meta
        .modified()
        .ok()
        .and_then(|ts| ts.duration_since(UNIX_EPOCH).ok())
        .map(|dur| dur.as_nanos());
    let cache_key = CustomPadCacheKey {
        path: path.to_path_buf(),
        file_len: meta.len(),
        modified_nanos,
        target_sample_rate,
    };

    if let Ok(guard) = custom_pad_cache().lock()
        && let Some(cached) = guard.get(&cache_key)
    {
        return Ok(cached);
    }

    let bytes = std::fs::read(path).map_err(|err| {
        EngineError::AudioDecode(format!("failed to read '{}': {err}", path.display()))
    })?;
    let ext_hint = path.extension().and_then(|e| e.to_str());
    let (decoded_sr, mono_raw) = decode_audio_bytes_to_mono_f32(bytes, ext_hint, path)?;

    let mono_resampled = if decoded_sr == target_sample_rate {
        mono_raw
    } else {
        let planar_in = vec![mono_raw];
        let mut out = resample_planar_f32(&planar_in, decoded_sr, target_sample_rate)?;
        out.pop().unwrap_or_default()
    };

    if mono_resampled.is_empty() {
        return Err(EngineError::AudioDecode(format!(
            "decoded audio '{}' contains zero frames",
            path.display()
        )));
    }

    let pcm: Arc<[f32]> = Arc::from(mono_resampled);
    if let Ok(mut guard) = custom_pad_cache().lock() {
        guard.insert(cache_key, Arc::clone(&pcm));
    }
    Ok(pcm)
}

/// Decodes and caches a custom [`DrumPadSample`] for `pad_index` (`0..16`), inheriting the
/// corresponding default pad's stereo `base_pan` and `is_hihat` choke membership.
pub fn load_custom_drum_pad_sample(
    pad_index: usize,
    path: &Path,
    target_sample_rate: u32,
) -> Result<DrumPadSample, EngineError> {
    let idx = pad_index % DRUM_PAD_COUNT;
    let default_pad = &default_studio_drum_kit().pads[idx];
    let samples = decode_audio_file_to_mono_pcm(path, target_sample_rate)?;
    Ok(DrumPadSample {
        samples,
        sample_rate: target_sample_rate as f32,
        base_pan: default_pad.base_pan,
        is_hihat: default_pad.is_hihat,
    })
}

fn decode_audio_bytes_to_mono_f32(
    bytes: Vec<u8>,
    ext_hint: Option<&str>,
    source_path: &Path,
) -> Result<(u32, Vec<f32>), EngineError> {
    let mss = MediaSourceStream::new(Box::new(Cursor::new(bytes)), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = ext_hint {
        hint.with_extension(ext);
    }

    let mut format = symphonia::default::get_probe()
        .probe(
            &hint,
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .map_err(|err| {
            EngineError::AudioDecode(format!("probe '{}': {err}", source_path.display()))
        })?;

    let track = format.default_track(TrackType::Audio).ok_or_else(|| {
        EngineError::AudioDecode(format!(
            "no default audio track in '{}'",
            source_path.display()
        ))
    })?;
    let track_id = track.id;
    let audio_params = track
        .codec_params
        .as_ref()
        .and_then(|p| p.audio())
        .ok_or_else(|| {
            EngineError::AudioDecode(format!(
                "missing audio codec parameters in '{}'",
                source_path.display()
            ))
        })?
        .clone();

    let sample_rate = audio_params.sample_rate.ok_or_else(|| {
        EngineError::AudioDecode(format!(
            "missing sample rate in '{}'",
            source_path.display()
        ))
    })?;
    if !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&sample_rate) {
        return Err(EngineError::Core(CoreError::InvalidSampleRate(sample_rate)));
    }

    let raw_channels = audio_params
        .channels
        .as_ref()
        .map(|ch| ch.count())
        .unwrap_or(0);
    if raw_channels == 0 {
        return Err(EngineError::AudioDecode(format!(
            "audio stream reports 0 channels in '{}'",
            source_path.display()
        )));
    }

    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(&audio_params, &AudioDecoderOptions::default())
        .map_err(|err| {
            EngineError::AudioDecode(format!("decoder '{}': {err}", source_path.display()))
        })?;

    let mut mono = Vec::new();
    let mut scratch: Vec<Vec<f32>> = Vec::new();

    loop {
        let packet = match format.next_packet() {
            Ok(Some(pkt)) => pkt,
            Ok(None) => break,
            Err(SymphoniaError::IoError(err))
                if err.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break;
            }
            Err(err) => {
                return Err(EngineError::AudioDecode(format!(
                    "packet '{}': {err}",
                    source_path.display()
                )));
            }
        };
        if packet.track_id != track_id {
            continue;
        }
        match decoder.decode(&packet) {
            Ok(decoded) => {
                decoded.copy_to_vecs_planar(&mut scratch);
                let active_channels = scratch.len();
                if active_channels == 0 {
                    continue;
                }
                let frame_count = scratch.iter().map(Vec::len).min().unwrap_or(0);
                if frame_count == 0 {
                    continue;
                }
                mono.reserve(frame_count);
                if active_channels == 1 {
                    for &s in &scratch[0][..frame_count] {
                        mono.push(sanitize_control_f32(s));
                    }
                } else {
                    let inv_ch = 1.0_f32 / (active_channels as f32);
                    for frame in 0..frame_count {
                        let mut sum = 0.0_f32;
                        for ch in &scratch {
                            sum += sanitize_control_f32(ch[frame]);
                        }
                        mono.push(sanitize_control_f32(sum * inv_ch));
                    }
                }
            }
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(err) => {
                return Err(EngineError::AudioDecode(format!(
                    "decode '{}': {err}",
                    source_path.display()
                )));
            }
        }
    }

    if mono.is_empty() {
        return Err(EngineError::AudioDecode(format!(
            "decoded audio '{}' contains zero frames",
            source_path.display()
        )));
    }

    Ok((sample_rate, mono))
}
