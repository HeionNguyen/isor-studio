//! Pre-allocated `CompiledGraph` and `AudioBlockArena` structures consumed by the RT callback.

use std::sync::Arc;
use crate::rt::dsp::{StereoZdfSvf, SvfResponse};
use crate::rt::fx::{RtFxProcessor, StripSidechainDucker};
use crate::rt::instruments::RtInstrument;
use isor_core::{TimeSignature, TrackId};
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

/// Pre-compiled real-time timeline audio clip referencing immutable `Arc` planar PCM buffers.
#[derive(Clone, Debug)]
pub struct CompiledAudioClip {
    pub left: Arc<[f32]>,
    pub right: Arc<[f32]>,
    pub source_sample_rate: u32,
    pub start_sample: u64,
    pub duration_frames: u64,
    pub source_offset_frames: u64,
    pub gain_linear: f32,
    pub fade_in_frames: u64,
    pub fade_out_frames: u64,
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

/// Pre-compiled per-track Core Rack instrument, FX chain, strip DSP, and timeline MIDI stream.
#[derive(Debug)]
pub struct CompiledTrack {
    pub track_id: TrackId,
    pub kind: TrackKind,
    pub is_percussion: bool,
    pub mute: bool,
    pub solo: bool,
    pub audible: bool,
    pub gain_l: f32,
    pub gain_r: f32,
    pub sidechain_source_index: Option<usize>,
    pub events: Box<[ScheduledMidiEvent]>,
    pub spans: Box<[CompiledNoteSpan]>,
    pub audio_clips: Box<[CompiledAudioClip]>,
    pub event_cursor: usize,
    pub instrument: RtInstrument,
    pub fx_chain: Box<[RtFxProcessor]>,
    pub strip_hpf: Option<(f32, StereoZdfSvf)>,
    pub strip_ducker: Option<StripSidechainDucker>,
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
    pub execution_order: Box<[usize]>,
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
    /// Updates sample rate across all track instruments, FX, strip filters, and timeline events (`0` allocs).
    pub fn set_sample_rate(&mut self, sample_rate: u32) {
        if self.sample_rate == sample_rate || sample_rate == 0 {
            return;
        }
        let prev_sr = self.sample_rate.max(1);
        self.sample_rate = sample_rate;

        if let Some((start, end)) = self.loop_range_samples {
            let new_start = rescale_sample_pos(start, prev_sr, sample_rate);
            let new_end = rescale_sample_pos(end, prev_sr, sample_rate);
            self.loop_range_samples = if new_end > new_start {
                Some((new_start, new_end))
            } else {
                None
            };
        }

        for track in &mut self.tracks {
            for ev in &mut track.events {
                ev.sample_pos = rescale_sample_pos(ev.sample_pos, prev_sr, sample_rate);
            }
            for sp in &mut track.spans {
                sp.start_sample = rescale_sample_pos(sp.start_sample, prev_sr, sample_rate);
                sp.end_sample = rescale_sample_pos(sp.end_sample, prev_sr, sample_rate)
                    .max(sp.start_sample.saturating_add(1));
            }
            for clip in &mut track.audio_clips {
                clip.start_sample = rescale_sample_pos(clip.start_sample, prev_sr, sample_rate);
                let new_dur =
                    rescale_sample_pos(clip.duration_frames, prev_sr, sample_rate).max(1);
                let new_fade_in =
                    rescale_sample_pos(clip.fade_in_frames, prev_sr, sample_rate).min(new_dur);
                let new_fade_out = rescale_sample_pos(clip.fade_out_frames, prev_sr, sample_rate)
                    .min(new_dur.saturating_sub(new_fade_in));
                clip.duration_frames = new_dur;
                clip.fade_in_frames = new_fade_in;
                clip.fade_out_frames = new_fade_out;
            }
            track.instrument.set_sample_rate(sample_rate);
            for fx in &mut track.fx_chain {
                fx.set_sample_rate(sample_rate);
            }
            if let Some((hz, ref mut hpf)) = track.strip_hpf {
                hpf.set_coeffs(
                    SvfResponse::HighPass,
                    sample_rate as f32,
                    hz,
                    0.707_106_77,
                    0.0,
                );
            }
            if let Some(ref mut ducker) = track.strip_ducker {
                ducker.set_sample_rate(sample_rate);
            }
        }
        self.last_rendered_playhead = None;
    }

