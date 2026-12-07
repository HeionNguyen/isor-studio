//! Fixed-capacity real-time polyphonic test synthesizer for MIDI tracks and live monitoring.

use core::f32::consts::TAU;
use isor_protocol::LiveMidiMessage;

/// Maximum simultaneous polyphonic voices per MIDI track.
pub const MAX_SYNTH_VOICES: usize = 16;

/// Number of MIDI 1.0 channels (`0..16`).
pub const MIDI_CHANNEL_COUNT: usize = 16;

/// Envelope lifecycle stage for a single synthesizer voice.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum EnvelopeStage {
    #[default]
    Idle,
    Attack,
    Decay,
    Sustain,
    Release,
}

/// Stack-resident state for a single polyphonic oscillator + ADSR voice.
#[derive(Copy, Clone, Debug)]
pub struct VoiceState {
    pub stage: EnvelopeStage,
    pub is_live: bool,
    pub sustained: bool,
    pub channel: u8,
    pub pitch: u8,
    pub velocity_gain: f32,
    pub phase: f32,
    pub base_phase_inc: f32,
    pub env_level: f32,
    pub age: u64,
}

impl Default for VoiceState {
    fn default() -> Self {
        Self::IDLE
    }
}

impl VoiceState {
    /// Inactive zeroed voice constant.
    pub const IDLE: Self = Self {
        stage: EnvelopeStage::Idle,
        is_live: false,
        sustained: false,
        channel: 0,
        pitch: 60,
        velocity_gain: 0.0,
        phase: 0.0,
        base_phase_inc: 0.0,
        env_level: 0.0,
        age: 0,
    };

    #[inline]
    #[must_use]
    pub const fn is_active(&self) -> bool {
        !matches!(self.stage, EnvelopeStage::Idle)
    }
}

/// Pre-allocated 16-voice polyphonic synthesizer with pitch bend, sustain pedal, and voice stealing.
#[derive(Clone, Debug)]
pub struct PolySynth {
    voices: [VoiceState; MAX_SYNTH_VOICES],
    channel_bend_ratio: [f32; MIDI_CHANNEL_COUNT],
    channel_sustain: [bool; MIDI_CHANNEL_COUNT],
    sample_rate: f32,
    attack_inc: f32,
    decay_dec: f32,
    sustain_level: f32,
    release_dec: f32,
    is_percussion: bool,
    next_age: u64,
}

impl PolySynth {
    /// Creates a pre-allocated polyphonic synthesizer calibrated for `sample_rate`.
    #[must_use]
    pub fn new(sample_rate: u32, is_percussion: bool) -> Self {
        let sr = (sample_rate.max(1)) as f32;
        let sustain_level = if is_percussion { 0.0 } else { 0.75 };
        let attack_samples = (0.0025 * sr).max(1.0);
        let decay_samples = if is_percussion {
            (0.090 * sr).max(1.0)
        } else {
            (0.140 * sr).max(1.0)
        };
        let release_samples = (0.008 * sr).max(1.0);

        Self {
            voices: [VoiceState::IDLE; MAX_SYNTH_VOICES],
            channel_bend_ratio: [1.0; MIDI_CHANNEL_COUNT],
            channel_sustain: [false; MIDI_CHANNEL_COUNT],
            sample_rate: sr,
            attack_inc: 1.0 / attack_samples,
            decay_dec: (1.0 - sustain_level) / decay_samples,
            sustain_level,
            release_dec: 1.0 / release_samples,
            is_percussion,
            next_age: 1,
        }
    }

    /// Updates sample-rate envelope coefficients without dropping active voices.
    pub fn set_sample_rate(&mut self, sample_rate: u32) {
        let sr = (sample_rate.max(1)) as f32;
        if (self.sample_rate - sr).abs() <= f32::EPSILON {
            return;
        }
        self.sample_rate = sr;
        let attack_samples = (0.0025 * sr).max(1.0);
        let decay_samples = if self.is_percussion {
            (0.090 * sr).max(1.0)
        } else {
            (0.140 * sr).max(1.0)
        };
        let release_samples = (0.008 * sr).max(1.0);
        self.attack_inc = 1.0 / attack_samples;
        self.decay_dec = (1.0 - self.sustain_level) / decay_samples;
        self.release_dec = 1.0 / release_samples;
        for voice in &mut self.voices {
            if voice.is_active() {
                voice.base_phase_inc = midi_pitch_to_hz(voice.pitch) / sr;
            }
        }
    }

    /// Returns the number of currently active (non-idle) voices.
    #[must_use]
    pub fn active_voice_count(&self) -> usize {
        let mut count = 0usize;
        for voice in &self.voices {
            if voice.is_active() {
                count += 1;
            }
        }
        count
    }

