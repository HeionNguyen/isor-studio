//! Deterministic hardware-free offline bounce harness driving [`RtProcessor`].

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use crate::compiler::GraphCompiler;
use crate::error::EngineError;
use crate::graph::{CompiledGraph, GraphUpdate, MAX_BLOCK_FRAMES};
use crate::host::{
    DEFAULT_CMD_QUEUE_CAPACITY, DEFAULT_GARBAGE_QUEUE_CAPACITY, DEFAULT_GRAPH_QUEUE_CAPACITY,
};
use crate::midi_host::DEFAULT_MIDI_QUEUE_CAPACITY;
use crate::rt::processor::{RtCommand, RtProcessor};
use isor_protocol::{
    AbSlot, AtomicTelemetryBank, LiveMidiSource, RealtimeTelemetryReader, RtMidiEvent,
    SessionViewSnapshot,
};
use rtrb::{Consumer, Producer, PushError, RingBuffer};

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
    garbage_rx: Consumer<Box<CompiledGraph>>,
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

        let processor = RtProcessor::new(
            sr,
            cmd_rx,
            graph_rx,
            garbage_tx,
            ui_midi_rx,
            vec![hw_midi_rx].into_boxed_slice(),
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
            garbage_rx,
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
        let loop_samples = GraphCompiler::compile_loop_samples(&base_snapshot.transport, sample_rate)?;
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

    /// Convenience control-plane helper rendering `total_frames` stereo frames of `snapshot` to interleaved `f32`.
    pub fn render_snapshot_stereo(
        snapshot: &SessionViewSnapshot,
        sample_rate: u32,
        total_frames: usize,
    ) -> Result<Vec<f32>, EngineError> {
        let mut playing_snapshot = snapshot.clone();
        playing_snapshot.transport.is_playing = true;
        let mut bounce = Self::from_snapshots(
            &playing_snapshot,
            None,
            AbSlot::OriginalA,
            sample_rate,
        )?;
        let mut output = vec![0.0_f32; total_frames.saturating_mul(2)];
        bounce.process_interleaved(&mut output, 2);
        let _ = bounce.drain_retired_graphs();
        Ok(output)
    }
}

impl Drop for OfflineBounce {
    fn drop(&mut self) {
        let _ = self.drain_retired_graphs();
    }
}