    /// Copies live held MIDI notes from a previous graph slot during hot-swap when `TrackId` and instrument match.
    pub fn preserve_live_state_from(&mut self, prev: &Self) {
        for dst_track in &mut self.tracks {
            if dst_track.kind != TrackKind::Midi {
                continue;
            }
            for src_track in &prev.tracks {
                if src_track.kind == TrackKind::Midi
                    && src_track.track_id.as_str() == dst_track.track_id.as_str()
                {
                    dst_track
                        .instrument
                        .copy_live_state_from(&src_track.instrument);
                    break;
                }
            }
        }
    }

    /// Synchronizes timeline event cursors (and spanning sustained notes) to `playhead` without allocation.
    pub fn sync_to_playhead(&mut self, playhead: u64, is_playing: bool, trigger_spanning: bool) {
        for track in &mut self.tracks {
            track.instrument.release_timeline_notes();
            track.event_cursor = track
                .events
                .partition_point(|ev| ev.sample_pos < playhead);
            if is_playing && trigger_spanning && track.kind == TrackKind::Midi {
                for span in &track.spans {
                    if span.start_sample < playhead && playhead < span.end_sample {
                        track
                            .instrument
                            .note_on(0, span.pitch, span.velocity, false);
                    }
                }
            }
        }
        self.last_rendered_playhead = Some(playhead);
    }

    /// Releases all timeline-triggered voices across every track (loop wrap, stop, seek).
    pub fn release_timeline_notes(&mut self) {
        for track in &mut self.tracks {
            track.instrument.release_timeline_notes();
        }
        self.last_rendered_playhead = None;
    }

    /// Releases all live and timeline voices across every track (`AllNotesOff`).
    pub fn all_notes_off(&mut self) {
        for track in &mut self.tracks {
            track.instrument.all_notes_off(None);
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
                    track.instrument.handle_live_midi(event.message);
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
            track.instrument.handle_live_midi(event.message);
            return true;
        }
        false
    }

    /// Total active voices across all tracks in this graph.
    #[must_use]
    pub fn active_voice_count(&self) -> usize {
        let mut total = 0usize;
        for track in &self.tracks {
            total += track.instrument.active_voice_count();
        }
        total
    }

    /// Returns the rendered post-fader stereo scratch slice for `track_idx` over `0..frames`.
    #[must_use]
    pub fn track_buffer(&self, track_idx: usize, frames: usize) -> Option<(&[f32], &[f32])> {
        let n = frames.min(MAX_BLOCK_FRAMES);
        if track_idx >= self.tracks.len() {
            return None;
        }
        let start = track_idx.checked_mul(MAX_BLOCK_FRAMES)?;
        let end = start.checked_add(n)?;
        let left = self.arena.track_left.get(start..end)?;
        let right = self.arena.track_right.get(start..end)?;
        Some((left, right))
    }

    /// Renders `frames` (`<= MAX_BLOCK_FRAMES`) at `[block_start, block_start + frames)` into `self.arena.mix_*`
    /// in topological sidechain order while indexing `self.arena.track_meters` by original session track index.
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

