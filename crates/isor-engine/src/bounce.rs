//! Deterministic hardware-free offline bounce harness driving [`RtProcessor`].

use crate::compiler::GraphCompiler;
use crate::error::EngineError;
use crate::graph::{CompiledGraph, GraphUpdate, MAX_BLOCK_FRAMES, sanitize_sample};
use crate::host::{
    DEFAULT_AUDITION_GARBAGE_QUEUE_CAPACITY, DEFAULT_AUDITION_QUEUE_CAPACITY,
    DEFAULT_CMD_QUEUE_CAPACITY, DEFAULT_GARBAGE_QUEUE_CAPACITY, DEFAULT_GRAPH_QUEUE_CAPACITY,
};
use crate::midi_host::DEFAULT_MIDI_QUEUE_CAPACITY;
use crate::rt::processor::{AuditionCommand, RetiredAuditionBuffer, RtCommand, RtProcessor};
use isor_core::{CoreError, MAX_SAMPLE_RATE, MIN_SAMPLE_RATE, TrackId};
use isor_protocol::{
    AbSlot, AtomicTelemetryBank, LiveMidiSource, OfflineRenderBuffer, ProtocolError,
    RealtimeTelemetryReader, RtMidiEvent, SessionViewSnapshot,
};
use rtrb::{Consumer, Producer, PushError, RingBuffer};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Canonical sub-block frame chunk size shared by offline master and stem bounces for deterministic parity.
pub const OFFLINE_RENDER_CHUNK_FRAMES: usize = 1024;

/// Deterministic offline renderer wrapping [`RtProcessor`] and lock-free SPSC queues.
///
/// Designed for `assert_no_alloc` verification (`crates/isor-engine/tests/rt_no_alloc.rs`) and
/// fast hardware-free audio rendering on CI.
pub struct OfflineBounce {
    processor: RtProcessor,
    cmd_tx: Producer<RtCommand>,
    graph_tx: Producer<GraphUpdate>,
    ui_midi_tx: Producer<RtMidiEvent>,
    hw_midi_tx: Producer<RtMidiEvent>,
    audition_tx: Producer<AuditionCommand>,
    garbage_rx: Consumer<Box<CompiledGraph>>,
    audition_garbage_rx: Consumer<RetiredAuditionBuffer>,
    telemetry: Arc<AtomicTelemetryBank>,
    transport_epoch: Arc<AtomicU64>,
}

impl OfflineBounce {
    /// Creates an empty pre-allocated [`OfflineBounce`] instance at `sample_rate` Hz.
    #[must_use]
    pub fn new(sample_rate: u32) -> Self {
        let sr = sample_rate.max(1);
        let telemetry = Arc::new(AtomicTelemetryBank::new(sr));
        let transport_epoch = Arc::new(AtomicU64::new(0));
        let rt_publish_seq = Arc::new(AtomicU64::new(0));
        let (cmd_tx, cmd_rx) = RingBuffer::<RtCommand>::new(DEFAULT_CMD_QUEUE_CAPACITY);
        let (graph_tx, graph_rx) = RingBuffer::<GraphUpdate>::new(DEFAULT_GRAPH_QUEUE_CAPACITY);
        let (garbage_tx, garbage_rx) =
            RingBuffer::<Box<CompiledGraph>>::new(DEFAULT_GARBAGE_QUEUE_CAPACITY);
        let (ui_midi_tx, ui_midi_rx) = RingBuffer::<RtMidiEvent>::new(DEFAULT_MIDI_QUEUE_CAPACITY);
        let (hw_midi_tx, hw_midi_rx) = RingBuffer::<RtMidiEvent>::new(DEFAULT_MIDI_QUEUE_CAPACITY);
        let (audition_tx, audition_rx) =
            RingBuffer::<AuditionCommand>::new(DEFAULT_AUDITION_QUEUE_CAPACITY);
        let (audition_garbage_tx, audition_garbage_rx) =
            RingBuffer::<RetiredAuditionBuffer>::new(DEFAULT_AUDITION_GARBAGE_QUEUE_CAPACITY);

        let processor = RtProcessor::new(
            sr,
            cmd_rx,
            graph_rx,
            garbage_tx,
            ui_midi_rx,
            vec![hw_midi_rx].into_boxed_slice(),
            audition_rx,
            audition_garbage_tx,
            vec![0.0_f32; MAX_BLOCK_FRAMES].into_boxed_slice(),
            vec![0.0_f32; MAX_BLOCK_FRAMES].into_boxed_slice(),
            vec![0.0_f32; MAX_BLOCK_FRAMES].into_boxed_slice(),
            vec![0.0_f32; MAX_BLOCK_FRAMES].into_boxed_slice(),
            Arc::clone(&telemetry),
            Arc::clone(&transport_epoch),
            rt_publish_seq,
        );

        Self {
            processor,
            cmd_tx,
            graph_tx,
            ui_midi_tx,
            hw_midi_tx,
            audition_tx,
            garbage_rx,
            audition_garbage_rx,
            telemetry,
            transport_epoch,
        }
    }

