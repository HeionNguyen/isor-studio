//! Wait-free real-time audio processor driving transport, graph swaps, live MIDI, and telemetry.

use crate::graph::{
    CompiledGraph, GraphUpdate, MAX_BLOCK_FRAMES, compute_stereo_peak_rms, sanitize_sample,
};
use crate::rt::crossfade::AbCrossfader;
use crate::rt::dsp::sanitize_rt;
use crate::rt::synth::PolySynth;
use isor_protocol::{
    AbSlot, AtomicTelemetryBank, MAX_TELEMETRY_TRACKS, RtMidiEvent, StereoPeakRms,
};
use rtrb::{Consumer, Producer, PushError};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Anti-click linear fade-out window applied when stopping an active one-shot sample audition (`64` samples).
pub const AUDITION_STOP_FADE_FRAMES: usize = 64;

/// Lock-free one-shot sample audition commands delivered from the control plane to [`RtProcessor`].
#[derive(Clone, Debug)]
pub enum AuditionCommand {
    /// Starts one-shot stereo playback of immutable resampled PCM slices at `gain_linear`,
    /// preempting and retiring any currently active audition buffer off-RT.
    Trigger {
        left: Arc<[f32]>,
        right: Arc<[f32]>,
        gain_linear: f32,
    },
    /// Smoothly fades out and retires any currently active audition buffer without clicks.
    Stop,
}

/// Retired audition PCM handles sent from [`RtProcessor`] to [`crate::GarbageCollector`] so
/// `Arc<[f32]>` deallocation never runs on the real-time audio callback thread.
#[derive(Debug)]
pub struct RetiredAuditionBuffer {
    pub left: Arc<[f32]>,
    pub right: Arc<[f32]>,
}

struct ActiveAudition {
    left: Arc<[f32]>,
    right: Arc<[f32]>,
    gain_linear: f32,
    cursor: usize,
    frame_len: usize,
    stopping: bool,
    fade_remaining: usize,
    fade_total: usize,
    finished: bool,
}

/// Control-plane transport and A/B commands delivered lock-free to [`RtProcessor`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum RtCommand {
    /// Updates playback transport state, optional playhead seek, active loop bounds, and epoch.
    UpdateTransport {
        is_playing: bool,
        seek: Option<u64>,
        loop_samples: Option<(u64, u64)>,
        epoch: u64,
    },
    /// Switches active `OriginalA <-> PreviewB` crossfade target without stopping transport.
    SetAbSlot(AbSlot),
    /// Immediately releases all active voices across resident graphs and live monitor.
    AllNotesOff,
}

/// Real-time audio callback state machine (`0` allocations, `0` deallocations, `0` locks).
pub struct RtProcessor {
    cmd_rx: Consumer<RtCommand>,
    graph_rx: Consumer<GraphUpdate>,
    garbage_tx: Producer<Box<CompiledGraph>>,
    ui_midi_rx: Consumer<RtMidiEvent>,
    hw_midi_rxs: Box<[Consumer<RtMidiEvent>]>,
    audition_rx: Consumer<AuditionCommand>,
    audition_garbage_tx: Producer<RetiredAuditionBuffer>,
    active_audition: Option<ActiveAudition>,
    crossfader: AbCrossfader,
    monitor_synth: PolySynth,
    mix_left: Box<[f32]>,
    mix_right: Box<[f32]>,
    monitor_left: Box<[f32]>,
    monitor_right: Box<[f32]>,
    telemetry: Arc<AtomicTelemetryBank>,
    transport_epoch: Arc<AtomicU64>,
    rt_publish_seq: Arc<AtomicU64>,
    applied_transport_epoch: u64,
    sample_rate: u32,
    playhead_samples: u64,
    is_playing: bool,
    loop_override: Option<Option<(u64, u64)>>,
    prev_published_tracks: usize,
}

