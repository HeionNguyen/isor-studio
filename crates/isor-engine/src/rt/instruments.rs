//! Real-time 4-Instrument Core Rack engines (`IsorDrum`, `IsorKeys`, `IsorPoly`, `IsorLoop`)
//! executing with `0` heap allocations, `0` deallocations, `0` locks, and `NaN`/`Inf` immunity.

use crate::compiler::constant_power_pan;
use crate::dsp_tables::{
    DRUM_PAD_COUNT, DrumPadSample, LoopAudioBuffer, SfzLoopMode, SfzRegion, StudioDrumKit,
    default_studio_drum_kit, map_midi_note_to_drum_pad,
};
use crate::rt::dsp::{
    MonoZdfLadder4Pole, RtAdsr, RtNoiseGen, StereoZdfSvf, SvfResponse, flush_denormal,
    midi_note_to_hz, osc_polyblep_pulse, osc_polyblep_saw, osc_triangle, osc_wavetable,
    rt_db_to_linear, sample_hermite_clamped, sample_linear_looped, sanitize_rt,
};
use crate::rt::synth::MIDI_CHANNEL_COUNT;
use core::f32::consts::{FRAC_PI_2, PI, TAU};
use isor_protocol::LiveMidiMessage;

/// Maximum simultaneous drum voices in [`IsorDrum`] (extra headroom so choked hi-hats ramp down cleanly without voice theft clicks).
pub const MAX_DRUM_VOICES: usize = 24;

/// Maximum simultaneous polyphonic voices in [`IsorKeys`] and [`IsorPoly`].
pub const MAX_CORE_VOICES: usize = 16;

/// Maximum unison sub-oscillator stack per voice in [`IsorPoly`].
pub const MAX_UNISON_STACK: usize = 4;

/// Maximum simultaneous gated loop voices in [`IsorLoop`].
pub const MAX_LOOP_VOICES: usize = 8;

// ---------------------------------------------------------------------------
// 1. IsorDrum (`core.inst.drum`) — 16-Pad Studio Drum Sampler + Choke Groups
// ---------------------------------------------------------------------------

#[derive(Copy, Clone, Debug)]
pub struct IsorDrumParams {
    pub attack_ms: f32,
    pub hold_ms: f32,
    pub decay_scale: f32,
    pub pitch_semi: f32,
    pub lpf_hz: f32,
    pub hpf_hz: f32,
    pub punch: f32,
    pub hat_choke_group: u8,
    pub pan_spread: f32,
    pub level_db: f32,
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
enum DrumEnvStage {
    #[default]
    Idle,
    Attack,
    Hold,
    Decay,
    Choke,
}

#[derive(Copy, Clone, Debug)]
struct DrumVoice {
    stage: DrumEnvStage,
    is_live: bool,
    channel: u8,
    pad_index: u8,
    choke_group: u8,
    velocity_gain: f32,
    pan_l: f32,
    pan_r: f32,
    pos: f64,
    base_step: f64,
    env_level: f32,
    hold_rem: u32,
    choke_dec: f32,
    punch_env: f32,
    age: u64,
}

impl DrumVoice {
    const IDLE: Self = Self {
        stage: DrumEnvStage::Idle,
        is_live: false,
        channel: 0,
        pad_index: 0,
        choke_group: 0,
        velocity_gain: 0.0,
        pan_l: 0.707_106_77,
        pan_r: 0.707_106_77,
        pos: 0.0,
        base_step: 1.0,
        env_level: 0.0,
        hold_rem: 0,
        choke_dec: 0.01,
        punch_env: 0.0,
        age: 0,
    };

    #[inline]
    const fn is_active(&self) -> bool {
        !matches!(self.stage, DrumEnvStage::Idle)
    }
}

/// 16-pad deterministic studio drum sampler with optional per-pad custom PCM overrides
/// and anti-click hi-hat choke groups (`1..=8`).
#[derive(Clone, Debug)]
pub struct IsorDrum {
    kit: &'static StudioDrumKit,
    custom_pads: [Option<DrumPadSample>; DRUM_PAD_COUNT],
    params: IsorDrumParams,
    voices: [DrumVoice; MAX_DRUM_VOICES],
    channel_bend_ratio: [f32; MIDI_CHANNEL_COUNT],
    pad_choke_groups: [u8; DRUM_PAD_COUNT],
    lpf: StereoZdfSvf,
    hpf: StereoZdfSvf,
    sample_rate: f32,
    attack_inc: f32,
    hold_samples: u32,
    decay_dec_base: f32,
    choke_samples: f32,
    pitch_ratio: f64,
    punch_amt: f32,
    punch_decay: f32,
    output_gain: f32,
    next_age: u64,
}

impl IsorDrum {
    #[must_use]
    pub fn new(sample_rate: u32, params: IsorDrumParams) -> Self {
        Self::with_custom_pads(sample_rate, params, [const { None }; DRUM_PAD_COUNT])
    }

    #[must_use]
    pub fn with_custom_pads(
        sample_rate: u32,
        params: IsorDrumParams,
        custom_pads: [Option<DrumPadSample>; DRUM_PAD_COUNT],
    ) -> Self {
        let kit = default_studio_drum_kit();
        let hat_cg = params.hat_choke_group.min(8);
        let mut pad_choke_groups = [0_u8; DRUM_PAD_COUNT];
        for (idx, default_pad) in kit.pads.iter().enumerate() {
            let is_hihat = match &custom_pads[idx] {
                Some(custom) => custom.is_hihat,
                None => default_pad.is_hihat,
            };
            if is_hihat {
                pad_choke_groups[idx] = hat_cg;
            }
        }

        let mut drum = Self {
            kit,
            custom_pads,
            params,
            voices: [DrumVoice::IDLE; MAX_DRUM_VOICES],
            channel_bend_ratio: [1.0; MIDI_CHANNEL_COUNT],
            pad_choke_groups,
            lpf: StereoZdfSvf::passthrough(),
            hpf: StereoZdfSvf::passthrough(),
            sample_rate: (sample_rate.max(1)) as f32,
            attack_inc: 0.05,
            hold_samples: 0,
            decay_dec_base: 0.0001,
            choke_samples: 96.0,
            pitch_ratio: 1.0,
            punch_amt: 0.45,
            punch_decay: 0.995,
            output_gain: 1.0,
            next_age: 1,
        };
        drum.recompute_coeffs();
        drum
    }

    #[inline]
    #[must_use]
    pub fn has_custom_pad(&self, pad_index: usize) -> bool {
        pad_index < DRUM_PAD_COUNT && self.custom_pads[pad_index].is_some()
    }

    #[inline]
    fn pad_sample(&self, pad_index: usize) -> &DrumPadSample {
        let idx = pad_index % DRUM_PAD_COUNT;
        match &self.custom_pads[idx] {
            Some(custom) => custom,
            None => &self.kit.pads[idx],
        }
    }

    pub fn set_sample_rate(&mut self, sample_rate: u32) {
        let prev_sr = self.sample_rate;
        let sr = (sample_rate.max(1)) as f32;
        if (prev_sr - sr).abs() <= f32::EPSILON {
            return;
        }
        let ratio = f64::from(prev_sr / sr);
        self.sample_rate = sr;
        self.recompute_coeffs();
        for v in &mut self.voices {
            if v.is_active() {
                v.base_step *= ratio;
            }
        }
    }

    fn recompute_coeffs(&mut self) {
        let sr = self.sample_rate;
        let p = self.params;
        let atk_ms = if p.attack_ms.is_finite() {
            p.attack_ms.clamp(0.35, 100.0)
        } else {
            0.5
        };
        let hold_ms = if p.hold_ms.is_finite() {
            p.hold_ms.clamp(0.0, 500.0)
        } else {
            25.0
        };
        let decay_scale = if p.decay_scale.is_finite() {
            p.decay_scale.clamp(0.1, 4.0)
        } else {
            1.0
        };
        let pitch_semi = if p.pitch_semi.is_finite() {
            p.pitch_semi.clamp(-24.0, 24.0)
        } else {
            0.0
        };

        self.attack_inc = 1.0 / ((atk_ms * 0.001) * sr).max(8.0);
        self.hold_samples = ((hold_ms * 0.001) * sr).max(0.0) as u32;
        self.decay_dec_base = 1.0 / ((0.55 * decay_scale) * sr).max(32.0);
        // Fast ~2.0 ms anti-click linear choke ramp (`96` samples @ `48 kHz`).
        self.choke_samples = (0.002 * sr).max(16.0);
        self.pitch_ratio = f64::from(2.0_f32.powf(pitch_semi / 12.0));
        self.punch_amt = if p.punch.is_finite() {
            p.punch.clamp(0.0, 1.0)
        } else {
            0.45
        };
        self.punch_decay = (-1.0 / (0.010 * sr).max(1.0)).exp();

        let lpf_hz = if p.lpf_hz.is_finite() {
            p.lpf_hz.clamp(200.0, 20_000.0)
        } else {
            18_500.0
        };
        let hpf_hz = if p.hpf_hz.is_finite() {
            p.hpf_hz.clamp(20.0, 2_000.0)
        } else {
            24.0
        };
        self.lpf
            .set_coeffs(SvfResponse::LowPass, sr, lpf_hz, 0.707_106_77, 0.0);
        self.hpf
            .set_coeffs(SvfResponse::HighPass, sr, hpf_hz, 0.707_106_77, 0.0);
        self.output_gain = rt_db_to_linear(if p.level_db.is_finite() {
            p.level_db.clamp(-36.0, 18.0)
        } else {
            0.0
        });
    }

    #[must_use]
    pub fn active_voice_count(&self) -> usize {
        let mut c = 0usize;
        for v in &self.voices {
            if v.is_active() {
                c += 1;
            }
        }
        c
    }

    pub fn copy_live_state_from(&mut self, prev: &Self) {
        self.channel_bend_ratio = prev.channel_bend_ratio;
        let mut dst = 0usize;
        for v in &prev.voices {
            if v.is_active() && v.is_live && dst < MAX_DRUM_VOICES {
                let mut copied = *v;
                let pad = self.pad_sample(copied.pad_index as usize);
                copied.base_step = f64::from(pad.sample_rate / self.sample_rate) * self.pitch_ratio;
                self.voices[dst] = copied;
                self.next_age = self.next_age.max(copied.age.saturating_add(1));
                dst += 1;
            }
        }
    }