    /// Compiles `base_snapshot` (and optional `preview_snapshot`) on the control plane and initializes [`OfflineBounce`].
    pub fn from_snapshots(
        base_snapshot: &SessionViewSnapshot,
        preview_snapshot: Option<&SessionViewSnapshot>,
        active_slot: AbSlot,
        sample_rate: u32,
    ) -> Result<Self, EngineError> {
        let mut bounce = Self::new(sample_rate);
        let slot_a = GraphCompiler::compile(base_snapshot, sample_rate)?;
        let slot_b = match preview_snapshot {
            Some(prev) => Some(GraphCompiler::compile(prev, sample_rate)?),
            None => None,
        };
        let loop_samples =
            GraphCompiler::compile_loop_samples(&base_snapshot.transport, sample_rate)?;
        bounce
            .push_graph_update(GraphUpdate {
                slot_a,
                slot_b,
                active_slot,
            })
            .map_err(|_| EngineError::GraphQueueFull)?;
        bounce
            .send_rt_command(RtCommand::UpdateTransport {
                is_playing: base_snapshot.transport.is_playing,
                seek: Some(0),
                loop_samples,
                epoch: 0,
            })
            .map_err(|_| EngineError::CommandQueueFull)?;
        Ok(bounce)
    }

    /// Lock-free telemetry bank updated by [`RtProcessor`].
    #[must_use]
    pub fn telemetry(&self) -> &Arc<AtomicTelemetryBank> {
        &self.telemetry
    }

    /// Trait-object view of the lock-free telemetry bank.
    #[must_use]
    pub fn telemetry_reader(&self) -> Arc<dyn RealtimeTelemetryReader> {
        Arc::clone(&self.telemetry) as Arc<dyn RealtimeTelemetryReader>
    }

    /// Enqueues a pre-compiled [`GraphUpdate`] (wait-free, zero heap allocation).
    pub fn push_graph_update(&mut self, update: GraphUpdate) -> Result<(), PushError<GraphUpdate>> {
        self.graph_tx.push(update)
    }

    /// Enqueues a real-time transport or A/B slot command (wait-free, zero heap allocation).
    pub fn send_rt_command(&mut self, cmd: RtCommand) -> Result<(), PushError<RtCommand>> {
        if !self.cmd_tx.is_full()
            && let RtCommand::UpdateTransport { epoch, .. } = cmd
        {
            self.transport_epoch.store(epoch, Ordering::SeqCst);
        }
        self.cmd_tx.push(cmd)
    }

    /// Enqueues a real-time [`RtMidiEvent`] on the matching source ring and updates atomic telemetry (`0` allocs).
    pub fn send_live_midi_rt(&mut self, event: RtMidiEvent) -> Result<(), PushError<RtMidiEvent>> {
        self.telemetry.record_midi_message(event.message);
        match event.source {
            LiveMidiSource::ComputerKeyboard => self.ui_midi_tx.push(event),
            LiveMidiSource::HardwarePort => self.hw_midi_tx.push(event),
        }
    }

    /// Enqueues a one-shot [`AuditionCommand`] onto the lock-free audition ring (`0` allocs).
    pub fn send_audition_command(
        &mut self,
        cmd: AuditionCommand,
    ) -> Result<(), PushError<AuditionCommand>> {
        self.audition_tx.push(cmd)
    }

    /// Returns `true` when an uncompleted one-shot sample audition buffer is sounding.
    #[must_use]
    pub const fn is_audition_active(&self) -> bool {
        self.processor.is_audition_active()
    }

