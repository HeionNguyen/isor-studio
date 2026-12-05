//! Pre-allocated `CompiledGraph` and `AudioBlockArena` structures consumed by the RT callback.

use crate::rt::synth::PolySynth;
use isor_core::TimeSignature;
use isor_protocol::{AbSlot, RtMidiEvent, StereoPeakRms, TrackKind};

/// Maximum frames rendered per inner RT sub-block (`<= 4096` frames, zero runtime heap allocation).
pub const MAX_BLOCK_FRAMES: usize = 4096;

/// Ordering discriminator ensuring `NoteOff` executes prior to `NoteOn` at identical sample positions.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ScheduledNoteKind {
    NoteOff = 0,
    NoteOn = 1,
}

/// Pre-sorted sample-accurate timeline MIDI note event inside a [`CompiledTrack`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ScheduledMidiEvent {
    pub sample_pos: u64,
    pub kind: ScheduledNoteKind,
    pub pitch: u8,
    pub velocity: u8,
}

/// Pre-compiled half-open sample span `[start_sample, end_sample)` for mid-note seek / A-B sync.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct CompiledNoteSpan {
    pub start_sample: u64,
    pub end_sample: u64,
    pub pitch: u8,
    pub velocity: u8,
}

/// Pre-allocated scratch buffers owned by [`CompiledGraph`] and retired off-RT via `isor-rt-gc`.
#[derive(Debug)]
pub struct AudioBlockArena {
    pub track_left: Box<[f32]>,
    pub track_right: Box<[f32]>,
    pub mix_left: Box<[f32]>,
    pub mix_right: Box<[f32]>,
    pub track_meters: Box<[StereoPeakRms]>,
}

impl AudioBlockArena {
    /// Pre-allocates contiguous stereo scratch buffers for `track_count` strips on the control plane.
    #[must_use]
    pub fn new(track_count: usize) -> Self {
        let total_track_samples = track_count.saturating_mul(MAX_BLOCK_FRAMES);
        Self {
            track_left: vec![0.0_f32; total_track_samples].into_boxed_slice(),
            track_right: vec![0.0_f32; total_track_samples].into_boxed_slice(),
            mix_left: vec![0.0_f32; MAX_BLOCK_FRAMES].into_boxed_slice(),
            mix_right: vec![0.0_f32; MAX_BLOCK_FRAMES].into_boxed_slice(),
            track_meters: vec![StereoPeakRms::SILENCE; track_count].into_boxed_slice(),
        }
    }
}

/// Pre-compiled per-track DSP strip, timeline MIDI event stream, and polyphonic voice pool.
#[derive(Debug)]
pub struct CompiledTrack {
    pub kind: TrackKind,
    pub is_percussion: bool,
    pub mute: bool,
    pub solo: bool,
    pub audible: bool,
    pub gain_l: f32,
    pub gain_r: f32,
    pub events: Box<[ScheduledMidiEvent]>,
    pub spans: Box<[CompiledNoteSpan]>,
    pub event_cursor: usize,
    pub synth: PolySynth,
}

/// Self-contained real-time audio graph compiled on the control plane and swapped lock-free.
#[derive(Debug)]
pub struct CompiledGraph {
    pub sample_rate: u32,
    pub ppq: u32,
    pub bpm: f64,
    pub time_signature: TimeSignature,
    pub loop_range_samples: Option<(u64, u64)>,
    pub any_solo: bool,
    pub default_midi_track_index: Option<usize>,
    pub master_gain_linear: f32,
    pub master_limiter_ceiling_linear: f32,
    pub tracks: Box<[CompiledTrack]>,
    pub arena: AudioBlockArena,
    pub last_rendered_playhead: Option<u64>,
}

/// Control -> RT atomic graph bundle carrying `OriginalA`, optional `PreviewB`, and active `AbSlot`.
#[derive(Debug)]
pub struct GraphUpdate {
    pub slot_a: Box<CompiledGraph>,
    pub slot_b: Option<Box<CompiledGraph>>,
    pub active_slot: AbSlot,
}

