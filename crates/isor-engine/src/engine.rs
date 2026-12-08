//! Control-plane `AudioEngine` coordinator implementing `isor_protocol::EngineBridge`.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use crate::bounce::OfflineBounce;
use crate::compiler::GraphCompiler;
use crate::error::EngineError;
use crate::gc::GarbageCollector;
use crate::graph::GraphUpdate;
use crate::host::{AudioHost, AudioHostMode};
use crate::midi_host::MidiHost;
use crate::rt::processor::RtCommand;
use isor_core::{DEFAULT_SAMPLE_RATE, SamplePos, TrackId};
use isor_protocol::{
    AbSlot, AtomicTelemetryBank, EngineBridge, LiveMidiMessage, LiveMidiSource,
    OfflineRenderBuffer, ProtocolError, RealtimeTelemetryReader, RtMidiEvent, SessionViewSnapshot,
    TransportMeta,
};
use rtrb::Producer;

/// Default low-latency CoreAudio buffer request (`256` frames, `~5.33 ms` at `48 kHz`).
pub const DEFAULT_BUFFER_FRAMES: u32 = 256;

/// Startup configuration for [`AudioEngine`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct EngineConfig {
    pub preferred_sample_rate: u32,
    pub preferred_buffer_frames: u32,
    pub force_headless: bool,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            preferred_sample_rate: DEFAULT_SAMPLE_RATE,
            preferred_buffer_frames: DEFAULT_BUFFER_FRAMES,
            force_headless: false,
        }
    }
}

impl EngineConfig {
    /// Deterministic headless configuration for CI and non-hardware tests.
    #[must_use]
    pub const fn headless(sample_rate: u32) -> Self {
        Self {
            preferred_sample_rate: sample_rate,
            preferred_buffer_frames: DEFAULT_BUFFER_FRAMES,
            force_headless: true,
        }
    }
}

struct ControlState {
    cmd_tx: Producer<RtCommand>,
    graph_tx: Producer<GraphUpdate>,
    ui_midi_tx: Producer<RtMidiEvent>,
    cached_base: Option<SessionViewSnapshot>,
    cached_preview: Option<SessionViewSnapshot>,
    active_slot: AbSlot,
}

/// Thread-safe real-time audio & MIDI engine implementing [`isor_protocol::EngineBridge`].
///
/// Field order and `Drop` ensure `isor-audio-host` halts callbacks before `MidiHost` closes
/// ports and before `isor-rt-gc` drains and drops the final retired graphs.
pub struct AudioEngine {
    audio_host: Option<AudioHost>,
    midi_host: Option<MidiHost>,
    control: Mutex<ControlState>,
    gc: Option<GarbageCollector>,
    telemetry: Arc<AtomicTelemetryBank>,
    transport_epoch: Arc<AtomicU64>,
    rt_publish_seq: Arc<AtomicU64>,
    mode: AudioHostMode,
    midi_port_names: Vec<String>,
}

impl std::fmt::Debug for AudioEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioEngine")
            .field("mode", &self.mode)
            .field("midi_port_names", &self.midi_port_names)
            .finish()
    }
}

impl AudioEngine {
    /// Starts the CoreAudio host (or degrades cleanly to `Headless`), CoreMIDI inputs, and `isor-rt-gc`.
    pub fn start(config: EngineConfig) -> Result<Self, EngineError> {
        let initial_sr = config.preferred_sample_rate.max(1);
        let telemetry = Arc::new(AtomicTelemetryBank::new(initial_sr));
        let transport_epoch = Arc::new(AtomicU64::new(0));
        let rt_publish_seq = Arc::new(AtomicU64::new(0));

        let (audio_host, wiring) = AudioHost::start(
            Arc::clone(&telemetry),
            Arc::clone(&transport_epoch),
            Arc::clone(&rt_publish_seq),
            initial_sr,
            config.preferred_buffer_frames,
            config.force_headless,
        )?;
        let mode = audio_host.mode().clone();
        telemetry.set_sample_rate(mode.sample_rate());

        let gc = GarbageCollector::spawn(wiring.garbage_rx)?;
        let midi_port_names = wiring.midi_host.port_names().to_vec();

        let control = ControlState {
            cmd_tx: wiring.cmd_tx,
            graph_tx: wiring.graph_tx,
            ui_midi_tx: wiring.ui_midi_tx,
            cached_base: None,
            cached_preview: None,
            active_slot: AbSlot::OriginalA,
        };

        Ok(Self {
            audio_host: Some(audio_host),
            midi_host: Some(wiring.midi_host),
            control: Mutex::new(control),
            gc: Some(gc),
            telemetry,
            transport_epoch,
            rt_publish_seq,
            mode,
            midi_port_names,
        })
    }