    /// Renders `output.len() / channels` frames into `output` on the RT hot path (`0` allocs, `0` drops).
    pub fn process_interleaved(&mut self, output: &mut [f32], channels: usize) {
        self.processor.process_interleaved_f32(output, channels);
    }

    /// Current RT playhead sample position.
    #[must_use]
    pub const fn playhead_samples(&self) -> u64 {
        self.processor.playhead_samples()
    }

    /// Instantaneous A/B crossfade phase (`0.0 == OriginalA`, `1.0 == PreviewB`).
    #[must_use]
    pub const fn crossfade_phase(&self) -> f32 {
        self.processor.crossfade_phase()
    }

    /// Number of retired `Box<CompiledGraph>` instances currently waiting in `garbage_rx` (`0` allocs/drops).
    #[must_use]
    pub fn pending_retired_graphs(&self) -> usize {
        self.garbage_rx.slots()
    }

    /// Drains and drops all retired `Box<CompiledGraph>`s on the non-RT caller thread.
    pub fn drain_retired_graphs(&mut self) -> usize {
        let mut count = 0usize;
        while let Ok(retired) = self.garbage_rx.pop() {
            drop(retired);
            count += 1;
        }
        count
    }

    /// Number of retired [`RetiredAuditionBuffer`] instances waiting in `audition_garbage_rx` (`0` allocs/drops).
    #[must_use]
    pub fn pending_retired_auditions(&self) -> usize {
        self.audition_garbage_rx.slots()
    }

    /// Drains and drops all retired [`RetiredAuditionBuffer`] instances on the non-RT caller thread.
    pub fn drain_retired_auditions(&mut self) -> usize {
        let mut count = 0usize;
        while let Ok(retired) = self.audition_garbage_rx.pop() {
            drop(retired);
            count += 1;
        }
        count
    }

    /// Convenience control-plane helper rendering `total_frames` stereo frames of `snapshot` to interleaved `f32`.
    pub fn render_snapshot_stereo(
        snapshot: &SessionViewSnapshot,
        sample_rate: u32,
        total_frames: usize,
    ) -> Result<Vec<f32>, EngineError> {
        let mut playing_snapshot = snapshot.clone();
        playing_snapshot.transport.is_playing = true;
        let mut bounce =
            Self::from_snapshots(&playing_snapshot, None, AbSlot::OriginalA, sample_rate)?;
        let mut output = vec![0.0_f32; total_frames.saturating_mul(2)];
        bounce.process_interleaved(&mut output, 2);
        let _ = bounce.drain_retired_graphs();
        Ok(output)
    }

    /// Renders a synchronized offline stereo master bounce over `[start_sample, start_sample + frame_count)`.
    ///
    /// Returning `false` from `on_progress(completed_frames, total_frames)` aborts with [`EngineError::Cancelled`].
    pub fn render_master_planar(
        snapshot: &SessionViewSnapshot,
        sample_rate: u32,
        start_sample: u64,
        frame_count: u64,
        on_progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> Result<OfflineRenderBuffer, EngineError> {
        if !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&sample_rate) {
            return Err(EngineError::Core(CoreError::InvalidSampleRate(sample_rate)));
        }
        let total_frames = usize::try_from(frame_count).map_err(|_| {
            EngineError::Protocol(ProtocolError::InvalidCommand(
                "offline render frame_count exceeds platform limits".to_owned(),
            ))
        })?;

        let mut graph = GraphCompiler::compile(snapshot, sample_rate)?;
        if !on_progress(0, frame_count) {
            return Err(EngineError::Cancelled);
        }

        let mut left = Vec::with_capacity(total_frames);
        let mut right = Vec::with_capacity(total_frames);

        let mut rendered = 0usize;
        while rendered < total_frames {
            let chunk = (total_frames - rendered).min(OFFLINE_RENDER_CHUNK_FRAMES);
            let block_start = start_sample.saturating_add(rendered as u64);
            graph.render_subblock(block_start, chunk, true);
            left.extend_from_slice(&graph.arena.mix_left[..chunk]);
            right.extend_from_slice(&graph.arena.mix_right[..chunk]);
            rendered += chunk;
            if !on_progress(rendered as u64, frame_count) {
                return Err(EngineError::Cancelled);
            }
        }

        Ok(OfflineRenderBuffer {
            sample_rate,
            left,
            right,
        })
    }