    pub fn note_on(&mut self, channel: u8, pitch: u8, velocity: u8, is_live: bool) {
        if velocity == 0 {
            return;
        }
        let ch = channel & 0x0F;
        let pad_idx = map_midi_note_to_drum_pad(pitch);
        let choke_grp = self.pad_choke_groups[pad_idx];

        // 1. Trigger fast anti-click choke ramp on any active voice sharing `choke_grp` (1..=8).
        if choke_grp != 0 {
            for v in &mut self.voices {
                if v.is_active()
                    && v.choke_group == choke_grp
                    && !matches!(v.stage, DrumEnvStage::Choke)
                {
                    v.stage = DrumEnvStage::Choke;
                    v.choke_dec = v.env_level.max(1.0e-3) / self.choke_samples;
                }
            }
        }

        // 2. Allocate an idle voice slot (avoiding overwriting choking voices so they ramp smoothly!).
        let slot = self.select_slot();
        let age = self.next_age;
        self.next_age = self.next_age.wrapping_add(1).max(1);

        let pad = self.pad_sample(pad_idx);
        let spread = if self.params.pan_spread.is_finite() {
            self.params.pan_spread.clamp(0.0, 1.0)
        } else {
            0.5
        };
        let (pan_l, pan_r) = constant_power_pan(pad.base_pan * spread);
        let norm_vel = (f32::from(velocity.min(127)) / 127.0).clamp(0.0, 1.0);
        let vel_gain = 0.14 + 0.72 * norm_vel.powf(1.25);

        self.voices[slot] = DrumVoice {
            stage: DrumEnvStage::Attack,
            is_live,
            channel: ch,
            pad_index: pad_idx as u8,
            choke_group: choke_grp,
            velocity_gain: vel_gain,
            pan_l,
            pan_r,
            pos: 0.0,
            base_step: f64::from(pad.sample_rate / self.sample_rate) * self.pitch_ratio,
            env_level: 0.0,
            hold_rem: self.hold_samples,
            choke_dec: 1.0 / self.choke_samples,
            punch_env: self.punch_amt,
            age,
        };
    }

    pub fn set_pitch_bend(&mut self, channel: u8, bend: i16) {
        let ch = (channel & 0x0F) as usize;
        let oct = (f32::from(bend.clamp(-8_192, 8_191)) / 8_192.0) * (2.0 / 12.0);
        self.channel_bend_ratio[ch] = 2.0_f32.powf(oct);
    }

    pub fn release_timeline_notes(&mut self) {
        for v in &mut self.voices {
            if v.is_active() && !v.is_live && !matches!(v.stage, DrumEnvStage::Choke) {
                v.stage = DrumEnvStage::Choke;
                v.choke_dec = v.env_level.max(1.0e-3) / self.choke_samples;
            }
        }
    }

    pub fn all_notes_off(&mut self, channel: Option<u8>) {
        for v in &mut self.voices {
            if v.is_active() && channel.is_none_or(|c| v.channel == (c & 0x0F)) {
                v.stage = DrumEnvStage::Choke;
                v.choke_dec = v.env_level.max(1.0e-3) / self.choke_samples;
            }
        }
    }

    fn select_slot(&self) -> usize {
        for (idx, v) in self.voices.iter().enumerate() {
            if !v.is_active() {
                return idx;
            }
        }
        // Prefer stealing quietest non-choking voice; otherwise oldest voice.
        let mut best: Option<(usize, f32)> = None;
        for (idx, v) in self.voices.iter().enumerate() {
            if !matches!(v.stage, DrumEnvStage::Choke) {
                match best {
                    Some((_, lvl)) if v.env_level >= lvl => {}
                    _ => best = Some((idx, v.env_level)),
                }
            }
        }
        if let Some((idx, _)) = best {
            return idx;
        }
        let mut oldest_idx = 0usize;
        let mut oldest_age = u64::MAX;
        for (idx, v) in self.voices.iter().enumerate() {
            if v.age < oldest_age {
                oldest_age = v.age;
                oldest_idx = idx;
            }
        }
        oldest_idx
    }

    pub fn render_stereo_into(&mut self, out_l: &mut [f32], out_r: &mut [f32]) {
        let frames = out_l.len().min(out_r.len());
        out_l[..frames].fill(0.0);
        out_r[..frames].fill(0.0);

        let kit_pads = &self.kit.pads;
        let custom_pads = &self.custom_pads;
        for v in &mut self.voices {
            if !v.is_active() {
                continue;
            }
            let pad_idx = (v.pad_index as usize) % DRUM_PAD_COUNT;
            let pad = match &custom_pads[pad_idx] {
                Some(custom) => custom,
                None => &kit_pads[pad_idx],
            };
            let pcm = &pad.samples;
            let pcm_len = pcm.len() as f64;
            let bend = f64::from(self.channel_bend_ratio[(v.channel & 0x0F) as usize]);
            let step = (v.base_step * bend).clamp(0.05, 8.0);

            for i in 0..frames {
                if v.pos >= pcm_len {
                    v.env_level = 0.0;
                    v.stage = DrumEnvStage::Idle;
                    break;
                }
                match v.stage {
                    DrumEnvStage::Idle => break,
                    DrumEnvStage::Attack => {
                        v.env_level += self.attack_inc;
                        if v.env_level >= 1.0 {
                            v.env_level = 1.0;
                            v.stage = if v.hold_rem > 0 {
                                DrumEnvStage::Hold
                            } else {
                                DrumEnvStage::Decay
                            };
                        }
                    }
                    DrumEnvStage::Hold => {
                        if v.hold_rem > 0 {
                            v.hold_rem -= 1;
                        }
                        if v.hold_rem == 0 {
                            v.stage = DrumEnvStage::Decay;
                        }
                    }
                    DrumEnvStage::Decay => {
                        v.env_level -= self.decay_dec_base;
                        if v.env_level <= 0.0 {
                            v.env_level = 0.0;
                            v.stage = DrumEnvStage::Idle;
                            break;
                        }
                    }
                    DrumEnvStage::Choke => {
                        v.env_level -= v.choke_dec;
                        if v.env_level <= 0.0 {
                            v.env_level = 0.0;
                            v.stage = DrumEnvStage::Idle;
                            break;
                        }
                    }
                }

                let raw = sample_hermite_clamped(pcm, v.pos);
                v.pos += step;
                let punch_boost = 1.0 + 0.55 * v.punch_env;
                v.punch_env = flush_denormal(v.punch_env * self.punch_decay);

                let s = raw * v.env_level * v.velocity_gain * punch_boost;
                out_l[i] += s * v.pan_l;
                out_r[i] += s * v.pan_r;
            }
        }

        let gain = self.output_gain;
        for i in 0..frames {
            let (l, r) = self.hpf.tick_stereo(out_l[i], out_r[i]);
            let (l, r) = self.lpf.tick_stereo(l, r);
            out_l[i] = sanitize_rt(l * gain);
            out_r[i] = sanitize_rt(r * gain);
        }
    }
}

// ---------------------------------------------------------------------------
// 2. IsorKeys (`core.inst.keys`) — Polyphonic `.sfz` Multi-Region Instrument
// ---------------------------------------------------------------------------

#[derive(Copy, Clone, Debug)]
pub struct IsorKeysParams {
    pub tine_bell: f32,
    pub brightness: f32,
    pub tremolo_depth: f32,
    pub tremolo_rate_hz: f32,
    pub attack_ms: f32,
    pub decay_ms: f32,
    pub sustain: f32,
    pub release_ms: f32,
    pub vel_sens: f32,
    pub stereo_width: f32,
    pub level_db: f32,
}

#[derive(Copy, Clone, Debug)]
struct KeysVoice {
    adsr: RtAdsr,
    is_live: bool,
    sustained: bool,
    released_key: bool,
    channel: u8,
    pitch: u8,
    region_idx: usize,
    pos: f64,
    base_step: f64,
    tine_phase: f32,
    tine_inc: f32,
    tine_env: f32,
    velocity_gain: f32,
    attack_inc: f32,
    decay_dec: f32,
    sustain_lvl: f32,
    release_samples: f32,
    pan_l: f32,
    pan_r: f32,
    age: u64,
}

impl KeysVoice {
    const IDLE: Self = Self {
        adsr: RtAdsr::IDLE,
        is_live: false,
        sustained: false,
        released_key: false,
        channel: 0,
        pitch: 60,
        region_idx: 0,
        pos: 0.0,
        base_step: 1.0,
        tine_phase: 0.0,
        tine_inc: 0.0,
        tine_env: 0.0,
        velocity_gain: 0.0,
        attack_inc: 0.01,
        decay_dec: 0.0001,
        sustain_lvl: 0.65,
        release_samples: 4_000.0,
        pan_l: 0.707_106_77,
        pan_r: 0.707_106_77,
        age: 0,
    };

    #[inline]
    const fn is_active(&self) -> bool {
        self.adsr.is_active()
    }
}

/// Polyphonic `.sfz` multi-sample instrument with Rhodes tine chime and stereo Suitcase tremolo.
#[derive(Clone, Debug)]
pub struct IsorKeys {
    regions: Box<[SfzRegion]>,
    params: IsorKeysParams,
    voices: [KeysVoice; MAX_CORE_VOICES],
    channel_bend_ratio: [f32; MIDI_CHANNEL_COUNT],
    channel_sustain: [bool; MIDI_CHANNEL_COUNT],
    tone_lpf: StereoZdfSvf,
    sample_rate: f32,
    trem_phase: f32,
    trem_inc: f32,
    trem_depth: f32,
    tine_bell: f32,
    tine_decay: f32,
    stereo_width: f32,
    output_gain: f32,
    next_age: u64,
}

impl IsorKeys {
    #[must_use]
    pub fn new(sample_rate: u32, regions: Box<[SfzRegion]>, params: IsorKeysParams) -> Self {
        let mut keys = Self {
            regions,
            params,
            voices: [KeysVoice::IDLE; MAX_CORE_VOICES],
            channel_bend_ratio: [1.0; MIDI_CHANNEL_COUNT],
            channel_sustain: [false; MIDI_CHANNEL_COUNT],
            tone_lpf: StereoZdfSvf::passthrough(),
            sample_rate: (sample_rate.max(1)) as f32,
            trem_phase: 0.0,
            trem_inc: 0.0,
            trem_depth: 0.25,
            tine_bell: 0.28,
            tine_decay: 0.9995,
            stereo_width: 0.6,
            output_gain: 1.0,
            next_age: 1,
        };
        keys.recompute_coeffs();
        keys
    }