    /// Starts [`AudioEngine`] in deterministic hardware-free `Headless` mode.
    pub fn start_headless(sample_rate: u32) -> Result<Self, EngineError> {
        Self::start(EngineConfig::headless(sample_rate))
    }

    /// Operational host mode (`CoreAudio` or `Headless`).
    #[must_use]
    pub const fn host_mode(&self) -> &AudioHostMode {
        &self.mode
    }

    /// Effective engine sample rate in Hz.
    #[must_use]
    pub const fn sample_rate(&self) -> u32 {
        self.mode.sample_rate()
    }

    /// Connected hardware CoreMIDI input port names.
    #[must_use]
    pub fn connected_midi_ports(&self) -> &[String] {
        &self.midi_port_names
    }

    /// Direct access to the underlying [`AtomicTelemetryBank`].
    #[must_use]
    pub fn telemetry_bank(&self) -> &Arc<AtomicTelemetryBank> {
        &self.telemetry
    }

    /// Number of retired `Box<CompiledGraph>` instances reclaimed off-RT by `isor-rt-gc`.
    #[must_use]
    pub fn reclaimed_graph_count(&self) -> u64 {
        self.gc.as_ref().map_or(0, GarbageCollector::reclaimed_count)
    }

    /// Wakes `isor-rt-gc` to collect any pending retired graphs promptly.
    pub fn wake_gc(&self) {
        if let Some(ref gc) = self.gc {
            gc.wake();
        }
    }

    fn lock_control(&self) -> Result<std::sync::MutexGuard<'_, ControlState>, ProtocolError> {
        self.control
            .lock()
            .map_err(|_| ProtocolError::BackendUnavailable("audio engine control lock poisoned".to_owned()))
    }
}

impl EngineBridge for AudioEngine {
    fn telemetry(&self) -> Arc<dyn RealtimeTelemetryReader> {
        Arc::clone(&self.telemetry) as Arc<dyn RealtimeTelemetryReader>
    }

    fn sync_session_graphs(
        &self,
        base_snapshot: &SessionViewSnapshot,
        preview_snapshot: Option<&SessionViewSnapshot>,
        active_slot: AbSlot,
    ) -> Result<(), ProtocolError> {
        let sr = self.sample_rate();
        let slot_a = GraphCompiler::compile(base_snapshot, sr).map_err(ProtocolError::from)?;
        let slot_b = match preview_snapshot {
            Some(prev) => Some(GraphCompiler::compile(prev, sr).map_err(ProtocolError::from)?),
            None => None,
        };

        let mut guard = self.lock_control()?;
        guard.cached_base = Some(base_snapshot.clone());
        guard.cached_preview = preview_snapshot.cloned();
        guard.active_slot = active_slot;

        guard
            .graph_tx
            .push(GraphUpdate {
                slot_a,
                slot_b,
                active_slot,
            })
            .map_err(|_| EngineError::GraphQueueFull)
            .map_err(ProtocolError::from)?;

        self.wake_gc();
        Ok(())
    }