        let track_count = self.tracks.len();
        for order_pos in 0..self.execution_order.len() {
            let track_idx = self.execution_order[order_pos];
            if track_idx >= track_count {
                continue;
            }

            let track = &mut self.tracks[track_idx];
            let sc_src = track
                .sidechain_source_index
                .filter(|&idx| idx < track_count && idx != track_idx);

            let (track_l, key_l) =
                borrow_track_and_key_slices(&mut self.arena.track_left, track_idx, sc_src, n);
            let (track_r, key_r) =
                borrow_track_and_key_slices(&mut self.arena.track_right, track_idx, sc_src, n);

            match track.kind {
                TrackKind::Audio => {
                    track_l.fill(0.0);
                    track_r.fill(0.0);
                    if is_playing {
                        mix_compiled_audio_clips(
                            &track.audio_clips,
                            block_start,
                            n,
                            self.sample_rate,
                            track_l,
                            track_r,
                        );
                    }
                }
                TrackKind::Bus => {
                    track_l.fill(0.0);
                    track_r.fill(0.0);
                }
                TrackKind::Midi => {
                    if !is_playing {
                        track.instrument.render_stereo_into(track_l, track_r);
                    } else {
                        let mut local_frame = 0usize;
                        while local_frame < n {
                            let cur_sample = block_start.saturating_add(local_frame as u64);
                            while let Some(ev) = track.events.get(track.event_cursor) {
                                if ev.sample_pos <= cur_sample {
                                    match ev.kind {
                                        ScheduledNoteKind::NoteOn => {
                                            track
                                                .instrument
                                                .note_on(0, ev.pitch, ev.velocity, false);
                                        }
                                        ScheduledNoteKind::NoteOff => {
                                            track.instrument.note_off(0, ev.pitch, false);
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
                            track.instrument.render_stereo_into(
                                &mut track_l[local_frame..seg_end],
                                &mut track_r[local_frame..seg_end],
                            );
                            local_frame = seg_end;
                        }
                    }
                }
            }

            // Enabled FX Chain [0..k] (`SidechainComp` taps `ext_key` when `sidechain.is_some()` & `use_sidechain >= 0.5`)
            let ext_key = match (key_l, key_r) {
                (Some(kl), Some(kr)) => Some((kl, kr)),
                _ => None,
            };
            for fx in &mut track.fx_chain {
                fx.process_stereo(track_l, track_r, ext_key);
            }

            // Strip High-Pass Filter (`track.hpf_hz`)
            if let Some((_, ref mut hpf)) = track.strip_hpf {
                hpf.process_slices(track_l, track_r);
            }

            // Strip Sidechain Ducker (when `track.sidechain.is_some()` and not consumed by `SidechainComp`)
            if let Some(ref mut ducker) = track.strip_ducker
                && let Some((kl, kr)) = ext_key
            {
                ducker.process_stereo(track_l, track_r, kl, kr);
            }

            // Strip Gain & Constant-Power Pan
            let gain_l = if track.audible { track.gain_l } else { 0.0 };
            let gain_r = if track.audible { track.gain_r } else { 0.0 };
            for i in 0..n {
                track_l[i] = sanitize_sample(track_l[i] * gain_l);
                track_r[i] = sanitize_sample(track_r[i] * gain_r);
            }

            // Write meter to ORIGINAL session track index (`0..snapshot.tracks.len()`)
            self.arena.track_meters[track_idx] = compute_stereo_peak_rms(track_l, track_r);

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

#[inline]
#[must_use]
fn rescale_sample_pos(pos: u64, from_sr: u32, to_sr: u32) -> u64 {
    if from_sr == to_sr || from_sr == 0 {
        pos
    } else {
        let scaled = (u128::from(pos) * u128::from(to_sr)) / u128::from(from_sr);
        u64::try_from(scaled).unwrap_or(u64::MAX)
    }
}

fn mix_compiled_audio_clips(
    clips: &[CompiledAudioClip],
    block_start: u64,
    frames: usize,
    graph_sample_rate: u32,
    out_l: &mut [f32],
    out_r: &mut [f32],
) {
    let block_end = block_start.saturating_add(frames as u64);
    let graph_sr = graph_sample_rate.max(1);
    for clip in clips {
        let clip_len = clip.left.len().min(clip.right.len());
        if clip_len == 0 || clip.duration_frames == 0 || clip.gain_linear == 0.0 {
            continue;
        }
        let clip_start = clip.start_sample;
        let clip_end = clip_start.saturating_add(clip.duration_frames);
        let overlap_start = block_start.max(clip_start);
        let overlap_end = block_end.min(clip_end);
        if overlap_start >= overlap_end {
            continue;
        }

        let exact_rate = clip.source_sample_rate == graph_sr;
        let ratio = f64::from(clip.source_sample_rate.max(1)) / f64::from(graph_sr);
        let clip_len_u64 = clip_len as u64;
        let fade_out_start = clip.duration_frames.saturating_sub(clip.fade_out_frames);

        let mut pos = overlap_start;
        while pos < overlap_end {
            let rel = pos - clip_start;
            let local_i = (pos - block_start) as usize;

            let (raw_l, raw_r) = if exact_rate {
                let src_idx = clip.source_offset_frames.saturating_add(rel);
                if src_idx < clip_len_u64 {
                    let idx = src_idx as usize;
                    (clip.left[idx], clip.right[idx])
                } else {
                    (0.0, 0.0)
                }
            } else {
                let src_pos = (clip.source_offset_frames as f64) + (rel as f64) * ratio;
                (
                    sample_linear_zero_padded(&clip.left[..clip_len], src_pos),
                    sample_linear_zero_padded(&clip.right[..clip_len], src_pos),
                )
            };

            let mut env = clip.gain_linear;
            if clip.fade_in_frames > 0 && rel < clip.fade_in_frames {
                env *= (rel as f32) / (clip.fade_in_frames as f32);
            }
            if clip.fade_out_frames > 0 && rel >= fade_out_start {
                let rem = clip.duration_frames.saturating_sub(1).saturating_sub(rel);
                env *= (rem as f32) / (clip.fade_out_frames as f32);
            }

            out_l[local_i] = sanitize_sample(out_l[local_i] + sanitize_sample(raw_l) * env);
            out_r[local_i] = sanitize_sample(out_r[local_i] + sanitize_sample(raw_r) * env);
            pos += 1;
        }
    }
}

#[inline]
#[must_use]
fn sample_linear_zero_padded(buf: &[f32], pos: f64) -> f32 {
    if buf.is_empty() || !pos.is_finite() || pos < 0.0 {
        return 0.0;
    }
    let idx0 = pos.floor() as usize;
    if idx0 >= buf.len() {
        return 0.0;
    }
    let frac = (pos - (idx0 as f64)) as f32;
    let s0 = sanitize_sample(buf[idx0]);
    let s1 = if idx0 + 1 < buf.len() {
        sanitize_sample(buf[idx0 + 1])
    } else {
        0.0
    };
    s0 + (s1 - s0) * frac
}

#[inline]
fn borrow_track_and_key_slices(
    arena_buf: &mut [f32],
    dst_idx: usize,
    src_idx: Option<usize>,
    frames: usize,
) -> (&mut [f32], Option<&[f32]>) {
    let dst_start = dst_idx * MAX_BLOCK_FRAMES;
    match src_idx {
        Some(s_idx) if s_idx != dst_idx => {
            let src_start = s_idx * MAX_BLOCK_FRAMES;
            if s_idx < dst_idx {
                let (left_half, right_half) = arena_buf.split_at_mut(dst_start);
                let key = &left_half[src_start..src_start + frames];
                let dst = &mut right_half[..frames];
                (dst, Some(key))
            } else {
                let (left_half, right_half) = arena_buf.split_at_mut(src_start);
                let dst = &mut left_half[dst_start..dst_start + frames];
                let key = &right_half[..frames];
                (dst, Some(key))
            }
        }
        _ => (&mut arena_buf[dst_start..dst_start + frames], None),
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