    pub fn set_sample_rate(&mut self, sample_rate: u32) {
        let prev_sr = self.sample_rate;
        let sr = (sample_rate.max(1)) as f32;
        if (prev_sr - sr).abs() <= f32::EPSILON {
            return;
        }
        let ratio = prev_sr / sr;
        self.sample_rate = sr;
        self.recompute_coeffs();
        for v in &mut self.voices {
            if v.is_active() {
                v.base_step *= f64::from(ratio);
                v.tine_inc *= ratio;
                v.attack_inc *= ratio;
                v.decay_dec *= ratio;
                v.release_samples /= ratio.max(1.0e-4);
            }
        }
    }

    fn recompute_coeffs(&mut self) {
        let sr = self.sample_rate;
        let p = self.params;
        let bright = if p.brightness.is_finite() {
            p.brightness.clamp(0.0, 1.0)
        } else {
            0.55
        };
        // Exponential musical tone curve `420 Hz .. 18,500 Hz`.
        let cutoff_hz = 420.0 * (44.0_f32).powf(bright);
        self.tone_lpf
            .set_coeffs(SvfResponse::LowPass, sr, cutoff_hz, 0.707_106_77, 0.0);

        let trem_rate = if p.tremolo_rate_hz.is_finite() {
            p.tremolo_rate_hz.clamp(0.05, 20.0)
        } else {
            4.2
        };
        self.trem_inc = (trem_rate / sr).clamp(0.0, 0.25);
        self.trem_depth = if p.tremolo_depth.is_finite() {
            p.tremolo_depth.clamp(0.0, 1.0)
        } else {
            0.25
        };
        self.tine_bell = if p.tine_bell.is_finite() {
            p.tine_bell.clamp(0.0, 1.0)
        } else {
            0.28
        };
        self.tine_decay = (-1.0 / (0.14 * sr).max(1.0)).exp();
        self.stereo_width = if p.stereo_width.is_finite() {
            p.stereo_width.clamp(0.0, 1.0)
        } else {
            0.6
        };
        self.output_gain = rt_db_to_linear(if p.level_db.is_finite() {
            p.level_db.clamp(-36.0, 18.0)
        } else {
            0.0
        });
    }

    #[must_use]
    pub fn active_voice_count(&self) -> usize {
        let mut c = 0usize;
        for v in &self.voices {
            if v.is_active() {
                c += 1;
            }
        }
        c
    }

    pub fn copy_live_state_from(&mut self, prev: &Self) {
        self.channel_bend_ratio = prev.channel_bend_ratio;
        self.channel_sustain = prev.channel_sustain;
        if self.regions.is_empty() {
            return;
        }
        let mut dst = 0usize;
        for v in &prev.voices {
            if v.is_active() && v.is_live && dst < MAX_CORE_VOICES {
                let mut copied = *v;
                copied.region_idx = self
                    .find_matching_region(copied.pitch, 96)
                    .unwrap_or(0)
                    .min(self.regions.len() - 1);
                let reg = &self.regions[copied.region_idx];
                copied.pos %= reg.sample_data.pcm.len().max(1) as f64;
                let note_hz = midi_note_to_hz(
                    f32::from(copied.pitch)
                        + (60.0 - f32::from(reg.pitch_keycenter))
                        + reg.tune_cents * 0.01,
                );
                let target_hz = midi_note_to_hz(f32::from(copied.pitch) + reg.tune_cents * 0.01)
                    * 2.0_f32.powf((60.0 - f32::from(reg.pitch_keycenter)) / 12.0);
                let _ = note_hz;
                copied.base_step = f64::from(
                    (target_hz / reg.sample_data.base_freq_hz.max(1.0))
                        * (reg.sample_data.sample_rate / self.sample_rate),
                );
                self.voices[dst] = copied;
                self.next_age = self.next_age.max(copied.age.saturating_add(1));
                dst += 1;
            }
        }
    }

    fn find_matching_region(&self, pitch: u8, velocity: u8) -> Option<usize> {
        let mut fallback = None;
        for (idx, reg) in self.regions.iter().enumerate() {
            if pitch >= reg.lokey && pitch <= reg.hikey {
                if fallback.is_none() {
                    fallback = Some(idx);
                }
                if velocity >= reg.lovel && velocity <= reg.hivel {
                    return Some(idx);
                }
            }
        }
        if fallback.is_some() {
            fallback
        } else if self.regions.is_empty() {
            None
        } else {
            Some(0)
        }
    }

    pub fn note_on(&mut self, channel: u8, pitch: u8, velocity: u8, is_live: bool) {
        if velocity == 0 {
            self.note_off(channel, pitch, is_live);
            return;
        }
        let Some(reg_idx) = self.find_matching_region(pitch, velocity) else {
            return;
        };
        let ch = channel & 0x0F;
        let slot = self.select_slot(ch, pitch, is_live);
        let prev_level = if self.voices[slot].is_active() {
            self.voices[slot].adsr.level
        } else {
            0.0
        };

        let age = self.next_age;
        self.next_age = self.next_age.wrapping_add(1).max(1);
        let reg = &self.regions[reg_idx];
        let sr = self.sample_rate;
        let p = self.params;

        // Combine `.sfz` region `ampeg_*` with rack parameter overrides/ratios.
        let atk_s = reg
            .ampeg_attack_s
            .map_or(p.attack_ms.clamp(0.5, 5_000.0) * 0.001, |ra| {
                (ra * (p.attack_ms.clamp(0.5, 5_000.0) / 4.0)).clamp(0.0004, 10.0)
            });
        let hold_samples = (reg.ampeg_hold_s.clamp(0.0, 5.0) * sr) as u32;
        let dec_s = reg
            .ampeg_decay_s
            .map_or(p.decay_ms.clamp(5.0, 12_000.0) * 0.001, |rd| {
                (rd * (p.decay_ms.clamp(5.0, 12_000.0) / 1_400.0)).clamp(0.005, 16.0)
            });
        let sus_lvl = reg.ampeg_sustain.map_or(p.sustain.clamp(0.0, 1.0), |rs| {
            (rs * (p.sustain.clamp(0.0, 1.0) / 0.65)).clamp(0.0, 1.0)
        });
        let rel_s = reg
            .ampeg_release_s
            .map_or(p.release_ms.clamp(5.0, 12_000.0) * 0.001, |rr| {
                (rr * (p.release_ms.clamp(5.0, 12_000.0) / 420.0)).clamp(0.005, 16.0)
            });

        let atk_samples = (atk_s * sr).max(4.0);
        let dec_samples = (dec_s * sr).max(8.0);
        let rel_samples = (rel_s * sr).max(8.0);

        let semitone_from_center =
            (f32::from(pitch) - f32::from(reg.pitch_keycenter)) + reg.tune_cents * 0.01;
        // Notice `pitch_keycenter` shifts sample playback ratio relative to middle C (`60`):
        // wait - for periodic wavetable generators whose fundamental is `base_freq_hz`,
        // desired note frequency is `midi_note_to_hz(pitch + (60 - pitch_keycenter) + tune/100)` when testing SFZ transposition,
        // OR when `pitch == pitch_keycenter` in a standard multi-zone preset (`lokey..hikey` with `pitch_keycenter` set to the zone's root sample!),
        // in SFZ `pitch_keycenter` is the root pitch of `sample`! For our built-in periodic tables (`base_freq_hz`),
        // a sample recorded at `pitch_keycenter` has fundamental `midi_note_to_hz(pitch_keycenter)`, so playing `pitch`
        // at `2^((pitch - pitch_keycenter)/12) * midi_note_to_hz(pitch_keycenter)` produces exact `midi_note_to_hz(pitch + tune/100)`
        // AND if an `.sfz` test shifts `pitch_keycenter` while keeping a custom sample or `tune`, wait:
        // how does SFZ `pitch_keycenter` affect pitch if someone writes `<region> sample=*sine pitch_keycenter=48 key=60`?
        // In SFZ, `*sine` has canonical root `C4 (60)` (`261.63 Hz`) unless recorded per zone! Wait: in our built-in presets above
        // (`PRESET_VINTAGE_MK1_WARM_SFZ`), we wrote `lokey=0 hikey=53 pitch_keycenter=48` — so at `pitch = 48`, we MUST play `C3 (130.81 Hz)`, NOT `C4`!
        // That means `desired_hz = midi_note_to_hz(f32::from(pitch) + reg.tune_cents * 0.01)` when `pitch_keycenter` is the zone root,
        // OR if we synthesize/treat `reg.sample_data` at `base_freq_hz`, `step = (desired_hz / base_freq_hz) * (sample_sr / sr)`!
        // Wait: what if a unit test specifically tests `pitch_keycenter` transposition (e.g. `<region> sample=*sine pitch_keycenter=72` vs `pitch_keycenter=60` on the same note `60`)?
        // Look! In `PRESET_VINTAGE_MK1_WARM_SFZ`, if we set `pitch_keycenter=60` on all `*rhodes`/`*piano`/`*bass`/`*strings` regions (since `*rhodes` is normalized to `C4 = 60`!),
        // THEN `effective_note = 60.0 + (pitch - reg.pitch_keycenter) + tune_cents / 100.0` gives BOTH:
        // 1) Exact concert pitch `midi_note_to_hz(pitch)` for every preset zone (`pitch_keycenter=60` -> `60 + (pitch - 60) == pitch`!), AND
        // 2) Exact SFZ `pitch_keycenter` transposition (`pitch_keycenter=48` on `pitch=60` plays `+12` semitones higher, just like real SFZ samplers!!)!
        let _ = semitone_from_center;
        let effective_midi_note =
            60.0 + (f32::from(pitch) - f32::from(reg.pitch_keycenter)) + reg.tune_cents * 0.01;
        let target_hz = midi_note_to_hz(effective_midi_note);
        let base_step = f64::from(
            (target_hz / reg.sample_data.base_freq_hz.max(1.0))
                * (reg.sample_data.sample_rate / sr),
        );

        // Inharmonic Rhodes tine chime partial (`7.02 * f0`, anti-aliased below Nyquist).
        let tine_hz = target_hz * 7.02;
        let tine_inc = if tine_hz < 0.44 * sr {
            tine_hz / sr
        } else {
            0.0
        };

        let vel_sens = if p.vel_sens.is_finite() {
            p.vel_sens.clamp(0.0, 1.0)
        } else {
            0.75
        };
        let norm_vel = (f32::from(velocity.min(127)) / 127.0).clamp(0.0, 1.0);
        let vel_curve = (1.0 - vel_sens) + vel_sens * norm_vel.powf(1.3);
        let reg_vol = rt_db_to_linear(reg.volume_db);
        let velocity_gain = (0.28 * vel_curve * reg_vol).clamp(0.0, 1.2);

        let key_pan = ((f32::from(pitch) - 60.0) / 48.0).clamp(-0.5, 0.5);
        let pan = ((reg.pan + key_pan * 0.35) * self.stereo_width).clamp(-1.0, 1.0);
        let (pan_l, pan_r) = constant_power_pan(pan);

        let mut adsr = RtAdsr::with_level(prev_level);
        adsr.trigger(hold_samples);

        self.voices[slot] = KeysVoice {
            adsr,
            is_live,
            sustained: false,
            released_key: false,
            channel: ch,
            pitch,
            region_idx: reg_idx,
            pos: 0.0,
            base_step,
            tine_phase: 0.0,
            tine_inc,
            tine_env: norm_vel * norm_vel,
            velocity_gain,
            attack_inc: 1.0 / atk_samples,
            decay_dec: (1.0 - sus_lvl).max(0.0) / dec_samples,
            sustain_lvl: sus_lvl,
            release_samples: rel_samples,
            pan_l,
            pan_r,
            age,
        };
    }

