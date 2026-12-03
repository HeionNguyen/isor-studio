use std::path::Path;
use std::sync::atomic::{AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use isor_core::DEFAULT_SAMPLE_RATE;
use isor_protocol::{
    BackendEvent, CrewChatRequest, CrewRole, DEFAULT_EVENT_CHANNEL_CAPACITY, ProjectCommand,
    ProtocolError, RealtimeTelemetryReader, SessionViewSnapshot, StereoPeakRms,
    StudioBackendHandle, TurnId, async_channel,
};

use crate::error::SessionError;
use crate::persistence::{load_isor_folder, save_isor_folder};
use crate::state::{SessionState, SessionStore};

/// Maximum pre-allocated meter slots in [`SessionTelemetry`] (zero-alloc, wait-free atomic reads).
pub const SESSION_MAX_TRACK_METERS: usize = 64;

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
        self.peak_l_bits
            .store(meter.peak_l.to_bits(), Ordering::Relaxed);
        self.peak_r_bits
            .store(meter.peak_r.to_bits(), Ordering::Relaxed);
        self.rms_l_bits
            .store(meter.rms_l.to_bits(), Ordering::Relaxed);
        self.rms_r_bits
            .store(meter.rms_r.to_bits(), Ordering::Relaxed);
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

/// Lock-free [`RealtimeTelemetryReader`] backed by atomics (`Ordering::Relaxed`).
pub struct SessionTelemetry {
    playhead_samples: AtomicU64,
    sample_rate: AtomicU32,
    rt_cpu_load_permille: AtomicU16,
    meters: [AtomicMeterSlot; SESSION_MAX_TRACK_METERS],
}

impl SessionTelemetry {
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
        self.sample_rate
            .store(sample_rate.max(1), Ordering::Relaxed);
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

impl Default for SessionTelemetry {
    fn default() -> Self {
        Self::new(DEFAULT_SAMPLE_RATE)
    }
}

impl RealtimeTelemetryReader for SessionTelemetry {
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

struct BackendInner {
    store: SessionStore,
    subscribers: Vec<async_channel::Sender<BackendEvent>>,
    event_capacity: usize,
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// Thread-safe [`StudioBackendHandle`] implementation backed by [`SessionStore`],
/// atomic `<name>.isor/` folder persistence, and bounded `async_channel` broadcasts.
#[derive(Clone)]
pub struct SessionBackend {
    telemetry: Arc<SessionTelemetry>,
    next_turn_id: Arc<AtomicU64>,
    inner: Arc<Mutex<BackendInner>>,
}

/// Alias for [`SessionBackend`] matching handle-oriented callers.
pub type SessionBackendHandle = SessionBackend;

impl Default for SessionBackend {
    fn default() -> Self {
        Self::new(SessionState::default())
    }
}

impl SessionBackend {
    #[must_use]
    pub fn new(initial_state: SessionState) -> Self {
        Self::from_store(SessionStore::new(initial_state))
    }

    #[must_use]
    pub fn from_store(store: SessionStore) -> Self {
        let sample_rate = store.base_state().tempo_map().sample_rate();
        Self::with_config(
            store,
            DEFAULT_EVENT_CHANNEL_CAPACITY,
            Arc::new(SessionTelemetry::new(sample_rate)),
        )
    }

    #[must_use]
    pub fn with_config(
        store: SessionStore,
        event_capacity: usize,
        telemetry: Arc<SessionTelemetry>,
    ) -> Self {
        telemetry.set_playhead_samples(store.playhead_samples().as_u64());
        Self {
            telemetry,
            next_turn_id: Arc::new(AtomicU64::new(1)),
            inner: Arc::new(Mutex::new(BackendInner {
                store,
                subscribers: Vec::new(),
                event_capacity: event_capacity.max(1),
            })),
        }
    }

    /// Loads `<name>.isor/` from disk and initializes a ready [`SessionBackend`].
    pub fn open(project_dir: impl AsRef<Path>, sample_rate: u32) -> Result<Self, SessionError> {
        let dir = project_dir.as_ref();
        let loaded = load_isor_folder(dir, sample_rate)?;
        let mut store = SessionStore::new(loaded);
        let _ = store.mark_project_saved(dir.to_path_buf());
        Ok(Self::with_config(
            store,
            DEFAULT_EVENT_CHANNEL_CAPACITY,
            Arc::new(SessionTelemetry::new(sample_rate)),
        ))
    }

    #[must_use]
    pub fn session_telemetry(&self) -> &Arc<SessionTelemetry> {
        &self.telemetry
    }

    #[must_use]
    pub fn snapshot(&self) -> SessionViewSnapshot {
        lock_unpoisoned(&self.inner).store.snapshot()
    }

    #[must_use]
    pub fn base_state(&self) -> SessionState {
        lock_unpoisoned(&self.inner).store.base_state().clone()
    }

    #[must_use]
    pub fn active_state(&self) -> SessionState {
        lock_unpoisoned(&self.inner).store.active_state().clone()
    }

    #[must_use]
    pub fn subscriber_count(&self) -> usize {
        let mut guard = lock_unpoisoned(&self.inner);
        guard.subscribers.retain(|tx| !tx.is_closed());
        guard.subscribers.len()
    }

    fn collect_active_subscribers(inner: &mut BackendInner) -> Vec<async_channel::Sender<BackendEvent>> {
        inner.subscribers.retain(|tx| !tx.is_closed());
        inner.subscribers.clone()
    }

    fn broadcast_outside_lock(
        &self,
        senders: &[async_channel::Sender<BackendEvent>],
        event: BackendEvent,
    ) {
        let mut any_closed = false;
        for tx in senders {
            if matches!(
                tx.try_send(event.clone()),
                Err(async_channel::TrySendError::Closed(_))
            ) {
                any_closed = true;
            }
        }
        if any_closed {
            let mut guard = lock_unpoisoned(&self.inner);
            guard.subscribers.retain(|tx| !tx.is_closed());
        }
    }
}

impl StudioBackendHandle for SessionBackend {
    fn telemetry(&self) -> Arc<dyn RealtimeTelemetryReader> {
        Arc::clone(&self.telemetry) as Arc<dyn RealtimeTelemetryReader>
    }

    fn send_command(&self, cmd: ProjectCommand) -> Result<(), ProtocolError> {
        let (snapshot, senders) = match cmd {
            ProjectCommand::OpenProject { path } => {
                let sample_rate = self.telemetry.sample_rate();
                let loaded = load_isor_folder(&path, sample_rate)?;
                self.telemetry.set_playhead_samples(0);

                let mut guard = lock_unpoisoned(&self.inner);
                let snap = guard.store.install_opened_project(path, loaded);
                let subs = Self::collect_active_subscribers(&mut guard);
                (snap, subs)
            }
            ProjectCommand::SaveProject { path } => {
                let state_to_save = {
                    let guard = lock_unpoisoned(&self.inner);
                    guard.store.base_state().clone()
                };
                save_isor_folder(&path, &state_to_save)?;

                let mut guard = lock_unpoisoned(&self.inner);
                let snap = guard.store.mark_project_saved(path);
                let subs = Self::collect_active_subscribers(&mut guard);
                (snap, subs)
            }
            other => {
                let seek_pos = match &other {
                    ProjectCommand::Seek(pos) => Some(pos.as_u64()),
                    _ => None,
                };
                let mut guard = lock_unpoisoned(&self.inner);
                let snap = guard.store.apply_command(other)?;
                if let Some(samples) = seek_pos {
                    self.telemetry.set_playhead_samples(samples);
                }
                let subs = Self::collect_active_subscribers(&mut guard);
                (snap, subs)
            }
        };

        self.broadcast_outside_lock(&senders, BackendEvent::SnapshotUpdated(snapshot));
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

        let senders = {
            let mut guard = lock_unpoisoned(&self.inner);
            Self::collect_active_subscribers(&mut guard)
        };
        self.broadcast_outside_lock(&senders, BackendEvent::TurnStarted { turn_id, role });
        Ok(turn_id)
    }

    fn subscribe_events(&self) -> async_channel::Receiver<BackendEvent> {
        let mut guard = lock_unpoisoned(&self.inner);
        guard.subscribers.retain(|tx| !tx.is_closed());
        let (tx, rx) = async_channel::bounded(guard.event_capacity);
        let initial_snapshot = guard.store.snapshot();
        let _ = tx.try_send(BackendEvent::SnapshotUpdated(initial_snapshot));
        guard.subscribers.push(tx);
        rx
    }
}