    /// Renders synchronized per-track stereo stems in one single [`CompiledGraph`] pass so cross-track
    /// sidechain routing, synth phases, and master bus gain/limiting match [`Self::render_master_planar`]
    /// sample-for-sample.
    pub fn render_stems_planar(
        snapshot: &SessionViewSnapshot,
        sample_rate: u32,
        start_sample: u64,
        frame_count: u64,
        include_master_bus: bool,
        on_progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> Result<Vec<(TrackId, OfflineRenderBuffer)>, EngineError> {
        if !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&sample_rate) {
            return Err(EngineError::Core(CoreError::InvalidSampleRate(sample_rate)));
        }
        let total_frames = usize::try_from(frame_count).map_err(|_| {
            EngineError::Protocol(ProtocolError::InvalidCommand(
                "offline stem render frame_count exceeds platform limits".to_owned(),
            ))
        })?;

        let mut graph = GraphCompiler::compile(snapshot, sample_rate)?;
        if !on_progress(0, frame_count) {
            return Err(EngineError::Cancelled);
        }

        let mut stems: Vec<(TrackId, OfflineRenderBuffer)> = graph
            .tracks
            .iter()
            .map(|track| {
                (
                    track.track_id.clone(),
                    OfflineRenderBuffer {
                        sample_rate,
                        left: Vec::with_capacity(total_frames),
                        right: Vec::with_capacity(total_frames),
                    },
                )
            })
            .collect();

        let master_gain = graph.master_gain_linear;
        let ceiling = graph.master_limiter_ceiling_linear.max(0.0);

        let mut rendered = 0usize;
        while rendered < total_frames {
            let chunk = (total_frames - rendered).min(OFFLINE_RENDER_CHUNK_FRAMES);
            let block_start = start_sample.saturating_add(rendered as u64);
            graph.render_subblock(block_start, chunk, true);

            if include_master_bus {
                for i in 0..chunk {
                    let mut sum_l = 0.0_f32;
                    let mut sum_r = 0.0_f32;
                    for &track_idx in graph.execution_order.iter() {
                        if let Some(track) = graph.tracks.get(track_idx)
                            && track.audible
                            && let Some((tl, tr)) = graph.track_buffer(track_idx, chunk)
                        {
                            sum_l += tl[i];
                            sum_r += tr[i];
                        }
                    }

                    let pre_l = sanitize_sample(sum_l * master_gain);
                    let pre_r = sanitize_sample(sum_r * master_gain);
                    let abs_l = pre_l.abs();
                    let abs_r = pre_r.abs();
                    let scale_l = if abs_l > ceiling && abs_l > 0.0 {
                        master_gain * (ceiling / abs_l)
                    } else {
                        master_gain
                    };
                    let scale_r = if abs_r > ceiling && abs_r > 0.0 {
                        master_gain * (ceiling / abs_r)
                    } else {
                        master_gain
                    };

                    for (track_idx, (_, buf)) in stems.iter_mut().enumerate() {
                        if graph.tracks[track_idx].audible
                            && let Some((tl, tr)) = graph.track_buffer(track_idx, chunk)
                        {
                            buf.left.push(sanitize_sample(tl[i] * scale_l));
                            buf.right.push(sanitize_sample(tr[i] * scale_r));
                        } else {
                            buf.left.push(0.0);
                            buf.right.push(0.0);
                        }
                    }
                }
            } else {
                for (track_idx, (_, buf)) in stems.iter_mut().enumerate() {
                    if graph.tracks[track_idx].audible
                        && let Some((tl, tr)) = graph.track_buffer(track_idx, chunk)
                    {
                        buf.left.extend_from_slice(tl);
                        buf.right.extend_from_slice(tr);
                    } else {
                        buf.left.resize(buf.left.len() + chunk, 0.0);
                        buf.right.resize(buf.right.len() + chunk, 0.0);
                    }
                }
            }

            rendered += chunk;
            if !on_progress(rendered as u64, frame_count) {
                return Err(EngineError::Cancelled);
            }
        }

        Ok(stems)
    }
}

impl Drop for OfflineBounce {
    fn drop(&mut self) {
        let _ = self.drain_retired_graphs();
        let _ = self.drain_retired_auditions();
    }
}