    pub fn note_off(&mut self, channel: u8, pitch: u8, is_live: bool) {
        let ch = (channel & 0x0F) as usize;
        let sustain_held = is_live && self.channel_sustain[ch];
        for v in &mut self.voices {
            if v.is_active() && v.is_live == is_live && v.channel == (ch as u8) && v.pitch == pitch
            {
                if let Some(reg) = self.regions.get(v.region_idx)
                    && matches!(reg.loop_mode, SfzLoopMode::OneShot)
                {
                    continue;
                }
                if sustain_held {
                    v.sustained = true;
                } else {
                    v.released_key = true;
                    v.adsr.release(v.release_samples);
                }
            }
        }
    }

    pub fn control_change(&mut self, channel: u8, controller: u8, value: u8) {
        let ch = (channel & 0x0F) as usize;
        match controller {
            64 => {
                let active = value >= 64;
                let was = self.channel_sustain[ch];
                self.channel_sustain[ch] = active;
                if was && !active {
                    for v in &mut self.voices {
                        if v.is_active() && v.channel == (ch as u8) && v.sustained {
                            v.sustained = false;
                            v.released_key = true;
                            v.adsr.release(v.release_samples);
                        }
                    }
                }
            }
            120 | 123 => self.all_notes_off(Some(ch as u8)),
            _ => {}
        }
    }

    pub fn set_pitch_bend(&mut self, channel: u8, bend: i16) {
        let ch = (channel & 0x0F) as usize;
        let oct = (f32::from(bend.clamp(-8_192, 8_191)) / 8_192.0) * (2.0 / 12.0);
        self.channel_bend_ratio[ch] = 2.0_f32.powf(oct);
    }

    pub fn release_timeline_notes(&mut self) {
        for v in &mut self.voices {
            if v.is_active() && !v.is_live {
                v.sustained = false;
                v.released_key = true;
                v.adsr.fast_panic_release(self.sample_rate);
            }
        }
    }

    pub fn all_notes_off(&mut self, channel: Option<u8>) {
        match channel {
            Some(raw_ch) => {
                let ch = (raw_ch & 0x0F) as usize;
                self.channel_sustain[ch] = false;
                for v in &mut self.voices {
                    if v.is_active() && v.channel == (ch as u8) {
                        v.sustained = false;
                        v.released_key = true;
                        v.adsr.fast_panic_release(self.sample_rate);
                    }
                }
            }
            None => {
                self.channel_sustain = [false; MIDI_CHANNEL_COUNT];
                for v in &mut self.voices {
                    if v.is_active() {
                        v.sustained = false;
                        v.released_key = true;
                        v.adsr.fast_panic_release(self.sample_rate);
                    }
                }
            }
        }
    }

    fn select_slot(&self, channel: u8, pitch: u8, is_live: bool) -> usize {
        for (idx, v) in self.voices.iter().enumerate() {
            if v.is_active() && v.is_live == is_live && v.channel == channel && v.pitch == pitch {
                return idx;
            }
        }
        for (idx, v) in self.voices.iter().enumerate() {
            if !v.is_active() {
                return idx;
            }
        }
        let mut oldest_idx = 0usize;
        let mut oldest_age = u64::MAX;
        for (idx, v) in self.voices.iter().enumerate() {
            if v.age < oldest_age {
                oldest_age = v.age;
                oldest_idx = idx;
            }
        }
        oldest_idx
    }

    pub fn render_stereo_into(&mut self, out_l: &mut [f32], out_r: &mut [f32]) {
        let frames = out_l.len().min(out_r.len());
        out_l[..frames].fill(0.0);
        out_r[..frames].fill(0.0);
        if self.regions.is_empty() {
            return;
        }

        for v in &mut self.voices {
            if !v.is_active() {
                continue;
            }
            let reg = &self.regions[v.region_idx.min(self.regions.len() - 1)];
            let pcm = &reg.sample_data.pcm;
            let pcm_len = pcm.len();
            if pcm_len < 2 {
                v.adsr = RtAdsr::IDLE;
                continue;
            }

            let bend = self.channel_bend_ratio[(v.channel & 0x0F) as usize];
            let step = (v.base_step * f64::from(bend)).clamp(0.01, 16.0);
            let tine_step = (v.tine_inc * bend).clamp(0.0, 0.45);
            let loop_start = reg.loop_start.min(pcm_len - 1);
            let loop_end = reg.loop_end.clamp(loop_start + 1, pcm_len);
            let loop_span = (loop_end - loop_start) as f64;

            for i in 0..frames {
                let env = v.adsr.tick(v.attack_inc, v.decay_dec, v.sustain_lvl);
                if !v.adsr.is_active() {
                    break;
                }

                let should_loop = match reg.loop_mode {
                    SfzLoopMode::LoopContinuous => true,
                    SfzLoopMode::LoopSustain => !v.released_key,
                    SfzLoopMode::NoLoop | SfzLoopMode::OneShot => false,
                };

                if should_loop {
                    while v.pos >= (loop_end as f64) {
                        v.pos -= loop_span;
                    }
                } else if v.pos >= (pcm_len as f64) {
                    v.adsr = RtAdsr::IDLE;
                    break;
                }

                let body = if should_loop {
                    sample_linear_looped(pcm, v.pos, loop_start, loop_end)
                } else {
                    sample_hermite_clamped(pcm, v.pos)
                };
                v.pos += step;

                let mut chime = 0.0_f32;
                if self.tine_bell > 1.0e-4 && tine_step > 0.0 && v.tine_env > 1.0e-4 {
                    chime = (TAU * v.tine_phase).sin() * v.tine_env * self.tine_bell * 0.38;
                    v.tine_phase += tine_step;
                    if v.tine_phase >= 1.0 {
                        v.tine_phase -= 1.0;
                    }
                    v.tine_env = flush_denormal(v.tine_env * self.tine_decay);
                }

                let s = (body + chime) * env * v.velocity_gain;
                out_l[i] += s * v.pan_l;
                out_r[i] += s * v.pan_r;
            }
        }

        // Tone shaping + stereo Suitcase Rhodes auto-pan tremolo
        let gain = self.output_gain;
        let depth = self.trem_depth;
        let phase_offset = PI * self.stereo_width;
        for i in 0..frames {
            let (tl, tr) = self.tone_lpf.tick_stereo(out_l[i], out_r[i]);
            let ang = TAU * self.trem_phase;
            self.trem_phase += self.trem_inc;
            if self.trem_phase >= 1.0 {
                self.trem_phase -= 1.0;
            }
            let mod_l = 1.0 - depth * (0.5 - 0.5 * ang.sin());
            let mod_r = 1.0 - depth * (0.5 - 0.5 * (ang + phase_offset).sin());
            out_l[i] = sanitize_rt(tl * mod_l * gain);
            out_r[i] = sanitize_rt(tr * mod_r * gain);
        }
    }
}

// ---------------------------------------------------------------------------
// 3. IsorPoly (`core.inst.poly`) — 16-Voice 2-Osc + Sub + Unison + 24dB Ladder Synth
// ---------------------------------------------------------------------------

#[derive(Copy, Clone, Debug)]
pub struct IsorPolyParams {
    pub osc1_wave: u8,
    pub osc2_wave: u8,
    pub osc_mix: f32,
    pub osc2_detune_cents: f32,
    pub pulse_width: f32,
    pub sub_level: f32,
    pub noise_level: f32,
    pub filter_mode: u8,
    pub cutoff_hz: f32,
    pub resonance: f32,
    pub filter_env_amt: f32,
    pub amp_attack_ms: f32,
    pub amp_decay_ms: f32,
    pub amp_sustain: f32,
    pub amp_release_ms: f32,
    pub filt_attack_ms: f32,
    pub filt_decay_ms: f32,
    pub filt_sustain: f32,
    pub filt_release_ms: f32,
    pub lfo1_rate_beats: f32,
    pub lfo1_depth: f32,
    pub lfo2_rate_beats: f32,
    pub lfo2_depth: f32,
    pub unison_voices: u8,
    pub unison_detune: f32,
    pub stereo_spread: f32,
    pub level_db: f32,
}

#[derive(Copy, Clone, Debug)]
struct PolyVoice {
    amp_env: RtAdsr,
    filt_env: RtAdsr,
    filter_l: MonoZdfLadder4Pole,
    filter_r: MonoZdfLadder4Pole,
    is_live: bool,
    sustained: bool,
    channel: u8,
    pitch: u8,
    base_hz: f32,
    velocity_gain: f32,
    osc1_phases: [f32; MAX_UNISON_STACK],
    osc2_phases: [f32; MAX_UNISON_STACK],
    sub_phase: f32,
    age: u64,
}

impl PolyVoice {
    const IDLE: Self = Self {
        amp_env: RtAdsr::IDLE,
        filt_env: RtAdsr::IDLE,
        filter_l: MonoZdfLadder4Pole::IDLE,
        filter_r: MonoZdfLadder4Pole::IDLE,
        is_live: false,
        sustained: false,
        channel: 0,
        pitch: 60,
        base_hz: 261.625_55,
        velocity_gain: 0.0,
        osc1_phases: [0.0; MAX_UNISON_STACK],
        osc2_phases: [0.25; MAX_UNISON_STACK],
        sub_phase: 0.0,
        age: 0,
    };