    fn apply_transport(
        &self,
        transport: &TransportMeta,
        seek: Option<SamplePos>,
    ) -> Result<(), ProtocolError> {
        transport.validate()?;
        let sr = self.sample_rate();
        let loop_samples =
            GraphCompiler::compile_loop_samples(transport, sr).map_err(ProtocolError::from)?;

        let mut guard = self.lock_control()?;

        // If `apply_transport` changed BPM or TimeSignature relative to the cached graph snapshot,
        // recompile timeline note sample positions automatically so standalone callers stay in sync.
        let needs_recompile = guard.cached_base.as_ref().is_some_and(|base| {
            (base.transport.bpm - transport.bpm).abs() > f64::EPSILON
                || base.transport.time_signature != transport.time_signature
                || base.transport.ppq != transport.ppq
        });

        if needs_recompile
            && let Some(mut updated_base) = guard.cached_base.clone()
        {
            updated_base.transport = transport.clone();
            let updated_prev = guard.cached_preview.clone().map(|mut p| {
                p.transport = transport.clone();
                p
            });
            let slot_a = GraphCompiler::compile(&updated_base, sr).map_err(ProtocolError::from)?;
            let slot_b = match updated_prev.as_ref() {
                Some(prev) => Some(GraphCompiler::compile(prev, sr).map_err(ProtocolError::from)?),
                None => None,
            };
            let active_slot = guard.active_slot;
            if guard
                .graph_tx
                .push(GraphUpdate {
                    slot_a,
                    slot_b,
                    active_slot,
                })
                .is_ok()
            {
                guard.cached_base = Some(updated_base);
                guard.cached_preview = updated_prev;
                self.wake_gc();
            }
        }

        if guard.cmd_tx.is_full() {
            return Err(ProtocolError::from(EngineError::CommandQueueFull));
        }

        let epoch = self.transport_epoch.fetch_add(1, Ordering::SeqCst) + 1;
        let mut spins = 0_u32;
        while (self.rt_publish_seq.load(Ordering::SeqCst) & 1) != 0 {
            if spins < 10_000 {
                std::hint::spin_loop();
                spins += 1;
            } else {
                std::thread::yield_now();
                if spins >= 20_000 {
                    break;
                }
                spins += 1;
            }
        }

        // Publish control-plane telemetry only after `transport_epoch` has fenced out any
        // pre-update RT callback tick, preventing stale `playhead_samples` / `is_rt_playing` clobbers.
        if let Some(pos) = seek {
            self.telemetry.set_playhead_samples(pos.as_u64());
        }
        self.telemetry.set_rt_playing(transport.is_playing);

        guard
            .cmd_tx
            .push(RtCommand::UpdateTransport {
                is_playing: transport.is_playing,
                seek: seek.map(SamplePos::as_u64),
                loop_samples,
                epoch,
            })
            .map_err(|_| EngineError::CommandQueueFull)
            .map_err(ProtocolError::from)?;

        Ok(())
    }

    fn set_active_ab_slot(&self, slot: AbSlot) -> Result<(), ProtocolError> {
        let mut guard = self.lock_control()?;
        guard.active_slot = slot;
        guard
            .cmd_tx
            .push(RtCommand::SetAbSlot(slot))
            .map_err(|_| EngineError::CommandQueueFull)
            .map_err(ProtocolError::from)?;
        Ok(())
    }

    fn send_live_midi(
        &self,
        target_track_id: Option<&TrackId>,
        target_track_index: Option<u16>,
        message: LiveMidiMessage,
        source: LiveMidiSource,
    ) -> Result<(), ProtocolError> {
        message.validate()?;

        let mut guard = self.lock_control()?;
        let resolved_index = match (target_track_index, target_track_id) {
            (Some(idx), _) => Some(idx),
            (None, Some(track_id)) => {
                let active_snap = match guard.active_slot {
                    AbSlot::PreviewB => guard.cached_preview.as_ref().or(guard.cached_base.as_ref()),
                    AbSlot::OriginalA => guard.cached_base.as_ref(),
                };
                if let Some(snap) = active_snap {
                    let found = snap
                        .tracks
                        .iter()
                        .position(|t| &t.id == track_id)
                        .and_then(|pos| u16::try_from(pos).ok());
                    if found.is_none() {
                        return Err(ProtocolError::NotFound {
                            kind: "track",
                            id: track_id.as_str().to_owned(),
                        });
                    }
                    found
                } else {
                    None
                }
            }
            (None, None) => None,
        };

        self.telemetry.record_midi_message(message);
        guard
            .ui_midi_tx
            .push(RtMidiEvent {
                message,
                target_track_index: resolved_index,
                source,
                sample_offset: 0,
            })
            .map_err(|_| EngineError::MidiQueueFull)
            .map_err(ProtocolError::from)?;

        Ok(())
    }

    fn render_offline_master(
        &self,
        snapshot: &SessionViewSnapshot,
        sample_rate: u32,
        start_sample: u64,
        frame_count: u64,
        on_progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> Result<OfflineRenderBuffer, ProtocolError> {
        OfflineBounce::render_master_planar(
            snapshot,
            sample_rate,
            start_sample,
            frame_count,
            on_progress,
        )
        .map_err(ProtocolError::from)
    }

    fn render_offline_stems(
        &self,
        snapshot: &SessionViewSnapshot,
        sample_rate: u32,
        start_sample: u64,
        frame_count: u64,
        include_master_bus: bool,
        on_progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> Result<Vec<(TrackId, OfflineRenderBuffer)>, ProtocolError> {
        OfflineBounce::render_stems_planar(
            snapshot,
            sample_rate,
            start_sample,
            frame_count,
            include_master_bus,
            on_progress,
        )
        .map_err(ProtocolError::from)
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        if let Some(mut host) = self.audio_host.take() {
            host.shutdown();
        }
        if let Some(mut midi) = self.midi_host.take() {
            midi.close();
        }
        if let Some(mut gc) = self.gc.take() {
            gc.shutdown();
        }
    }
}