impl RtProcessor {
    /// Constructs a pre-allocated [`RtProcessor`] on the control plane prior to stream start.
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub fn new(
        sample_rate: u32,
        cmd_rx: Consumer<RtCommand>,
        graph_rx: Consumer<GraphUpdate>,
        garbage_tx: Producer<Box<CompiledGraph>>,
        ui_midi_rx: Consumer<RtMidiEvent>,
        hw_midi_rxs: Box<[Consumer<RtMidiEvent>]>,
        audition_rx: Consumer<AuditionCommand>,
        audition_garbage_tx: Producer<RetiredAuditionBuffer>,
        mix_left: Box<[f32]>,
        mix_right: Box<[f32]>,
        monitor_left: Box<[f32]>,
        monitor_right: Box<[f32]>,
        telemetry: Arc<AtomicTelemetryBank>,
        transport_epoch: Arc<AtomicU64>,
        rt_publish_seq: Arc<AtomicU64>,
    ) -> Self {
        let sr = sample_rate.max(1);
        telemetry.set_sample_rate(sr);
        Self {
            cmd_rx,
            graph_rx,
            garbage_tx,
            ui_midi_rx,
            hw_midi_rxs,
            audition_rx,
            audition_garbage_tx,
            active_audition: None,
            crossfader: AbCrossfader::new(),
            monitor_synth: PolySynth::new(sr, false),
            mix_left,
            mix_right,
            monitor_left,
            monitor_right,
            telemetry,
            transport_epoch,
            rt_publish_seq,
            applied_transport_epoch: 0,
            sample_rate: sr,
            playhead_samples: 0,
            is_playing: false,
            loop_override: None,
            prev_published_tracks: 0,
        }
    }

    /// Updates hardware stream sample rate across resident synths and atomic telemetry.
    pub fn set_sample_rate(&mut self, sample_rate: u32) {
        let sr = sample_rate.max(1);
        if self.sample_rate == sr {
            return;
        }
        self.sample_rate = sr;
        self.monitor_synth.set_sample_rate(sr);
        self.crossfader.set_sample_rate(sr);
        self.telemetry.set_sample_rate(sr);
    }

    /// Current sample-accurate playhead counter.
    #[inline]
    #[must_use]
    pub const fn playhead_samples(&self) -> u64 {
        self.playhead_samples
    }

    /// Whether real-time playback is currently advancing.
    #[inline]
    #[must_use]
    pub const fn is_playing(&self) -> bool {
        self.is_playing
    }

    /// Current continuous A/B crossfade phase (`0.0 == OriginalA`, `1.0 == PreviewB`).
    #[inline]
    #[must_use]
    pub const fn crossfade_phase(&self) -> f32 {
        self.crossfader.phase()
    }

    /// Returns `true` when an uncompleted one-shot sample audition buffer is currently sounding.
    #[inline]
    #[must_use]
    pub const fn is_audition_active(&self) -> bool {
        match self.active_audition {
            Some(ref aud) => !aud.finished,
            None => false,
        }
    }