impl CompiledGraph {
    /// Updates sample rate across all track synths if hardware stream rate differs from compile rate.
    pub fn set_sample_rate(&mut self, sample_rate: u32) {
        if self.sample_rate == sample_rate || sample_rate == 0 {
            return;
        }
        self.sample_rate = sample_rate;
        for track in &mut self.tracks {
            track.synth.set_sample_rate(sample_rate);
        }
    }

    /// Copies live held MIDI notes from a previous graph slot during hot-swap.
    pub fn preserve_live_state_from(&mut self, prev: &Self) {
        let shared = self.tracks.len().min(prev.tracks.len());
        for idx in 0..shared {
            if self.tracks[idx].kind == TrackKind::Midi && prev.tracks[idx].kind == TrackKind::Midi
            {
                self.tracks[idx]
                    .synth
                    .copy_live_state_from(&prev.tracks[idx].synth);
            }
        }
    }

    /// Synchronizes timeline event cursors (and spanning sustained notes) to `playhead` without allocation.
    pub fn sync_to_playhead(&mut self, playhead: u64, is_playing: bool, trigger_spanning: bool) {
        for track in &mut self.tracks {
            track.synth.release_timeline_notes();
            track.event_cursor = track
                .events
                .partition_point(|ev| ev.sample_pos < playhead);
            if is_playing && trigger_spanning && track.kind == TrackKind::Midi {
                for span in &track.spans {
                    if span.start_sample < playhead && playhead < span.end_sample {
                        track.synth.note_on(0, span.pitch, span.velocity, false);
                    }
                }
            }
        }
        self.last_rendered_playhead = Some(playhead);
    }

    /// Releases all timeline-triggered voices across every track (loop wrap, stop, seek).
    pub fn release_timeline_notes(&mut self) {
        for track in &mut self.tracks {
            track.synth.release_timeline_notes();
        }
        self.last_rendered_playhead = None;
    }

    /// Releases all live and timeline voices across every track (`AllNotesOff`).
    pub fn all_notes_off(&mut self) {
        for track in &mut self.tracks {
            track.synth.all_notes_off(None);
        }
    }

    /// Routes an incoming real-time MIDI event to `target_track_index` or the default MIDI track.
    pub fn apply_live_midi(&mut self, event: RtMidiEvent) -> bool {
        if matches!(
            event.message,
            isor_protocol::LiveMidiMessage::AllNotesOff { .. }
        ) && event.target_track_index.is_none()
        {
            for track in &mut self.tracks {
                if track.kind == TrackKind::Midi {
                    track.synth.handle_live_midi(event.message);
                }
            }
            return self.default_midi_track_index.is_some();
        }

        let resolved_idx = match event.target_track_index {
            Some(idx) => Some(idx as usize),
            None => self.default_midi_track_index,
        };

        if let Some(idx) = resolved_idx
            && let Some(track) = self.tracks.get_mut(idx)
            && track.kind == TrackKind::Midi
        {
            track.synth.handle_live_midi(event.message);
            return true;
        }
        false
    }

    /// Total active voices across all tracks in this graph.
    #[must_use]
    pub fn active_voice_count(&self) -> usize {
        let mut total = 0usize;
        for track in &self.tracks {
            total += track.synth.active_voice_count();
        }
        total
    }

