use std::sync::atomic::{AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use isor_core::{DEFAULT_SAMPLE_RATE, MAX_BPM, MIN_BPM, TimeSignature};

use crate::StudioBackendHandle;
use crate::commands::{
    BackendEvent, CrewChatRequest, CrewRole, DEFAULT_EVENT_CHANNEL_CAPACITY, ProjectCommand,
    ProtocolError, TurnId,
};
use crate::snapshot::{AbSlot, SessionViewSnapshot};
use crate::telemetry::{RealtimeTelemetryReader, StereoPeakRms};

/// Maximum pre-allocated meter slots in [`MockTelemetry`] (zero-alloc, wait-free atomic reads).
pub const MOCK_MAX_TRACK_METERS: usize = 64;

struct AtomicMeterSlot {
    peak_l_bits: AtomicU32,
    peak_r_bits: AtomicU32,
    rms_l_bits: AtomicU32,
    rms_r_bits: AtomicU32,
}

impl AtomicMeterSlot {
    const fn zero() -> Self {
        Self {
            peak_l_bits: AtomicU32::new(0),
            peak_r_bits: AtomicU32::new(0),
            rms_l_bits: AtomicU32::new(0),
            rms_r_bits: AtomicU32::new(0),
        }
    }

    fn store(&self, meter: StereoPeakRms) {
        self.peak_l_bits.store(meter.peak_l.to_bits(), Ordering::Relaxed);
        self.peak_r_bits.store(meter.peak_r.to_bits(), Ordering::Relaxed);
        self.rms_l_bits.store(meter.rms_l.to_bits(), Ordering::Relaxed);
        self.rms_r_bits.store(meter.rms_r.to_bits(), Ordering::Relaxed);
    }

    fn load(&self) -> StereoPeakRms {
        StereoPeakRms {
            peak_l: f32::from_bits(self.peak_l_bits.load(Ordering::Relaxed)),
            peak_r: f32::from_bits(self.peak_r_bits.load(Ordering::Relaxed)),
            rms_l: f32::from_bits(self.rms_l_bits.load(Ordering::Relaxed)),
            rms_r: f32::from_bits(self.rms_r_bits.load(Ordering::Relaxed)),
        }
    }
}

/// Deterministic lock-free [`RealtimeTelemetryReader`] implementation for headless `#[gpui::test]` suites.
pub struct MockTelemetry {
    playhead_samples: AtomicU64,
    sample_rate: AtomicU32,
    rt_cpu_load_permille: AtomicU16,
    meters: [AtomicMeterSlot; MOCK_MAX_TRACK_METERS],
}

impl MockTelemetry {
    #[must_use]
    pub fn new(sample_rate: u32) -> Self {
        Self {
            playhead_samples: AtomicU64::new(0),
            sample_rate: AtomicU32::new(sample_rate.max(1)),
            rt_cpu_load_permille: AtomicU16::new(0),
            meters: std::array::from_fn(|_| AtomicMeterSlot::zero()),
        }
    }

    pub fn set_playhead_samples(&self, samples: u64) {
        self.playhead_samples.store(samples, Ordering::Relaxed);
    }

    pub fn set_sample_rate(&self, sample_rate: u32) {
        self.sample_rate.store(sample_rate.max(1), Ordering::Relaxed);
    }

    pub fn set_rt_cpu_load_permille(&self, permille: u16) {
        self.rt_cpu_load_permille.store(permille, Ordering::Relaxed);
    }

    pub fn set_track_meters(&self, meters: &[StereoPeakRms]) {
        for (idx, slot) in self.meters.iter().enumerate() {
            let value = meters.get(idx).copied().unwrap_or_default();
            slot.store(value);
        }
    }
}

impl Default for MockTelemetry {
    fn default() -> Self {
        Self::new(DEFAULT_SAMPLE_RATE)
    }
}

impl RealtimeTelemetryReader for MockTelemetry {
    fn playhead_samples(&self) -> u64 {
        self.playhead_samples.load(Ordering::Relaxed)
    }

    fn sample_rate(&self) -> u32 {
        self.sample_rate.load(Ordering::Relaxed)
    }

    fn read_track_meters(&self, out: &mut [StereoPeakRms]) {
        for (idx, dst) in out.iter_mut().enumerate() {
            *dst = match self.meters.get(idx) {
                Some(slot) => slot.load(),
                None => StereoPeakRms::default(),
            };
        }
    }

    fn rt_cpu_load_permille(&self) -> u16 {
        self.rt_cpu_load_permille.load(Ordering::Relaxed)
    }
}

struct MockInner {
    snapshot: SessionViewSnapshot,
    commands: Vec<ProjectCommand>,
    chat_requests: Vec<(TurnId, CrewChatRequest)>,
    subscribers: Vec<async_channel::Sender<BackendEvent>>,
    event_capacity: usize,
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// Deterministic in-memory [`StudioBackendHandle`] for headless UI and contract testing.
#[derive(Clone)]
pub struct MockStudioBackend {
    telemetry: Arc<MockTelemetry>,
    next_turn_id: Arc<AtomicU64>,
    inner: Arc<Mutex<MockInner>>,
}

impl MockStudioBackend {
    #[must_use]
    pub fn new(initial_snapshot: SessionViewSnapshot) -> Self {
        Self::with_capacity(initial_snapshot, DEFAULT_EVENT_CHANNEL_CAPACITY)
    }

    #[must_use]
    pub fn with_capacity(initial_snapshot: SessionViewSnapshot, event_capacity: usize) -> Self {
        let cap = event_capacity.max(1);
        Self {
            telemetry: Arc::new(MockTelemetry::default()),
            next_turn_id: Arc::new(AtomicU64::new(1)),
            inner: Arc::new(Mutex::new(MockInner {
                snapshot: initial_snapshot,
                commands: Vec::new(),
                chat_requests: Vec::new(),
                subscribers: Vec::new(),
                event_capacity: cap,
            })),
        }
    }

    #[must_use]
    pub fn mock_telemetry(&self) -> &Arc<MockTelemetry> {
        &self.telemetry
    }

    #[must_use]
    pub fn snapshot(&self) -> SessionViewSnapshot {
        lock_unpoisoned(&self.inner).snapshot.clone()
    }

    #[must_use]
    pub fn recorded_commands(&self) -> Vec<ProjectCommand> {
        lock_unpoisoned(&self.inner).commands.clone()
    }

    #[must_use]
    pub fn recorded_chat_turns(&self) -> Vec<(TurnId, CrewChatRequest)> {
        lock_unpoisoned(&self.inner).chat_requests.clone()
    }

    pub fn push_snapshot(&self, next: SessionViewSnapshot) {
        let mut guard = lock_unpoisoned(&self.inner);
        guard.snapshot = next.clone();
        Self::broadcast(&mut guard, BackendEvent::SnapshotUpdated(next));
    }

    fn broadcast(inner: &mut MockInner, event: BackendEvent) {
        inner
            .subscribers
            .retain(|tx| !matches!(tx.try_send(event.clone()), Err(async_channel::TrySendError::Closed(_))));
    }
}

impl Default for MockStudioBackend {
    fn default() -> Self {
        Self::new(SessionViewSnapshot::default())
    }
}

impl StudioBackendHandle for MockStudioBackend {
    fn telemetry(&self) -> Arc<dyn RealtimeTelemetryReader> {
        Arc::clone(&self.telemetry) as Arc<dyn RealtimeTelemetryReader>
    }

    fn send_command(&self, cmd: ProjectCommand) -> Result<(), ProtocolError> {
        let mut guard = lock_unpoisoned(&self.inner);
        match &cmd {
            ProjectCommand::SetPlaying(playing) => {
                guard.snapshot.transport.is_playing = *playing;
            }
            ProjectCommand::Seek(pos) => {
                self.telemetry.set_playhead_samples(pos.as_u64());
            }
            ProjectCommand::SetBpm(bpm) => {
                if !bpm.is_finite() || !(*bpm >= MIN_BPM && *bpm <= MAX_BPM) {
                    return Err(ProtocolError::InvalidCommand(format!("invalid BPM: {bpm}")));
                }
                guard.snapshot.transport.bpm = *bpm;
            }
            ProjectCommand::SetTimeSignature(ts) => {
                TimeSignature::new(ts.numerator(), ts.denominator())?;
                guard.snapshot.transport.time_signature = *ts;
            }
            ProjectCommand::SetScale(scale) => {
                guard.snapshot.transport.scale = *scale;
            }
            ProjectCommand::SetLoopRange(loop_range) => {
                if let Some(lr) = loop_range
                    && (lr.start_bar == 0 || lr.end_bar <= lr.start_bar)
                {
                    return Err(ProtocolError::InvalidCommand(format!(
                        "invalid loop range {}..{}",
                        lr.start_bar, lr.end_bar
                    )));
                }
                guard.snapshot.transport.loop_range = *loop_range;
            }
            ProjectCommand::ToggleAbSlot => {
                guard.snapshot.active_ab_slot = guard.snapshot.active_ab_slot.toggle();
            }
            ProjectCommand::AcceptPreview => {
                guard.snapshot.has_pending_preview = false;
                guard.snapshot.active_ab_slot = AbSlot::OriginalA;
                guard.snapshot.pending_diff = None;
            }
            ProjectCommand::RevertPreview => {
                guard.snapshot.has_pending_preview = false;
                guard.snapshot.active_ab_slot = AbSlot::OriginalA;
                guard.snapshot.pending_diff = None;
            }
            ProjectCommand::SetTrackMute { .. }
            | ProjectCommand::SetTrackSolo { .. }
            | ProjectCommand::SetTrackGainDb { .. }
            | ProjectCommand::SetTrackPan { .. }
            | ProjectCommand::Undo
            | ProjectCommand::Redo => {}
        }

        guard.snapshot.revision_id = guard.snapshot.revision_id.next();
        guard.commands.push(cmd);
        let updated = guard.snapshot.clone();
        Self::broadcast(&mut guard, BackendEvent::SnapshotUpdated(updated));
        Ok(())
    }

    fn submit_chat_turn(&self, req: CrewChatRequest) -> Result<TurnId, ProtocolError> {
        if req.prompt.trim().is_empty() {
            return Err(ProtocolError::InvalidCommand(
                "chat prompt must not be empty".to_owned(),
            ));
        }
        let turn_id = TurnId(self.next_turn_id.fetch_add(1, Ordering::Relaxed));
        let role = req.explicit_target.unwrap_or(CrewRole::Producer);
        let mut guard = lock_unpoisoned(&self.inner);
        guard.chat_requests.push((turn_id, req));
        Self::broadcast(&mut guard, BackendEvent::TurnStarted { turn_id, role });
        Ok(turn_id)
    }

    fn subscribe_events(&self) -> async_channel::Receiver<BackendEvent> {
        let mut guard = lock_unpoisoned(&self.inner);
        let (tx, rx) = async_channel::bounded(guard.event_capacity);
        let _ = tx.try_send(BackendEvent::SnapshotUpdated(guard.snapshot.clone()));
        guard.subscribers.push(tx);
        rx
    }
}