    /// Processes an arbitrary-length interleaved `f32` audio callback buffer with zero allocation.
    pub fn process_interleaved_f32(&mut self, output: &mut [f32], channels: usize) {
        self.drain_commands();
        self.drain_graph_updates();
        self.drain_midi_events();
        self.drain_audition_commands();

        if channels == 0 || output.is_empty() {
            self.publish_transport_telemetry();
            return;
        }

        let total_frames = output.len() / channels;
        if total_frames == 0 {
            output.fill(0.0);
            self.publish_transport_telemetry();
            return;
        }

        let mut peak_l = 0.0_f32;
        let mut peak_r = 0.0_f32;
        let mut sum_sq_l = 0.0_f32;
        let mut sum_sq_r = 0.0_f32;

        let mut frame_offset = 0usize;
        while frame_offset < total_frames {
            let remaining = total_frames - frame_offset;
            let mut chunk_frames = remaining.min(MAX_BLOCK_FRAMES);

            if self.is_playing
                && let Some((loop_start, loop_end)) = self.effective_loop_samples()
                && loop_end > loop_start
            {
                if self.playhead_samples >= loop_end {
                    self.playhead_samples = loop_start;
                    self.crossfader.on_transport_discontinuity();
                }
                let until_wrap = loop_end - self.playhead_samples;
                if (chunk_frames as u64) > until_wrap {
                    chunk_frames = until_wrap as usize;
                }
            }

            let block_start = self.playhead_samples;
            self.crossfader.render_subblock(
                block_start,
                chunk_frames,
                self.is_playing,
                &mut self.mix_left[..chunk_frames],
                &mut self.mix_right[..chunk_frames],
            );

            if self.monitor_synth.active_voice_count() > 0 {
                self.monitor_synth.render_stereo_into(
                    &mut self.monitor_left[..chunk_frames],
                    &mut self.monitor_right[..chunk_frames],
                    0.707_106_77,
                    0.707_106_77,
                );
                for i in 0..chunk_frames {
                    self.mix_left[i] =
                        sanitize_sample(self.mix_left[i] + self.monitor_left[i]).clamp(-1.0, 1.0);
                    self.mix_right[i] =
                        sanitize_sample(self.mix_right[i] + self.monitor_right[i]).clamp(-1.0, 1.0);
                }
            }

            if self.render_audition_subblock(chunk_frames) {
                for i in 0..chunk_frames {
                    self.mix_left[i] =
                        sanitize_rt(self.mix_left[i] + self.monitor_left[i]).clamp(-1.0, 1.0);
                    self.mix_right[i] =
                        sanitize_rt(self.mix_right[i] + self.monitor_right[i]).clamp(-1.0, 1.0);
                }
            }

            for i in 0..chunk_frames {
                let l = sanitize_sample(self.mix_left[i]);
                let r = sanitize_sample(self.mix_right[i]);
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

                let base = (frame_offset + i) * channels;
                if channels == 1 {
                    output[base] = 0.5 * (l + r);
                } else {
                    output[base] = l;
                    output[base + 1] = r;
                    if channels > 2 {
                        output[(base + 2)..(base + channels)].fill(0.0);
                    }
                }
            }

            if self.is_playing {
                self.playhead_samples = self.playhead_samples.saturating_add(chunk_frames as u64);
                if let Some((loop_start, loop_end)) = self.effective_loop_samples()
                    && loop_end > loop_start
                    && self.playhead_samples >= loop_end
                {
                    self.playhead_samples = loop_start;
                    self.crossfader.on_transport_discontinuity();
                }
            }

            frame_offset += chunk_frames;
        }

        // Zero any trailing partial sample remainder cleanly.
        let written_samples = total_frames * channels;
        if written_samples < output.len() {
            output[written_samples..].fill(0.0);
        }

        let inv_total = 1.0 / (total_frames as f32);
        let master_meter = if total_frames <= MAX_BLOCK_FRAMES {
            compute_stereo_peak_rms(
                &self.mix_left[..total_frames],
                &self.mix_right[..total_frames],
            )
        } else {
            StereoPeakRms {
                peak_l: sanitize_sample(peak_l),
                peak_r: sanitize_sample(peak_r),
                rms_l: sanitize_sample((sum_sq_l * inv_total).sqrt()),
                rms_r: sanitize_sample((sum_sq_r * inv_total).sqrt()),
            }
        };

        self.publish_meters(master_meter);
        self.publish_transport_telemetry();
    }

    fn drain_commands(&mut self) {
        while let Ok(cmd) = self.cmd_rx.pop() {
            match cmd {
                RtCommand::UpdateTransport {
                    is_playing,
                    seek,
                    loop_samples,
                    epoch,
                } => {
                    let was_playing = self.is_playing;
                    self.is_playing = is_playing;
                    self.loop_override = Some(loop_samples);
                    self.applied_transport_epoch = epoch;

                    if let Some(target_pos) = seek {
                        self.playhead_samples = target_pos;
                        self.crossfader.on_transport_discontinuity();
                    } else if was_playing != is_playing {
                        self.crossfader.on_transport_discontinuity();
                    }
                }
                RtCommand::SetAbSlot(slot) => {
                    self.crossfader.set_requested_slot(slot);
                }
                RtCommand::AllNotesOff => {
                    self.crossfader.all_notes_off();
                    self.monitor_synth.all_notes_off(None);
                }
            }
        }
    }