    /// Copies live held-note state (`is_live == true`), pitch bend, and sustain across same-slot graph swaps.
    pub fn copy_live_state_from(&mut self, prev: &Self) {
        self.channel_bend_ratio = prev.channel_bend_ratio;
        self.channel_sustain = prev.channel_sustain;
        let mut dst_idx = 0usize;
        for voice in &prev.voices {
            if voice.is_active() && voice.is_live && dst_idx < MAX_SYNTH_VOICES {
                let mut copied = *voice;
                copied.base_phase_inc = midi_pitch_to_hz(copied.pitch) / self.sample_rate;
                self.voices[dst_idx] = copied;
                self.next_age = self.next_age.max(copied.age.saturating_add(1));
                dst_idx += 1;
            }
        }
    }

    /// Dispatches a validated `LiveMidiMessage` onto this synthesizer.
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

    /// Triggers or retriggers a voice with click-free envelope continuity and oldest/quietest stealing.
    pub fn note_on(&mut self, channel: u8, pitch: u8, velocity: u8, is_live: bool) {
        if velocity == 0 {
            self.note_off(channel, pitch, is_live);
            return;
        }
        let ch = (channel & 0x0F) as usize;
        let age = self.next_age;
        self.next_age = self.next_age.wrapping_add(1).max(1);

        let target_idx = self.select_voice_slot(ch as u8, pitch, is_live);
        let prev_env = if self.voices[target_idx].is_active() {
            self.voices[target_idx].env_level
        } else {
            0.0
        };
        let prev_phase = if self.voices[target_idx].is_active() {
            self.voices[target_idx].phase
        } else {
            0.0
        };

        let norm_vel = (f32::from(velocity.min(127)) / 127.0).clamp(0.0, 1.0);
        let velocity_gain = (0.08 + 0.24 * norm_vel * norm_vel).min(0.35);
        let freq_hz = midi_pitch_to_hz(pitch);

        self.voices[target_idx] = VoiceState {
            stage: EnvelopeStage::Attack,
            is_live,
            sustained: false,
            channel: ch as u8,
            pitch,
            velocity_gain,
            phase: prev_phase,
            base_phase_inc: (freq_hz / self.sample_rate).clamp(0.0, 0.48),
            env_level: prev_env,
            age,
        };
    }

    /// Releases matching active voices (or defers release if CC64 sustain is active on `channel`).
    pub fn note_off(&mut self, channel: u8, pitch: u8, is_live: bool) {
        let ch = (channel & 0x0F) as usize;
        let sustain_held = is_live && self.channel_sustain[ch];
        for voice in &mut self.voices {
            if voice.is_active()
                && voice.is_live == is_live
                && voice.channel == (ch as u8)
                && voice.pitch == pitch
                && !matches!(voice.stage, EnvelopeStage::Release)
            {
                if sustain_held {
                    voice.sustained = true;
                } else {
                    voice.stage = EnvelopeStage::Release;
                    voice.sustained = false;
                }
            }
        }
    }

    /// Processes MIDI Control Change messages (CC64 sustain, CC120/CC123 all-notes-off).
    pub fn control_change(&mut self, channel: u8, controller: u8, value: u8) {
        let ch = (channel & 0x0F) as usize;
        match controller {
            64 => {
                let active = value >= 64;
                let was_active = self.channel_sustain[ch];
                self.channel_sustain[ch] = active;
                if was_active && !active {
                    for voice in &mut self.voices {
                        if voice.is_active() && voice.channel == (ch as u8) && voice.sustained {
                            voice.sustained = false;
                            voice.stage = EnvelopeStage::Release;
                        }
                    }
                }
            }
            120 | 123 => {
                self.all_notes_off(Some(ch as u8));
            }
            _ => {}
        }
    }

    /// Applies 14-bit signed MIDI pitch bend (`+-2` semitone range: `2^((bend / 8192) * (2 / 12))`).
    pub fn set_pitch_bend(&mut self, channel: u8, bend: i16) {
        let ch = (channel & 0x0F) as usize;
        let clamped = f32::from(bend.clamp(-8192, 8191));
        let octaves = (clamped / 8192.0) * (2.0 / 12.0);
        self.channel_bend_ratio[ch] = 2.0_f32.powf(octaves);
    }

    /// Releases all voices on `channel` (or across all 16 channels when `None`) with click-free decay.
    pub fn all_notes_off(&mut self, channel: Option<u8>) {
        match channel {
            Some(raw_ch) => {
                let ch = (raw_ch & 0x0F) as usize;
                self.channel_sustain[ch] = false;
                for voice in &mut self.voices {
                    if voice.is_active() && voice.channel == (ch as u8) {
                        voice.sustained = false;
                        voice.stage = EnvelopeStage::Release;
                    }
                }
            }
            None => {
                self.channel_sustain = [false; MIDI_CHANNEL_COUNT];
                for voice in &mut self.voices {
                    if voice.is_active() {
                        voice.sustained = false;
                        voice.stage = EnvelopeStage::Release;
                    }
                }
            }
        }
    }