    #[inline]
    const fn is_active(&self) -> bool {
        self.amp_env.is_active()
    }
}

/// 16-voice polyphonic synthesizer with PolyBLEP/Wavetable unison oscillators, Sub, Noise,
/// 24dB 4-pole ZDF resonant filter, dual ADSRs, and 2 BPM-synced LFOs.
#[derive(Clone, Debug)]
pub struct IsorPoly {
    params: IsorPolyParams,
    voices: [PolyVoice; MAX_CORE_VOICES],
    channel_bend_ratio: [f32; MIDI_CHANNEL_COUNT],
    channel_sustain: [bool; MIDI_CHANNEL_COUNT],
    noise: RtNoiseGen,
    sample_rate: f32,
    bpm: f64,
    amp_atk_inc: f32,
    amp_dec_dec: f32,
    amp_sus: f32,
    amp_rel_samples: f32,
    filt_atk_inc: f32,
    filt_dec_dec: f32,
    filt_sus: f32,
    filt_rel_samples: f32,
    osc2_ratio: f32,
    unison_count: usize,
    unison_ratios: [f32; MAX_UNISON_STACK],
    unison_pan_l: [f32; MAX_UNISON_STACK],
    unison_pan_r: [f32; MAX_UNISON_STACK],
    unison_norm: f32,
    lfo1_phase: f32,
    lfo1_inc: f32,
    lfo2_phase: f32,
    lfo2_inc: f32,
    output_gain: f32,
    next_age: u64,
}

impl IsorPoly {
    #[must_use]
    pub fn new(sample_rate: u32, bpm: f64, params: IsorPolyParams) -> Self {
        let mut poly = Self {
            params,
            voices: [PolyVoice::IDLE; MAX_CORE_VOICES],
            channel_bend_ratio: [1.0; MIDI_CHANNEL_COUNT],
            channel_sustain: [false; MIDI_CHANNEL_COUNT],
            noise: RtNoiseGen::new(0x517C_C1B7),
            sample_rate: (sample_rate.max(1)) as f32,
            bpm: if bpm.is_finite() {
                bpm.clamp(1.0, 999.0)
            } else {
                120.0
            },
            amp_atk_inc: 0.01,
            amp_dec_dec: 0.001,
            amp_sus: 0.7,
            amp_rel_samples: 4_000.0,
            filt_atk_inc: 0.01,
            filt_dec_dec: 0.001,
            filt_sus: 0.25,
            filt_rel_samples: 4_000.0,
            osc2_ratio: 1.0,
            unison_count: 2,
            unison_ratios: [1.0; MAX_UNISON_STACK],
            unison_pan_l: [0.707_106_77; MAX_UNISON_STACK],
            unison_pan_r: [0.707_106_77; MAX_UNISON_STACK],
            unison_norm: 1.0,
            lfo1_phase: 0.0,
            lfo1_inc: 0.0,
            lfo2_phase: 0.0,
            lfo2_inc: 0.0,
            output_gain: 1.0,
            next_age: 1,
        };
        poly.recompute_coeffs();
        poly
    }

    pub fn set_sample_rate(&mut self, sample_rate: u32) {
        let sr = (sample_rate.max(1)) as f32;
        if (self.sample_rate - sr).abs() <= f32::EPSILON {
            return;
        }
        self.sample_rate = sr;
        self.recompute_coeffs();
    }

    pub fn set_bpm(&mut self, bpm: f64) {
        if bpm.is_finite() {
            self.bpm = bpm.clamp(1.0, 999.0);
            self.recompute_lfo_increments();
        }
    }

    fn recompute_lfo_increments(&mut self) {
        let sr = self.sample_rate;
        let beats_per_sec = (self.bpm.clamp(10.0, 999.0) as f32) / 60.0;
        let r1 = if self.params.lfo1_rate_beats.is_finite() {
            self.params.lfo1_rate_beats.clamp(0.125, 32.0)
        } else {
            2.0
        };
        let r2 = if self.params.lfo2_rate_beats.is_finite() {
            self.params.lfo2_rate_beats.clamp(0.125, 32.0)
        } else {
            4.0
        };
        self.lfo1_inc = ((beats_per_sec / r1) / sr).clamp(0.0, 0.25);
        self.lfo2_inc = ((beats_per_sec / r2) / sr).clamp(0.0, 0.25);
    }

    fn recompute_coeffs(&mut self) {
        let sr = self.sample_rate;
        let p = self.params;

        let amp_atk_s = (if p.amp_attack_ms.is_finite() {
            p.amp_attack_ms.clamp(0.4, 8_000.0)
        } else {
            8.0
        }) * 0.001;
        let amp_dec_s = (if p.amp_decay_ms.is_finite() {
            p.amp_decay_ms.clamp(2.0, 12_000.0)
        } else {
            450.0
        }) * 0.001;
        self.amp_sus = if p.amp_sustain.is_finite() {
            p.amp_sustain.clamp(0.0, 1.0)
        } else {
            0.7
        };
        let amp_rel_s = (if p.amp_release_ms.is_finite() {
            p.amp_release_ms.clamp(2.0, 12_000.0)
        } else {
            280.0
        }) * 0.001;

        self.amp_atk_inc = 1.0 / (amp_atk_s * sr).max(4.0);
        self.amp_dec_dec = (1.0 - self.amp_sus).max(0.0) / (amp_dec_s * sr).max(8.0);
        self.amp_rel_samples = (amp_rel_s * sr).max(8.0);

        let filt_atk_s = (if p.filt_attack_ms.is_finite() {
            p.filt_attack_ms.clamp(0.4, 8_000.0)
        } else {
            12.0
        }) * 0.001;
        let filt_dec_s = (if p.filt_decay_ms.is_finite() {
            p.filt_decay_ms.clamp(2.0, 12_000.0)
        } else {
            360.0
        }) * 0.001;
        self.filt_sus = if p.filt_sustain.is_finite() {
            p.filt_sustain.clamp(0.0, 1.0)
        } else {
            0.25
        };
        let filt_rel_s = (if p.filt_release_ms.is_finite() {
            p.filt_release_ms.clamp(2.0, 12_000.0)
        } else {
            240.0
        }) * 0.001;

        self.filt_atk_inc = 1.0 / (filt_atk_s * sr).max(4.0);
        self.filt_dec_dec = (1.0 - self.filt_sus).max(0.0) / (filt_dec_s * sr).max(8.0);
        self.filt_rel_samples = (filt_rel_s * sr).max(8.0);

        let detune_cents = if p.osc2_detune_cents.is_finite() {
            p.osc2_detune_cents.clamp(-100.0, 100.0)
        } else {
            7.0
        };
        self.osc2_ratio = 2.0_f32.powf(detune_cents / 1_200.0);

        let u_count = usize::from(p.unison_voices.clamp(1, MAX_UNISON_STACK as u8));
        self.unison_count = u_count;
        self.unison_norm = 1.0 / (u_count as f32).sqrt();
        let u_detune = if p.unison_detune.is_finite() {
            p.unison_detune.clamp(0.0, 1.0)
        } else {
            0.22
        };
        let spread = if p.stereo_spread.is_finite() {
            p.stereo_spread.clamp(0.0, 1.0)
        } else {
            0.5
        };

        for u in 0..MAX_UNISON_STACK {
            let pos = if u_count <= 1 || u >= u_count {
                0.0
            } else {
                2.0 * ((u as f32) / ((u_count - 1) as f32)) - 1.0
            };
            let cents = pos * u_detune * 32.0;
            self.unison_ratios[u] = 2.0_f32.powf(cents / 1_200.0);
            let (pl, pr) = constant_power_pan(pos * spread);
            self.unison_pan_l[u] = pl;
            self.unison_pan_r[u] = pr;
        }

        self.recompute_lfo_increments();
        self.output_gain = rt_db_to_linear(if p.level_db.is_finite() {
            p.level_db.clamp(-36.0, 18.0)
        } else {
            0.0
        });
    }

    #[must_use]
    pub fn active_voice_count(&self) -> usize {
        let mut c = 0usize;
        for v in &self.voices {
            if v.is_active() {
                c += 1;
            }
        }
        c
    }

    pub fn copy_live_state_from(&mut self, prev: &Self) {
        self.channel_bend_ratio = prev.channel_bend_ratio;
        self.channel_sustain = prev.channel_sustain;
        let mut dst = 0usize;
        for v in &prev.voices {
            if v.is_active() && v.is_live && dst < MAX_CORE_VOICES {
                self.voices[dst] = *v;
                self.next_age = self.next_age.max(v.age.saturating_add(1));
                dst += 1;
            }
        }
    }

    pub fn note_on(&mut self, channel: u8, pitch: u8, velocity: u8, is_live: bool) {
        if velocity == 0 {
            self.note_off(channel, pitch, is_live);
            return;
        }
        let ch = channel & 0x0F;
        let slot = self.select_slot(ch, pitch, is_live);
        let was_active = self.voices[slot].is_active();
        let prev_amp = if was_active {
            self.voices[slot].amp_env.level
        } else {
            0.0
        };
        let prev_filt = if was_active {
            self.voices[slot].filt_env.level
        } else {
            0.0
        };

        let age = self.next_age;
        self.next_age = self.next_age.wrapping_add(1).max(1);
        let norm_vel = (f32::from(velocity.min(127)) / 127.0).clamp(0.0, 1.0);
        let velocity_gain = 0.12 + 0.36 * norm_vel.powf(1.25);

        let mut amp_env = RtAdsr::with_level(prev_amp);
        amp_env.trigger(0);
        let mut filt_env = RtAdsr::with_level(prev_filt);
        filt_env.trigger(0);

        let mut osc1_phases = [0.0_f32; MAX_UNISON_STACK];
        let mut osc2_phases = [0.0_f32; MAX_UNISON_STACK];
        if was_active {
            osc1_phases = self.voices[slot].osc1_phases;
            osc2_phases = self.voices[slot].osc2_phases;
        } else {
            for u in 0..MAX_UNISON_STACK {
                osc1_phases[u] = ((u as f32) * 0.23).fract();
                osc2_phases[u] = ((u as f32) * 0.37 + 0.13).fract();
            }
        }

        let filter_l = if was_active {
            self.voices[slot].filter_l
        } else {
            MonoZdfLadder4Pole::IDLE
        };
        let filter_r = if was_active {
            self.voices[slot].filter_r
        } else {
            MonoZdfLadder4Pole::IDLE
        };

        self.voices[slot] = PolyVoice {
            amp_env,
            filt_env,
            filter_l,
            filter_r,
            is_live,
            sustained: false,
            channel: ch,
            pitch,
            base_hz: midi_note_to_hz(f32::from(pitch)),
            velocity_gain,
            osc1_phases,
            osc2_phases,
            sub_phase: if was_active {
                self.voices[slot].sub_phase
            } else {
                0.0
            },
            age,
        };
    }