    /// Renders `frames` (`<= MAX_BLOCK_FRAMES`) at `[block_start, block_start + frames)` into `self.arena.mix_*`.
    pub fn render_subblock(&mut self, block_start: u64, frames: usize, is_playing: bool) {
        let n = frames.min(MAX_BLOCK_FRAMES);
        if n == 0 {
            return;
        }

        if self.last_rendered_playhead != Some(block_start) {
            self.sync_to_playhead(block_start, is_playing, true);
        }

        let block_end = block_start.saturating_add(n as u64);
        self.arena.mix_left[..n].fill(0.0);
        self.arena.mix_right[..n].fill(0.0);

        for (track_idx, track) in self.tracks.iter_mut().enumerate() {
            let slice_start = track_idx * MAX_BLOCK_FRAMES;
            let slice_end = slice_start + n;
            let track_l = &mut self.arena.track_left[slice_start..slice_end];
            let track_r = &mut self.arena.track_right[slice_start..slice_end];

            if track.kind != TrackKind::Midi {
                track_l.fill(0.0);
                track_r.fill(0.0);
                self.arena.track_meters[track_idx] = StereoPeakRms::SILENCE;
                continue;
            }

            let gain_l = if track.audible { track.gain_l } else { 0.0 };
            let gain_r = if track.audible { track.gain_r } else { 0.0 };

            if !is_playing {
                track.synth.render_stereo_into(track_l, track_r, gain_l, gain_r);
            } else {
                let mut local_frame = 0usize;
                while local_frame < n {
                    let cur_sample = block_start.saturating_add(local_frame as u64);
                    while let Some(ev) = track.events.get(track.event_cursor) {
                        if ev.sample_pos <= cur_sample {
                            match ev.kind {
                                ScheduledNoteKind::NoteOn => {
                                    track.synth.note_on(0, ev.pitch, ev.velocity, false);
                                }
                                ScheduledNoteKind::NoteOff => {
                                    track.synth.note_off(0, ev.pitch, false);
                                }
                            }
                            track.event_cursor += 1;
                        } else {
                            break;
                        }
                    }

                    let next_frame = match track.events.get(track.event_cursor) {
                        Some(next_ev) if next_ev.sample_pos < block_end => {
                            (next_ev.sample_pos - block_start) as usize
                        }
                        _ => n,
                    };
                    let seg_end = next_frame.max(local_frame + 1).min(n);
                    track.synth.render_stereo_into(
                        &mut track_l[local_frame..seg_end],
                        &mut track_r[local_frame..seg_end],
                        gain_l,
                        gain_r,
                    );
                    local_frame = seg_end;
                }
            }

            let meter = compute_stereo_peak_rms(track_l, track_r);
            self.arena.track_meters[track_idx] = meter;

            if track.audible {
                for i in 0..n {
                    self.arena.mix_left[i] += track_l[i];
                    self.arena.mix_right[i] += track_r[i];
                }
            }
        }

        let master_gain = self.master_gain_linear;
        let ceiling = self.master_limiter_ceiling_linear.max(0.0);
        for i in 0..n {
            let l = sanitize_sample(self.arena.mix_left[i] * master_gain).clamp(-ceiling, ceiling);
            let r = sanitize_sample(self.arena.mix_right[i] * master_gain).clamp(-ceiling, ceiling);
            self.arena.mix_left[i] = l;
            self.arena.mix_right[i] = r;
        }

        if is_playing {
            self.last_rendered_playhead = Some(block_end);
        } else {
            self.last_rendered_playhead = Some(block_start);
        }
    }
}

/// Computes finite `StereoPeakRms` across equal-length stereo sub-blocks.
#[must_use]
pub fn compute_stereo_peak_rms(left: &[f32], right: &[f32]) -> StereoPeakRms {
    let n = left.len().min(right.len());
    if n == 0 {
        return StereoPeakRms::SILENCE;
    }
    let mut peak_l = 0.0_f32;
    let mut peak_r = 0.0_f32;
    let mut sum_sq_l = 0.0_f32;
    let mut sum_sq_r = 0.0_f32;

    for i in 0..n {
        let l = sanitize_sample(left[i]);
        let r = sanitize_sample(right[i]);
        let abs_l = l.abs();
        let abs_r = r.abs();
        if abs_l > peak_l {
            peak_l = abs_l;
        }
        if abs_r > peak_r {
            peak_r = abs_r;
        }
        sum_sq_l += l * l;
        sum_sq_r += r * r;
    }

    let inv_n = 1.0 / (n as f32);
    StereoPeakRms {
        peak_l: sanitize_sample(peak_l),
        peak_r: sanitize_sample(peak_r),
        rms_l: sanitize_sample((sum_sq_l * inv_n).sqrt()),
        rms_r: sanitize_sample((sum_sq_r * inv_n).sqrt()),
    }
}

#[inline]
#[must_use]
pub fn sanitize_sample(sample: f32) -> f32 {
    if sample.is_finite() { sample } else { 0.0 }
}