    /// Smoothly releases timeline-triggered voices (`is_live == false`) on loop wrap, stop, or seek.
    pub fn release_timeline_notes(&mut self) {
        for voice in &mut self.voices {
            if voice.is_active() && !voice.is_live {
                voice.sustained = false;
                voice.stage = EnvelopeStage::Release;
            }
        }
    }

    /// Hard-resets all voices to silence.
    pub fn reset_all_voices(&mut self) {
        self.voices = [VoiceState::IDLE; MAX_SYNTH_VOICES];
        self.channel_sustain = [false; MIDI_CHANNEL_COUNT];
        self.channel_bend_ratio = [1.0; MIDI_CHANNEL_COUNT];
    }

    /// Renders `frames` mono oscillator samples and accumulates stereo output with `(gain_l, gain_r)`.
    pub fn render_stereo_into(
        &mut self,
        out_l: &mut [f32],
        out_r: &mut [f32],
        gain_l: f32,
        gain_r: f32,
    ) {
        let frames = out_l.len().min(out_r.len());
        out_l[..frames].fill(0.0);
        out_r[..frames].fill(0.0);

        for voice in &mut self.voices {
            if !voice.is_active() {
                continue;
            }
            let bend_ratio = self.channel_bend_ratio[(voice.channel & 0x0F) as usize];
            let phase_inc = (voice.base_phase_inc * bend_ratio).clamp(0.0, 0.48);
            let allow_h2 = phase_inc * 2.0 < 0.48;
            let allow_h3 = phase_inc * 3.0 < 0.48;

            for i in 0..frames {
                match voice.stage {
                    EnvelopeStage::Idle => break,
                    EnvelopeStage::Attack => {
                        voice.env_level += self.attack_inc;
                        if voice.env_level >= 1.0 {
                            voice.env_level = 1.0;
                            voice.stage = EnvelopeStage::Decay;
                        }
                    }
                    EnvelopeStage::Decay => {
                        voice.env_level -= self.decay_dec;
                        if voice.env_level <= self.sustain_level {
                            voice.env_level = self.sustain_level;
                            voice.stage = if self.is_percussion {
                                EnvelopeStage::Idle
                            } else {
                                EnvelopeStage::Sustain
                            };
                        }
                    }
                    EnvelopeStage::Sustain => {}
                    EnvelopeStage::Release => {
                        voice.env_level -= self.release_dec;
                        if voice.env_level <= 0.0 {
                            voice.env_level = 0.0;
                            voice.stage = EnvelopeStage::Idle;
                            break;
                        }
                    }
                }

                let p = voice.phase;
                let mut osc = (TAU * p).sin() * 0.76;
                if allow_h2 {
                    osc += (2.0 * TAU * p).sin() * 0.17;
                }
                if allow_h3 {
                    osc += (3.0 * TAU * p).sin() * 0.07;
                }

                voice.phase += phase_inc;
                if voice.phase >= 1.0 {
                    voice.phase -= 1.0;
                }

                let sample = osc * voice.env_level * voice.velocity_gain;
                out_l[i] += sample * gain_l;
                out_r[i] += sample * gain_r;
            }
        }
    }

    fn select_voice_slot(&self, channel: u8, pitch: u8, is_live: bool) -> usize {
        for (idx, voice) in self.voices.iter().enumerate() {
            if voice.is_active()
                && voice.is_live == is_live
                && voice.channel == channel
                && voice.pitch == pitch
            {
                return idx;
            }
        }

        for (idx, voice) in self.voices.iter().enumerate() {
            if !voice.is_active() {
                return idx;
            }
        }

        let mut quietest_release: Option<(usize, f32)> = None;
        for (idx, voice) in self.voices.iter().enumerate() {
            if matches!(voice.stage, EnvelopeStage::Release) {
                match quietest_release {
                    Some((_, best_env)) if voice.env_level >= best_env => {}
                    _ => quietest_release = Some((idx, voice.env_level)),
                }
            }
        }
        if let Some((idx, _)) = quietest_release {
            return idx;
        }

        let mut oldest_idx = 0usize;
        let mut oldest_age = u64::MAX;
        for (idx, voice) in self.voices.iter().enumerate() {
            if voice.age < oldest_age {
                oldest_age = voice.age;
                oldest_idx = idx;
            }
        }
        oldest_idx
    }
}

#[inline]
#[must_use]
fn midi_pitch_to_hz(pitch: u8) -> f32 {
    let clamped = f32::from(pitch.min(127));
    440.0 * 2.0_f32.powf((clamped - 69.0) / 12.0)
}