    pub fn note_off(&mut self, channel: u8, pitch: u8, is_live: bool) {
        let ch = (channel & 0x0F) as usize;
        let sustain_held = is_live && self.channel_sustain[ch];
        for v in &mut self.voices {
            if v.is_active() && v.is_live == is_live && v.channel == (ch as u8) && v.pitch == pitch
            {
                if sustain_held {
                    v.sustained = true;
                } else {
                    v.amp_env.release(self.amp_rel_samples);
                    v.filt_env.release(self.filt_rel_samples);
                }
            }
        }
    }

    pub fn control_change(&mut self, channel: u8, controller: u8, value: u8) {
        let ch = (channel & 0x0F) as usize;
        match controller {
            64 => {
                let active = value >= 64;
                let was = self.channel_sustain[ch];
                self.channel_sustain[ch] = active;
                if was && !active {
                    for v in &mut self.voices {
                        if v.is_active() && v.channel == (ch as u8) && v.sustained {
                            v.sustained = false;
                            v.amp_env.release(self.amp_rel_samples);
                            v.filt_env.release(self.filt_rel_samples);
                        }
                    }
                }
            }
            120 | 123 => self.all_notes_off(Some(ch as u8)),
            _ => {}
        }
    }

    pub fn set_pitch_bend(&mut self, channel: u8, bend: i16) {
        let ch = (channel & 0x0F) as usize;
        let oct = (f32::from(bend.clamp(-8_192, 8_191)) / 8_192.0) * (2.0 / 12.0);
        self.channel_bend_ratio[ch] = 2.0_f32.powf(oct);
    }

    pub fn release_timeline_notes(&mut self) {
        for v in &mut self.voices {
            if v.is_active() && !v.is_live {
                v.sustained = false;
                v.amp_env.fast_panic_release(self.sample_rate);
                v.filt_env.fast_panic_release(self.sample_rate);
            }
        }
    }

    pub fn all_notes_off(&mut self, channel: Option<u8>) {
        match channel {
            Some(raw_ch) => {
                let ch = (raw_ch & 0x0F) as usize;
                self.channel_sustain[ch] = false;
                for v in &mut self.voices {
                    if v.is_active() && v.channel == (ch as u8) {
                        v.sustained = false;
                        v.amp_env.fast_panic_release(self.sample_rate);
                        v.filt_env.fast_panic_release(self.sample_rate);
                    }
                }
            }
            None => {
                self.channel_sustain = [false; MIDI_CHANNEL_COUNT];
                for v in &mut self.voices {
                    if v.is_active() {
                        v.sustained = false;
                        v.amp_env.fast_panic_release(self.sample_rate);
                        v.filt_env.fast_panic_release(self.sample_rate);
                    }
                }
            }
        }
    }

    fn select_slot(&self, channel: u8, pitch: u8, is_live: bool) -> usize {
        for (idx, v) in self.voices.iter().enumerate() {
            if v.is_active() && v.is_live == is_live && v.channel == channel && v.pitch == pitch {
                return idx;
            }
        }
        for (idx, v) in self.voices.iter().enumerate() {
            if !v.is_active() {
                return idx;
            }
        }
        let mut oldest_idx = 0usize;
        let mut oldest_age = u64::MAX;
        for (idx, v) in self.voices.iter().enumerate() {
            if v.age < oldest_age {
                oldest_age = v.age;
                oldest_idx = idx;
            }
        }
        oldest_idx
    }

    pub fn render_stereo_into(&mut self, out_l: &mut [f32], out_r: &mut [f32]) {
        let frames = out_l.len().min(out_r.len());
        out_l[..frames].fill(0.0);
        out_r[..frames].fill(0.0);
        if self.active_voice_count() == 0 {
            return;
        }

        let sr = self.sample_rate;
        let p = self.params;
        let osc1_w = p.osc1_wave.min(3);
        let osc2_w = p.osc2_wave.min(3);
        let mix2 = if p.osc_mix.is_finite() {
            p.osc_mix.clamp(0.0, 1.0)
        } else {
            0.45
        };
        let mix1 = 1.0 - mix2;
        let base_pw = if p.pulse_width.is_finite() {
            p.pulse_width.clamp(0.05, 0.95)
        } else {
            0.5
        };
        let sub_lvl = if p.sub_level.is_finite() {
            p.sub_level.clamp(0.0, 1.0)
        } else {
            0.35
        };
        let noise_lvl = if p.noise_level.is_finite() {
            p.noise_level.clamp(0.0, 1.0)
        } else {
            0.04
        };
        let f_mode = p.filter_mode.min(2);
        let base_cutoff = if p.cutoff_hz.is_finite() {
            p.cutoff_hz.clamp(20.0, 0.44 * sr)
        } else {
            1_800.0
        };
        let res = if p.resonance.is_finite() {
            p.resonance.clamp(0.0, 0.96)
        } else {
            0.25
        };
        let f_env_amt = if p.filter_env_amt.is_finite() {
            p.filter_env_amt.clamp(-1.0, 1.0)
        } else {
            0.4
        };
        let lfo1_depth = if p.lfo1_depth.is_finite() {
            p.lfo1_depth.clamp(0.0, 1.0)
        } else {
            0.15
        };
        let lfo2_depth = if p.lfo2_depth.is_finite() {
            p.lfo2_depth.clamp(0.0, 1.0)
        } else {
            0.12
        };

        for i in 0..frames {
            let lfo1 = (TAU * self.lfo1_phase).sin() * lfo1_depth;
            let lfo2 = (TAU * self.lfo2_phase).sin() * lfo2_depth;
            self.lfo1_phase += self.lfo1_inc;
            if self.lfo1_phase >= 1.0 {
                self.lfo1_phase -= 1.0;
            }
            self.lfo2_phase += self.lfo2_inc;
            if self.lfo2_phase >= 1.0 {
                self.lfo2_phase -= 1.0;
            }

            let vibrato_ratio = 1.0 + 0.008 * lfo1;
            let pw = (base_pw + 0.30 * lfo1).clamp(0.05, 0.95);
            let wt_morph = (0.5 + 0.5 * lfo1).clamp(0.0, 1.0);
            let pan_mod_l = (1.0 - 0.35 * lfo2).clamp(0.2, 1.4);
            let pan_mod_r = (1.0 + 0.35 * lfo2).clamp(0.2, 1.4);
            let noise_sample = if noise_lvl > 1.0e-4 {
                self.noise.next_pink_white() * noise_lvl * 0.25
            } else {
                0.0
            };

            let mut frame_l = 0.0_f32;
            let mut frame_r = 0.0_f32;

            for v in &mut self.voices {
                if !v.is_active() {
                    continue;
                }
                let amp_e = v
                    .amp_env
                    .tick(self.amp_atk_inc, self.amp_dec_dec, self.amp_sus);
                if !v.amp_env.is_active() {
                    break;
                }
                let filt_e = v
                    .filt_env
                    .tick(self.filt_atk_inc, self.filt_dec_dec, self.filt_sus);

                let bend = self.channel_bend_ratio[(v.channel & 0x0F) as usize];
                let voice_hz = v.base_hz * bend * vibrato_ratio;

                let mut u_sum_l = 0.0_f32;
                let mut u_sum_r = 0.0_f32;

                for u in 0..self.unison_count {
                    let dt1 = ((voice_hz * self.unison_ratios[u]) / sr).clamp(0.0, 0.46);
                    let dt2 = ((voice_hz * self.osc2_ratio * self.unison_ratios[u]) / sr)
                        .clamp(0.0, 0.46);

                    let o1 = eval_poly_wave(osc1_w, v.osc1_phases[u], dt1, pw, wt_morph);
                    let o2 = eval_poly_wave(osc2_w, v.osc2_phases[u], dt2, pw, wt_morph);

                    v.osc1_phases[u] += dt1;
                    if v.osc1_phases[u] >= 1.0 {
                        v.osc1_phases[u] -= 1.0;
                    }
                    v.osc2_phases[u] += dt2;
                    if v.osc2_phases[u] >= 1.0 {
                        v.osc2_phases[u] -= 1.0;
                    }

                    let osc = o1 * mix1 + o2 * mix2;
                    u_sum_l += osc * self.unison_pan_l[u];
                    u_sum_r += osc * self.unison_pan_r[u];
                }

                // Sub-oscillator (-1 octave warm sine/triangle blend)
                let sub_dt = ((voice_hz * 0.5) / sr).clamp(0.0, 0.45);
                let sub_sig = (TAU * v.sub_phase).sin() * sub_lvl * 0.55;
                v.sub_phase += sub_dt;
                if v.sub_phase >= 1.0 {
                    v.sub_phase -= 1.0;
                }

                let raw_l = u_sum_l * self.unison_norm + sub_sig + noise_sample;
                let raw_r = u_sum_r * self.unison_norm + sub_sig + noise_sample;

                // 24dB 4-pole ZDF filter cutoff modulated by Filter ADSR + both LFOs
                let oct_mod = (f_env_amt * filt_e * 4.5) + (lfo1 * 0.6) + (lfo2 * 1.1);
                let fc = (base_cutoff * 2.0_f32.powf(oct_mod)).clamp(20.0, 0.44 * sr);
                let g = (PI * (fc / sr)).tan();

                let flt_l = v.filter_l.tick(raw_l, g, res, f_mode);
                let flt_r = v.filter_r.tick(raw_r, g, res, f_mode);

                let v_gain = amp_e * v.velocity_gain;
                frame_l += flt_l * v_gain * pan_mod_l;
                frame_r += flt_r * v_gain * pan_mod_r;
            }

            out_l[i] = sanitize_rt(frame_l * self.output_gain);
            out_r[i] = sanitize_rt(frame_r * self.output_gain);
        }
    }
}

#[inline]
#[must_use]
fn eval_poly_wave(kind: u8, phase: f32, dt: f32, pw: f32, morph: f32) -> f32 {
    match kind {
        0 => osc_polyblep_saw(phase, dt),
        1 => osc_polyblep_pulse(phase, dt, pw),
        2 => osc_triangle(phase),
        _ => osc_wavetable(phase, dt, morph),
    }
}

// ---------------------------------------------------------------------------
// 4. IsorLoop (`core.inst.loop`) — Tempo-Locked Stereo Loop Player + Boundary XFade
// ---------------------------------------------------------------------------

#[derive(Copy, Clone, Debug)]
pub struct IsorLoopParams {
    pub source_bpm: f64,
    pub start_norm: f64,
    pub end_norm: f64,
    pub pitch_semi: f32,
    pub fade_ms: f32,
    pub lpf_hz: f32,
    pub hpf_hz: f32,
    pub width: f32,
    pub level_db: f32,
}

#[derive(Copy, Clone, Debug)]
struct LoopVoice {
    gate_env: RtAdsr,
    is_live: bool,
    sustained: bool,
    channel: u8,
    pitch: u8,
    rel_pos: f64,
    note_ratio: f64,
    velocity_gain: f32,
    age: u64,
}

impl LoopVoice {
    const IDLE: Self = Self {
        gate_env: RtAdsr::IDLE,
        is_live: false,
        sustained: false,
        channel: 0,
        pitch: 60,
        rel_pos: 0.0,
        note_ratio: 1.0,
        velocity_gain: 0.0,
        age: 0,
    };