    fn drain_graph_updates(&mut self) {
        while self.graph_rx.peek().is_ok() {
            let max_retirements = usize::from(self.crossfader.has_slot_a())
                + usize::from(self.crossfader.has_slot_b());
            if self.garbage_tx.slots() < max_retirements {
                break;
            }

            let Ok(update) = self.graph_rx.pop() else {
                break;
            };
            // Graph sync includes authoritative loop bounds compiled from the snapshot.
            self.loop_override = None;

            let (old_a, old_b) = self.crossfader.swap_graphs(
                update.slot_a,
                update.slot_b,
                update.active_slot,
                self.sample_rate,
            );

            if let Some(retired_a) = old_a {
                self.retire_graph(retired_a);
            }
            if let Some(retired_b) = old_b {
                self.retire_graph(retired_b);
            }
        }
    }

    fn retire_graph(&mut self, graph: Box<CompiledGraph>) {
        if let Err(PushError::Full(overflow)) = self.garbage_tx.push(graph) {
            // Unreachable because `self.garbage_tx.slots() >= max_retirements` is checked prior to pop;
            // leak rather than deallocating on the real-time audio callback thread.
            core::mem::forget(overflow);
        }
    }

    fn drain_midi_events(&mut self) {
        while let Ok(event) = self.ui_midi_rx.pop() {
            self.dispatch_midi_event(event);
        }
        for idx in 0..self.hw_midi_rxs.len() {
            while let Ok(event) = self.hw_midi_rxs[idx].pop() {
                self.dispatch_midi_event(event);
            }
        }
    }

    fn dispatch_midi_event(&mut self, event: RtMidiEvent) {
        let handled = self.crossfader.apply_live_midi(event);
        if matches!(
            event.message,
            isor_protocol::LiveMidiMessage::AllNotesOff { .. }
        ) || (!handled && event.target_track_index.is_none())
        {
            self.monitor_synth.handle_live_midi(event.message);
        }
    }

    fn drain_audition_commands(&mut self) {
        if self.active_audition.as_ref().is_some_and(|a| a.finished)
            && !self.audition_garbage_tx.is_full()
            && let Some(done) = self.active_audition.take()
        {
            self.retire_audition(RetiredAuditionBuffer {
                left: done.left,
                right: done.right,
            });
        }

        while let Ok(cmd_ref) = self.audition_rx.peek() {
            let needs_retire_slot = match cmd_ref {
                AuditionCommand::Trigger { .. } => self.active_audition.is_some(),
                AuditionCommand::Stop => false,
            };
            if needs_retire_slot && self.audition_garbage_tx.is_full() {
                break;
            }
            let Ok(cmd) = self.audition_rx.pop() else {
                break;
            };
            match cmd {
                AuditionCommand::Trigger {
                    left,
                    right,
                    gain_linear,
                } => {
                    if let Some(prev) = self.active_audition.take() {
                        self.retire_audition(RetiredAuditionBuffer {
                            left: prev.left,
                            right: prev.right,
                        });
                    }
                    let frame_len = left.len().min(right.len());
                    let safe_gain = if gain_linear.is_finite() {
                        gain_linear.clamp(0.0, 16.0)
                    } else {
                        0.0
                    };
                    let finished = frame_len == 0;
                    self.active_audition = Some(ActiveAudition {
                        left,
                        right,
                        gain_linear: safe_gain,
                        cursor: 0,
                        frame_len,
                        stopping: false,
                        fade_remaining: 0,
                        fade_total: 0,
                        finished,
                    });
                    if finished
                        && !self.audition_garbage_tx.is_full()
                        && let Some(empty) = self.active_audition.take()
                    {
                        self.retire_audition(RetiredAuditionBuffer {
                            left: empty.left,
                            right: empty.right,
                        });
                    }
                }
                AuditionCommand::Stop => {
                    if let Some(aud) = self.active_audition.as_mut()
                        && !aud.finished
                        && !aud.stopping
                    {
                        let rem = aud.frame_len.saturating_sub(aud.cursor);
                        let fade_len = rem.min(AUDITION_STOP_FADE_FRAMES);
                        if fade_len == 0 {
                            aud.finished = true;
                        } else {
                            aud.stopping = true;
                            aud.fade_total = fade_len;
                            aud.fade_remaining = fade_len;
                        }
                    }
                    if self.active_audition.as_ref().is_some_and(|a| a.finished)
                        && !self.audition_garbage_tx.is_full()
                        && let Some(done) = self.active_audition.take()
                    {
                        self.retire_audition(RetiredAuditionBuffer {
                            left: done.left,
                            right: done.right,
                        });
                    }
                }
            }
        }
    }