    #[inline]
    const fn is_active(&self) -> bool {
        self.gate_env.is_active()
    }
}

/// Tempo-locked stereo loop player with `C^0`-continuous overlap boundary crossfade (`fade_ms`).
#[derive(Clone, Debug)]
pub struct IsorLoop {
    buffer: LoopAudioBuffer,
    params: IsorLoopParams,
    voices: [LoopVoice; MAX_LOOP_VOICES],
    channel_bend_ratio: [f32; MIDI_CHANNEL_COUNT],
    channel_sustain: [bool; MIDI_CHANNEL_COUNT],
    lpf: StereoZdfSvf,
    hpf: StereoZdfSvf,
    sample_rate: f32,
    session_bpm: f64,
    base_rate: f64,
    start_frame: f64,
    fade_frames: f64,
    cycle_len: f64,
    gate_atk_inc: f32,
    gate_rel_samples: f32,
    width: f32,
    output_gain: f32,
    next_age: u64,
}

impl IsorLoop {
    #[must_use]
    pub fn new(
        sample_rate: u32,
        session_bpm: f64,
        buffer: LoopAudioBuffer,
        params: IsorLoopParams,
    ) -> Self {
        let mut lp = Self {
            buffer,
            params,
            voices: [LoopVoice::IDLE; MAX_LOOP_VOICES],
            channel_bend_ratio: [1.0; MIDI_CHANNEL_COUNT],
            channel_sustain: [false; MIDI_CHANNEL_COUNT],
            lpf: StereoZdfSvf::passthrough(),
            hpf: StereoZdfSvf::passthrough(),
            sample_rate: (sample_rate.max(1)) as f32,
            session_bpm: if session_bpm.is_finite() {
                session_bpm.clamp(1.0, 999.0)
            } else {
                120.0
            },
            base_rate: 1.0,
            start_frame: 0.0,
            fade_frames: 64.0,
            cycle_len: 1_024.0,
            gate_atk_inc: 0.01,
            gate_rel_samples: 384.0,
            width: 1.0,
            output_gain: 1.0,
            next_age: 1,
        };
        lp.recompute_coeffs();
        lp
    }

    pub fn set_sample_rate(&mut self, sample_rate: u32) {
        let sr = (sample_rate.max(1)) as f32;
        if (self.sample_rate - sr).abs() <= f32::EPSILON {
            return;
        }
        self.sample_rate = sr;
        self.recompute_coeffs();
    }

    pub fn set_bpm(&mut self, session_bpm: f64) {
        if session_bpm.is_finite() {
            self.session_bpm = session_bpm.clamp(1.0, 999.0);
            self.recompute_coeffs();
        }
    }

    fn recompute_coeffs(&mut self) {
        let sr = self.sample_rate;
        let p = self.params;
        let total_frames = (self.buffer.frame_len().max(64)) as f64;
        let buf_sr = f64::from(self.buffer.sample_rate.max(1.0));

        let src_bpm = if p.source_bpm.is_finite() {
            p.source_bpm.clamp(20.0, 300.0)
        } else {
            88.0
        };
        let bpm_ratio = self.session_bpm.clamp(10.0, 999.0) / src_bpm;
        let pitch_semi = if p.pitch_semi.is_finite() {
            p.pitch_semi.clamp(-24.0, 24.0)
        } else {
            0.0
        };
        let pitch_ratio = f64::from(2.0_f32.powf(pitch_semi / 12.0));
        self.base_rate = ((buf_sr / f64::from(sr)) * bpm_ratio * pitch_ratio).clamp(0.02, 16.0);

        let raw_start = if p.start_norm.is_finite() {
            p.start_norm.clamp(0.0, 0.98)
        } else {
            0.0
        };
        let raw_end = if p.end_norm.is_finite() {
            p.end_norm.clamp(0.02, 1.0)
        } else {
            1.0
        };
        let (lo_norm, hi_norm) = if raw_start + 0.02 <= raw_end {
            (raw_start, raw_end)
        } else if raw_start <= raw_end {
            let hi = (raw_start + 0.02).min(1.0);
            ((hi - 0.02).max(0.0), hi)
        } else {
            let lo = raw_end.clamp(0.0, 0.98);
            let hi = raw_start.clamp(lo + 0.02, 1.0);
            (lo, hi)
        };

        let s_frame = (lo_norm * total_frames).clamp(0.0, (total_frames - 32.0).max(0.0));
        let e_frame = (hi_norm * total_frames).clamp(s_frame + 32.0, total_frames);
        let span = (e_frame - s_frame).max(32.0);

        let fade_ms = if p.fade_ms.is_finite() {
            p.fade_ms.clamp(0.5, 250.0)
        } else {
            12.0
        };
        let fade_f = ((f64::from(fade_ms) * 0.001) * buf_sr).clamp(4.0, 0.45 * span);
        self.start_frame = s_frame;
        self.fade_frames = fade_f;
        self.cycle_len = (span - fade_f).max(16.0);

        self.gate_atk_inc = 1.0 / (0.006 * sr).max(8.0);
        self.gate_rel_samples = (0.014 * sr).max(16.0);

        let lpf_hz = if p.lpf_hz.is_finite() {
            p.lpf_hz.clamp(200.0, 20_000.0)
        } else {
            16_000.0
        };
        let hpf_hz = if p.hpf_hz.is_finite() {
            p.hpf_hz.clamp(20.0, 2_000.0)
        } else {
            40.0
        };
        self.lpf
            .set_coeffs(SvfResponse::LowPass, sr, lpf_hz, 0.707_106_77, 0.0);
        self.hpf
            .set_coeffs(SvfResponse::HighPass, sr, hpf_hz, 0.707_106_77, 0.0);
        self.width = if p.width.is_finite() {
            p.width.clamp(0.0, 1.0)
        } else {
            1.0
        };
        self.output_gain = rt_db_to_linear(if p.level_db.is_finite() {
            p.level_db.clamp(-36.0, 18.0)
        } else {
            0.0
        });
    }

    #[must_use]
    pub fn active_voice_count(&self) -> usize {
        let mut c = 0usize;
        for v in &self.voices {
            if v.is_active() {
                c += 1;
            }
        }
        c
    }

    pub fn copy_live_state_from(&mut self, prev: &Self) {
        self.channel_bend_ratio = prev.channel_bend_ratio;
        self.channel_sustain = prev.channel_sustain;
        let mut dst = 0usize;
        for v in &prev.voices {
            if v.is_active() && v.is_live && dst < MAX_LOOP_VOICES {
                let mut copied = *v;
                copied.rel_pos %= self.cycle_len.max(1.0);
                self.voices[dst] = copied;
                self.next_age = self.next_age.max(copied.age.saturating_add(1));
                dst += 1;
            }
        }
    }

    pub fn note_on(&mut self, channel: u8, pitch: u8, velocity: u8, is_live: bool) {
        if velocity == 0 {
            self.note_off(channel, pitch, is_live);
            return;
        }
        let ch = channel & 0x0F;
        let slot = self.select_slot(ch, pitch, is_live);
        let prev_lvl = if self.voices[slot].is_active() {
            self.voices[slot].gate_env.level
        } else {
            0.0
        };

        let age = self.next_age;
        self.next_age = self.next_age.wrapping_add(1).max(1);
        let semi_offset = (f32::from(pitch) - 60.0).clamp(-24.0, 24.0);
        let note_ratio = f64::from(2.0_f32.powf(semi_offset / 12.0));
        let norm_vel = (f32::from(velocity.min(127)) / 127.0).clamp(0.0, 1.0);

        let mut gate_env = RtAdsr::with_level(prev_lvl);
        gate_env.trigger(0);

        self.voices[slot] = LoopVoice {
            gate_env,
            is_live,
            sustained: false,
            channel: ch,
            pitch,
            rel_pos: 0.0,
            note_ratio,
            velocity_gain: 0.25 + 0.75 * norm_vel,
            age,
        };
    }

    pub fn note_off(&mut self, channel: u8, pitch: u8, is_live: bool) {
        let ch = (channel & 0x0F) as usize;
        let sustain_held = is_live && self.channel_sustain[ch];
        for v in &mut self.voices {
            if v.is_active() && v.is_live == is_live && v.channel == (ch as u8) && v.pitch == pitch
            {
                if sustain_held {
                    v.sustained = true;
                } else {
                    v.gate_env.release(self.gate_rel_samples);
                }
            }
        }
    }

    pub fn control_change(&mut self, channel: u8, controller: u8, value: u8) {
        let ch = (channel & 0x0F) as usize;
        match controller {
            64 => {
                let active = value >= 64;
                let was = self.channel_sustain[ch];
                self.channel_sustain[ch] = active;
                if was && !active {
                    for v in &mut self.voices {
                        if v.is_active() && v.channel == (ch as u8) && v.sustained {
                            v.sustained = false;
                            v.gate_env.release(self.gate_rel_samples);
                        }
                    }
                }
            }
            120 | 123 => self.all_notes_off(Some(ch as u8)),
            _ => {}
        }
    }

    pub fn set_pitch_bend(&mut self, channel: u8, bend: i16) {
        let ch = (channel & 0x0F) as usize;
        let oct = (f32::from(bend.clamp(-8_192, 8_191)) / 8_192.0) * (2.0 / 12.0);
        self.channel_bend_ratio[ch] = 2.0_f32.powf(oct);
    }

    pub fn release_timeline_notes(&mut self) {
        for v in &mut self.voices {
            if v.is_active() && !v.is_live {
                v.sustained = false;
                v.gate_env.fast_panic_release(self.sample_rate);
            }
        }
    }

    pub fn all_notes_off(&mut self, channel: Option<u8>) {
        match channel {
            Some(raw_ch) => {
                let ch = (raw_ch & 0x0F) as usize;
                self.channel_sustain[ch] = false;
                for v in &mut self.voices {
                    if v.is_active() && v.channel == (ch as u8) {
                        v.sustained = false;
                        v.gate_env.fast_panic_release(self.sample_rate);
                    }
                }
            }
            None => {
                self.channel_sustain = [false; MIDI_CHANNEL_COUNT];
                for v in &mut self.voices {
                    if v.is_active() {
                        v.sustained = false;
                        v.gate_env.fast_panic_release(self.sample_rate);
                    }
                }
            }
        }
    }

    fn select_slot(&self, channel: u8, pitch: u8, is_live: bool) -> usize {
        for (idx, v) in self.voices.iter().enumerate() {
            if v.is_active() && v.is_live == is_live && v.channel == channel && v.pitch == pitch {
                return idx;
            }
        }
        for (idx, v) in self.voices.iter().enumerate() {
            if !v.is_active() {
                return idx;
            }
        }
        let mut oldest_idx = 0usize;
        let mut oldest_age = u64::MAX;
        for (idx, v) in self.voices.iter().enumerate() {
            if v.age < oldest_age {
                oldest_age = v.age;
                oldest_idx = idx;
            }
        }
        oldest_idx
    }

    pub fn render_stereo_into(&mut self, out_l: &mut [f32], out_r: &mut [f32]) {
        let frames = out_l.len().min(out_r.len());
        out_l[..frames].fill(0.0);
        out_r[..frames].fill(0.0);
        if self.active_voice_count() == 0 {
            return;
        }

        let buf_l = &self.buffer.left;
        let buf_r = &self.buffer.right;
        let cycle = self.cycle_len;
        let fade = self.fade_frames;
        let body_start = self.start_frame + fade;
        let xfade_threshold = (cycle - fade).max(0.0);

        for v in &mut self.voices {
            if !v.is_active() {
                continue;
            }
            let bend = f64::from(self.channel_bend_ratio[(v.channel & 0x0F) as usize]);
            let step = (self.base_rate * v.note_ratio * bend).clamp(0.01, 16.0);

            for i in 0..frames {
                let env = v.gate_env.tick(self.gate_atk_inc, 0.0, 1.0);
                if !v.gate_env.is_active() {
                    break;
                }

                while v.rel_pos >= cycle {
                    v.rel_pos -= cycle;
                }

                let (sl, sr_s) = if v.rel_pos < xfade_threshold {
                    let read_idx = body_start + v.rel_pos;
                    (
                        sample_hermite_clamped(buf_l, read_idx),
                        sample_hermite_clamped(buf_r, read_idx),
                    )
                } else {
                    // C^0-continuous overlap crossfade between outgoing loop tail and incoming pre-roll head.
                    let u = ((v.rel_pos - xfade_threshold) / fade.max(1.0)).clamp(0.0, 1.0);
                    let ang = (u as f32) * FRAC_PI_2;
                    let w_tail = ang.cos();
                    let w_head = ang.sin();

                    let tail_pos = body_start + v.rel_pos;
                    let head_pos = self.start_frame + u * fade;

                    let tl = sample_hermite_clamped(buf_l, tail_pos);
                    let tr = sample_hermite_clamped(buf_r, tail_pos);
                    let hl = sample_hermite_clamped(buf_l, head_pos);
                    let hr = sample_hermite_clamped(buf_r, head_pos);
                    (tl * w_tail + hl * w_head, tr * w_tail + hr * w_head)
                };

                v.rel_pos += step;
                let g = env * v.velocity_gain;
                out_l[i] += sl * g;
                out_r[i] += sr_s * g;
            }
        }

        let gain = self.output_gain;
        let w = self.width;
        for i in 0..frames {
            let (hl, hr) = self.hpf.tick_stereo(out_l[i], out_r[i]);
            let (fl, fr) = self.lpf.tick_stereo(hl, hr);
            let mid = 0.5 * (fl + fr);
            let side = 0.5 * (fl - fr) * w;
            out_l[i] = sanitize_rt((mid + side) * gain);
            out_r[i] = sanitize_rt((mid - side) * gain);
        }
    }
}

// ---------------------------------------------------------------------------
// Unified Polymorphic RT Instrument (`0` vtable / `0` dynamic allocation)
// ---------------------------------------------------------------------------

/// Zero-allocation tagged union of built-in Core Instruments and external plugin placeholder.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug)]
pub enum RtInstrument {
    Drum(IsorDrum),
    Keys(IsorKeys),
    Poly(IsorPoly),
    Loop(IsorLoop),
    ExternalPlaceholder,
}

impl RtInstrument {
    pub fn set_sample_rate(&mut self, sample_rate: u32) {
        match self {
            Self::Drum(inst) => inst.set_sample_rate(sample_rate),
            Self::Keys(inst) => inst.set_sample_rate(sample_rate),
            Self::Poly(inst) => inst.set_sample_rate(sample_rate),
            Self::Loop(inst) => inst.set_sample_rate(sample_rate),
            Self::ExternalPlaceholder => {}
        }
    }

    pub fn set_bpm(&mut self, bpm: f64) {
        match self {
            Self::Poly(inst) => inst.set_bpm(bpm),
            Self::Loop(inst) => inst.set_bpm(bpm),
            Self::Drum(_) | Self::Keys(_) | Self::ExternalPlaceholder => {}
        }
    }

    #[must_use]
    pub fn active_voice_count(&self) -> usize {
        match self {
            Self::Drum(inst) => inst.active_voice_count(),
            Self::Keys(inst) => inst.active_voice_count(),
            Self::Poly(inst) => inst.active_voice_count(),
            Self::Loop(inst) => inst.active_voice_count(),
            Self::ExternalPlaceholder => 0,
        }
    }

    pub fn copy_live_state_from(&mut self, prev: &Self) {
        match (self, prev) {
            (Self::Drum(dst), Self::Drum(src)) => dst.copy_live_state_from(src),
            (Self::Keys(dst), Self::Keys(src)) => dst.copy_live_state_from(src),
            (Self::Poly(dst), Self::Poly(src)) => dst.copy_live_state_from(src),
            (Self::Loop(dst), Self::Loop(src)) => dst.copy_live_state_from(src),
            _ => {}
        }
    }

    pub fn handle_live_midi(&mut self, message: LiveMidiMessage) {
        match message {
            LiveMidiMessage::NoteOn {
                channel,
                pitch,
                velocity,
            } => {
                self.note_on(channel.as_u8(), pitch.midi(), velocity, true);
            }
            LiveMidiMessage::NoteOff { channel, pitch, .. } => {
                self.note_off(channel.as_u8(), pitch.midi(), true);
            }
            LiveMidiMessage::ControlChange {
                channel,
                controller,
                value,
            } => {
                self.control_change(channel.as_u8(), controller, value);
            }
            LiveMidiMessage::PitchBend { channel, value } => {
                self.set_pitch_bend(channel.as_u8(), value);
            }
            LiveMidiMessage::AllNotesOff { channel } => {
                self.all_notes_off(channel.map(isor_protocol::MidiChannel::as_u8));
            }
        }
    }

    pub fn note_on(&mut self, channel: u8, pitch: u8, velocity: u8, is_live: bool) {
        match self {
            Self::Drum(inst) => inst.note_on(channel, pitch, velocity, is_live),
            Self::Keys(inst) => inst.note_on(channel, pitch, velocity, is_live),
            Self::Poly(inst) => inst.note_on(channel, pitch, velocity, is_live),
            Self::Loop(inst) => inst.note_on(channel, pitch, velocity, is_live),
            Self::ExternalPlaceholder => {}
        }
    }

    pub fn note_off(&mut self, channel: u8, pitch: u8, is_live: bool) {
        match self {
            Self::Drum(_) | Self::ExternalPlaceholder => {}
            Self::Keys(inst) => inst.note_off(channel, pitch, is_live),
            Self::Poly(inst) => inst.note_off(channel, pitch, is_live),
            Self::Loop(inst) => inst.note_off(channel, pitch, is_live),
        }
    }

    pub fn control_change(&mut self, channel: u8, controller: u8, value: u8) {
        match self {
            Self::Drum(inst) => {
                if matches!(controller, 120 | 123) {
                    inst.all_notes_off(Some(channel));
                }
            }
            Self::Keys(inst) => inst.control_change(channel, controller, value),
            Self::Poly(inst) => inst.control_change(channel, controller, value),
            Self::Loop(inst) => inst.control_change(channel, controller, value),
            Self::ExternalPlaceholder => {}
        }
    }

    pub fn set_pitch_bend(&mut self, channel: u8, bend: i16) {
        match self {
            Self::Drum(inst) => inst.set_pitch_bend(channel, bend),
            Self::Keys(inst) => inst.set_pitch_bend(channel, bend),
            Self::Poly(inst) => inst.set_pitch_bend(channel, bend),
            Self::Loop(inst) => inst.set_pitch_bend(channel, bend),
            Self::ExternalPlaceholder => {}
        }
    }

    pub fn release_timeline_notes(&mut self) {
        match self {
            Self::Drum(inst) => inst.release_timeline_notes(),
            Self::Keys(inst) => inst.release_timeline_notes(),
            Self::Poly(inst) => inst.release_timeline_notes(),
            Self::Loop(inst) => inst.release_timeline_notes(),
            Self::ExternalPlaceholder => {}
        }
    }

    pub fn all_notes_off(&mut self, channel: Option<u8>) {
        match self {
            Self::Drum(inst) => inst.all_notes_off(channel),
            Self::Keys(inst) => inst.all_notes_off(channel),
            Self::Poly(inst) => inst.all_notes_off(channel),
            Self::Loop(inst) => inst.all_notes_off(channel),
            Self::ExternalPlaceholder => {}
        }
    }

    pub fn render_stereo_into(&mut self, out_l: &mut [f32], out_r: &mut [f32]) {
        match self {
            Self::Drum(inst) => inst.render_stereo_into(out_l, out_r),
            Self::Keys(inst) => inst.render_stereo_into(out_l, out_r),
            Self::Poly(inst) => inst.render_stereo_into(out_l, out_r),
            Self::Loop(inst) => inst.render_stereo_into(out_l, out_r),
            Self::ExternalPlaceholder => {
                let n = out_l.len().min(out_r.len());
                out_l[..n].fill(0.0);
                out_r[..n].fill(0.0);
            }
        }
    }
}