    fn render_audition_subblock(&mut self, chunk_frames: usize) -> bool {
        let Some(aud) = self.active_audition.as_mut() else {
            return false;
        };
        if aud.finished {
            if !self.audition_garbage_tx.is_full()
                && let Some(done) = self.active_audition.take()
            {
                self.retire_audition(RetiredAuditionBuffer {
                    left: done.left,
                    right: done.right,
                });
            }
            return false;
        }

        let gain = aud.gain_linear;
        let fade_denom = aud.fade_total.max(1) as f32;
        for i in 0..chunk_frames {
            if aud.cursor < aud.frame_len && (!aud.stopping || aud.fade_remaining > 0) {
                let env = if aud.stopping {
                    aud.fade_remaining -= 1;
                    (aud.fade_remaining as f32) / fade_denom
                } else {
                    1.0
                };
                let g = gain * env;
                self.monitor_left[i] = sanitize_rt(aud.left[aud.cursor] * g);
                self.monitor_right[i] = sanitize_rt(aud.right[aud.cursor] * g);
                aud.cursor += 1;
            } else {
                self.monitor_left[i] = 0.0;
                self.monitor_right[i] = 0.0;
            }
        }

        if aud.cursor >= aud.frame_len || (aud.stopping && aud.fade_remaining == 0) {
            aud.finished = true;
            if !self.audition_garbage_tx.is_full()
                && let Some(done) = self.active_audition.take()
            {
                self.retire_audition(RetiredAuditionBuffer {
                    left: done.left,
                    right: done.right,
                });
            }
        }

        true
    }

    fn retire_audition(&mut self, buf: RetiredAuditionBuffer) {
        if let Err(PushError::Full(overflow)) = self.audition_garbage_tx.push(buf) {
            // Unreachable because `!self.audition_garbage_tx.is_full()` is verified before taking;
            // leak rather than deallocating on the real-time audio callback thread.
            core::mem::forget(overflow);
        }
    }

    fn effective_loop_samples(&self) -> Option<(u64, u64)> {
        match self.loop_override {
            Some(override_loop) => override_loop,
            None => self.crossfader.active_loop_samples(),
        }
    }

    fn publish_meters(&mut self, master_meter: StereoPeakRms) {
        self.telemetry.set_master_meter(master_meter);
        let active_meters = self.crossfader.active_track_meters();
        let count = active_meters.len().min(MAX_TELEMETRY_TRACKS);
        self.telemetry.set_track_meters(&active_meters[..count]);
        if self.prev_published_tracks > count {
            for idx in count..self.prev_published_tracks.min(MAX_TELEMETRY_TRACKS) {
                self.telemetry.set_track_meter(idx, StereoPeakRms::SILENCE);
            }
        }
        self.prev_published_tracks = count;
    }

    fn publish_transport_telemetry(&self) {
        self.telemetry.set_sample_rate(self.sample_rate);
        self.rt_publish_seq.fetch_add(1, Ordering::SeqCst);
        if self.applied_transport_epoch == self.transport_epoch.load(Ordering::SeqCst) {
            self.telemetry.set_playhead_samples(self.playhead_samples);
            self.telemetry.set_rt_playing(self.is_playing);
        }
        self.rt_publish_seq.fetch_add(1, Ordering::SeqCst);
    }
}
