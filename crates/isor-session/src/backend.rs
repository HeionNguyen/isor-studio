use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use isor_core::{DEFAULT_SAMPLE_RATE, SamplePos};
use isor_protocol::{
    AbSlot, AtomicTelemetryBank, BackendEvent, CrewChatRequest, CrewRole,
    DEFAULT_EVENT_CHANNEL_CAPACITY, EngineBridge, EngineTelemetrySnapshot, LiveMidiMessage,
    MAX_TELEMETRY_TRACKS, ProjectCommand, ProtocolError, RealtimeTelemetryReader,
    SessionViewSnapshot, StereoPeakRms, StudioBackendHandle, TransportMeta, TurnId, async_channel,
};

use crate::error::SessionError;
use crate::persistence::{load_isor_folder, save_isor_folder};
use crate::state::{SessionState, SessionStore};

/// Maximum pre-allocated meter slots in [`SessionTelemetry`] (zero-alloc, wait-free atomic reads).
pub const SESSION_MAX_TRACK_METERS: usize = MAX_TELEMETRY_TRACKS;

/// Lock-free [`RealtimeTelemetryReader`] backed by [`AtomicTelemetryBank`] (or delegating to an
/// attached [`EngineBridge`] reader when running in engine-bridged mode).
pub struct SessionTelemetry {
    bank: AtomicTelemetryBank,
    bridge_reader: Option<Arc<dyn RealtimeTelemetryReader>>,
}

impl std::fmt::Debug for SessionTelemetry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionTelemetry")
            .field("snapshot", &self.snapshot())
            .field("has_bridge_reader", &self.bridge_reader.is_some())
            .finish()
    }
}

impl SessionTelemetry {
    #[must_use]
    pub fn new(sample_rate: u32) -> Self {
        Self {
            bank: AtomicTelemetryBank::new(sample_rate.max(1)),
            bridge_reader: None,
        }
    }

    #[must_use]
    pub fn with_bridge_reader(
        sample_rate: u32,
        bridge_reader: Arc<dyn RealtimeTelemetryReader>,
    ) -> Self {
        Self {
            bank: AtomicTelemetryBank::new(sample_rate.max(1)),
            bridge_reader: Some(bridge_reader),
        }
    }

    #[must_use]
    pub const fn bank(&self) -> &AtomicTelemetryBank {
        &self.bank
    }

    pub fn set_playhead_samples(&self, samples: u64) {
        self.bank.set_playhead_samples(samples);
    }

    pub fn set_sample_rate(&self, sample_rate: u32) {
        self.bank.set_sample_rate(sample_rate.max(1));
    }

    pub fn set_rt_playing(&self, playing: bool) {
        self.bank.set_rt_playing(playing);
    }

    pub fn set_rt_cpu_load_permille(&self, permille: u16) {
        self.bank.set_rt_cpu_load_permille(permille);
    }

    pub fn set_master_meter(&self, meter: StereoPeakRms) {
        self.bank.set_master_meter(meter);
    }

    pub fn set_track_meter(&self, index: usize, meter: StereoPeakRms) {
        self.bank.set_track_meter(index, meter);
    }

    pub fn set_track_meters(&self, meters: &[StereoPeakRms]) {
        let count = meters.len().min(SESSION_MAX_TRACK_METERS);
        self.bank.set_track_meters(&meters[..count]);
        for idx in count..SESSION_MAX_TRACK_METERS {
            self.bank.set_track_meter(idx, StereoPeakRms::SILENCE);
        }
    }

    pub fn record_midi_message(&self, message: LiveMidiMessage) {
        self.bank.record_midi_message(message);
    }

    pub fn set_midi_in_active(&self, active: bool) {
        self.bank.set_midi_in_active(active);
    }

    pub fn clear_midi_activity(&self) {
        self.bank.clear_midi_activity();
    }

    pub fn increment_xrun_count(&self) {
        self.bank.increment_xrun_count();
    }

    pub fn set_xrun_count(&self, count: u32) {
        self.bank.set_xrun_count(count);
    }

    #[must_use]
    pub fn active_live_note_count(&self) -> u32 {
        self.bank.active_live_note_count()
    }
}

impl Default for SessionTelemetry {
    fn default() -> Self {
        Self::new(DEFAULT_SAMPLE_RATE)
    }
}

impl RealtimeTelemetryReader for SessionTelemetry {
    fn playhead_samples(&self) -> u64 {
        match self.bridge_reader {
            Some(ref reader) => reader.playhead_samples(),
            None => self.bank.playhead_samples(),
        }
    }

    fn sample_rate(&self) -> u32 {
        match self.bridge_reader {
            Some(ref reader) => reader.sample_rate(),
            None => self.bank.sample_rate(),
        }
    }

    fn read_track_meters(&self, out: &mut [StereoPeakRms]) {
        match self.bridge_reader {
            Some(ref reader) => reader.read_track_meters(out),
            None => self.bank.read_track_meters(out),
        }
    }

    fn rt_cpu_load_permille(&self) -> u16 {
        match self.bridge_reader {
            Some(ref reader) => reader.rt_cpu_load_permille(),
            None => self.bank.rt_cpu_load_permille(),
        }
    }

    fn master_meter(&self) -> StereoPeakRms {
        match self.bridge_reader {
            Some(ref reader) => reader.master_meter(),
            None => self.bank.master_meter(),
        }
    }

    fn is_rt_playing(&self) -> bool {
        match self.bridge_reader {
            Some(ref reader) => reader.is_rt_playing(),
            None => self.bank.is_rt_playing(),
        }
    }

    fn midi_in_active(&self) -> bool {
        match self.bridge_reader {
            Some(ref reader) => reader.midi_in_active(),
            None => self.bank.midi_in_active(),
        }
    }

    fn midi_in_event_count(&self) -> u64 {
        match self.bridge_reader {
            Some(ref reader) => reader.midi_in_event_count(),
            None => self.bank.midi_in_event_count(),
        }
    }

    fn last_midi_message(&self) -> Option<LiveMidiMessage> {
        match self.bridge_reader {
            Some(ref reader) => reader.last_midi_message(),
            None => self.bank.last_midi_message(),
        }
    }

    fn xrun_count(&self) -> u32 {
        match self.bridge_reader {
            Some(ref reader) => reader.xrun_count(),
            None => self.bank.xrun_count(),
        }
    }

    fn snapshot(&self) -> EngineTelemetrySnapshot {
        match self.bridge_reader {
            Some(ref reader) => reader.snapshot(),
            None => self.bank.snapshot(),
        }
    }
}

struct BackendInner {
    store: SessionStore,
    subscribers: Vec<async_channel::Sender<BackendEvent>>,
    event_capacity: usize,
    open_epoch: u64,
}

#[derive(Default)]
struct EngineSyncPlan {
    graphs: Option<(SessionViewSnapshot, Option<SessionViewSnapshot>, AbSlot)>,
    transport: Option<(TransportMeta, Option<SamplePos>)>,
    ab_slot: Option<AbSlot>,
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// Thread-safe [`StudioBackendHandle`] implementation backed by [`SessionStore`],
/// atomic `<name>.isor/` folder persistence, bounded `async_channel` broadcasts,
/// and an optional decoupled [`EngineBridge`].
///
/// # Lock Hierarchy (Strict Acyclic Order)
///
/// `self.inner` -> `self.engine_sync_gate` -> `EngineBridge` (`AudioEngine.control`).
///
/// `self.inner` MUST NEVER be acquired while holding `self.engine_sync_gate`.
/// When committing a state, transport, or A/B mutation (`OpenProject` or general
/// `ProjectCommand`), `self.engine_sync_gate` is acquired *while still holding* `self.inner`
/// so concurrent mutators serialize in strict `revision_id` FIFO order, and `self.inner` is
/// dropped immediately before `execute_engine_sync` so `SendLiveMidi`, `snapshot()`, and
/// `subscribe_events()` never wait on graph compilation.
#[derive(Clone)]
pub struct SessionBackend {
    telemetry: Arc<SessionTelemetry>,
    engine_bridge: Option<Arc<dyn EngineBridge>>,
    engine_sync_gate: Arc<Mutex<()>>,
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
    pub fn with_engine_bridge(
        initial_state: SessionState,
        engine_bridge: Arc<dyn EngineBridge>,
    ) -> Self {
        Self::from_store_with_engine_bridge(SessionStore::new(initial_state), engine_bridge)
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
    pub fn from_store_with_engine_bridge(
        store: SessionStore,
        engine_bridge: Arc<dyn EngineBridge>,
    ) -> Self {
        let sample_rate = engine_bridge.telemetry().sample_rate().max(1);
        let telemetry = Arc::new(SessionTelemetry::with_bridge_reader(
            sample_rate,
            engine_bridge.telemetry(),
        ));
        Self::with_config_and_engine_bridge(
            store,
            DEFAULT_EVENT_CHANNEL_CAPACITY,
            telemetry,
            Some(engine_bridge),
        )
    }

    #[must_use]
    pub fn with_config(
        store: SessionStore,
        event_capacity: usize,
        telemetry: Arc<SessionTelemetry>,
    ) -> Self {
        Self::with_config_and_engine_bridge(store, event_capacity, telemetry, None)
    }

    #[must_use]
    pub fn with_config_and_engine_bridge(
        store: SessionStore,
        event_capacity: usize,
        telemetry: Arc<SessionTelemetry>,
        engine_bridge: Option<Arc<dyn EngineBridge>>,
    ) -> Self {
        let initial_playhead = store.playhead_samples();
        let initial_playing = store.is_playing();
        telemetry.set_playhead_samples(initial_playhead.as_u64());
        telemetry.set_rt_playing(initial_playing);

        let engine_sync_gate = Arc::new(Mutex::new(()));

        if let Some(ref bridge) = engine_bridge {
            let _sync_guard = lock_unpoisoned(&engine_sync_gate);
            let base_snap = store.base_snapshot();
            let preview_snap = store.preview_snapshot();
            let active_slot = store.active_ab_slot();
            let active_snap = store.snapshot();
            let _ = bridge.sync_session_graphs(&base_snap, preview_snap.as_ref(), active_slot);
            let _ = bridge.apply_transport(&active_snap.transport, Some(initial_playhead));
        }

        Self {
            telemetry,
            engine_bridge,
            engine_sync_gate,
            next_turn_id: Arc::new(AtomicU64::new(1)),
            inner: Arc::new(Mutex::new(BackendInner {
                store,
                subscribers: Vec::new(),
                event_capacity: event_capacity.max(1),
                open_epoch: 0,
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

    /// Loads `<name>.isor/` from disk and attaches an [`EngineBridge`], syncing initial graphs and transport.
    pub fn open_with_engine_bridge(
        project_dir: impl AsRef<Path>,
        engine_bridge: Arc<dyn EngineBridge>,
    ) -> Result<Self, SessionError> {
        let dir = project_dir.as_ref();
        let sample_rate = engine_bridge.telemetry().sample_rate().max(1);
        let loaded = load_isor_folder(dir, sample_rate)?;
        let mut store = SessionStore::new(loaded);
        let _ = store.mark_project_saved(dir.to_path_buf());
        Ok(Self::from_store_with_engine_bridge(store, engine_bridge))
    }

    #[must_use]
    pub const fn session_telemetry(&self) -> &Arc<SessionTelemetry> {
        &self.telemetry
    }

    #[must_use]
    pub const fn engine_bridge(&self) -> Option<&Arc<dyn EngineBridge>> {
        self.engine_bridge.as_ref()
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

    fn broadcast(inner: &mut BackendInner, event: BackendEvent) {
        inner
            .subscribers
            .retain(|tx| tx.force_send(event.clone()).is_ok());
    }

    fn execute_engine_sync(&self, plan: EngineSyncPlan) -> Result<(), ProtocolError> {
        let Some(ref bridge) = self.engine_bridge else {
            return Ok(());
        };
        if let Some((base_snap, preview_snap, active_slot)) = plan.graphs {
            bridge.sync_session_graphs(&base_snap, preview_snap.as_ref(), active_slot)?;
        }
        if let Some((transport, seek)) = plan.transport {
            bridge.apply_transport(&transport, seek)?;
        }
        if let Some(slot) = plan.ab_slot {
            bridge.set_active_ab_slot(slot)?;
        }
        Ok(())
    }
}

impl StudioBackendHandle for SessionBackend {
    fn telemetry(&self) -> Arc<dyn RealtimeTelemetryReader> {
        match self.engine_bridge {
            Some(ref bridge) => bridge.telemetry(),
            None => Arc::clone(&self.telemetry) as Arc<dyn RealtimeTelemetryReader>,
        }
    }

    fn send_command(&self, cmd: ProjectCommand) -> Result<(), ProtocolError> {
        match cmd {
            ProjectCommand::SendLiveMidi {
                target_track_id,
                message,
                source,
            } => {
                let target_track_index = {
                    let guard = lock_unpoisoned(&self.inner);
                    guard
                        .store
                        .resolve_live_midi_track(target_track_id.as_ref(), message)?
                };

                // Single-count MIDI telemetry invariant:
                // When bridged, `bridge.send_live_midi` records onto the active `EngineBridge`
                // telemetry bank; when standalone, record directly onto `self.telemetry`.
                if let Some(ref bridge) = self.engine_bridge {
                    bridge.send_live_midi(
                        target_track_id.as_ref(),
                        target_track_index,
                        message,
                        source,
                    )?;
                } else {
                    self.telemetry.record_midi_message(message);
                }
                return Ok(());
            }
            ProjectCommand::OpenProject { path } => {
                let sample_rate = self.telemetry().sample_rate().max(1);
                let loaded = load_isor_folder(&path, sample_rate)?;

                let (plan, sync_guard) = {
                    let mut guard = lock_unpoisoned(&self.inner);
                    guard.open_epoch = guard.open_epoch.wrapping_add(1);
                    if self.engine_bridge.is_none() {
                        self.telemetry.set_playhead_samples(0);
                        self.telemetry.set_rt_playing(false);
                    }
                    let snap = guard.store.install_opened_project(path, loaded);
                    let sync_plan = if self.engine_bridge.is_some() {
                        EngineSyncPlan {
                            graphs: Some((
                                guard.store.base_snapshot(),
                                guard.store.preview_snapshot(),
                                guard.store.active_ab_slot(),
                            )),
                            transport: Some((snap.transport.clone(), Some(SamplePos::ZERO))),
                            ab_slot: None,
                        }
                    } else {
                        EngineSyncPlan::default()
                    };
                    Self::broadcast(&mut guard, BackendEvent::SnapshotUpdated(snap));
                    let sync_guard = self
                        .engine_bridge
                        .as_ref()
                        .map(|_| lock_unpoisoned(&self.engine_sync_gate));
                    (sync_plan, sync_guard)
                };
                let sync_res = self.execute_engine_sync(plan);
                drop(sync_guard);
                sync_res?;
            }
            ProjectCommand::SaveProject { path } => {
                let (state_to_save, captured_epoch) = {
                    let guard = lock_unpoisoned(&self.inner);
                    (guard.store.base_state().clone(), guard.open_epoch)
                };
                save_isor_folder(&path, &state_to_save)?;

                let mut guard = lock_unpoisoned(&self.inner);
                if guard.open_epoch == captured_epoch {
                    let snap = guard.store.mark_project_saved(path);
                    Self::broadcast(&mut guard, BackendEvent::SnapshotUpdated(snap));
                }
            }
            other => {
                let (plan, sync_guard) = {
                    let mut guard = lock_unpoisoned(&self.inner);
                    let sync_kind = classify_command(&other);
                    let snap = guard.store.apply_command(other)?;

                    if self.engine_bridge.is_none() {
                        if let Some(pos) = sync_kind.seek_pos {
                            self.telemetry.set_playhead_samples(pos.as_u64());
                        }
                        if sync_kind.updates_transport {
                            self.telemetry.set_rt_playing(snap.transport.is_playing);
                        }
                    }

                    let sync_plan = if self.engine_bridge.is_some() {
                        EngineSyncPlan {
                            graphs: if sync_kind.updates_graphs {
                                Some((
                                    guard.store.base_snapshot(),
                                    guard.store.preview_snapshot(),
                                    guard.store.active_ab_slot(),
                                ))
                            } else {
                                None
                            },
                            transport: if sync_kind.updates_transport {
                                Some((snap.transport.clone(), sync_kind.seek_pos))
                            } else {
                                None
                            },
                            ab_slot: if sync_kind.updates_ab_slot {
                                Some(snap.active_ab_slot)
                            } else {
                                None
                            },
                        }
                    } else {
                        EngineSyncPlan::default()
                    };

                    Self::broadcast(&mut guard, BackendEvent::SnapshotUpdated(snap));
                    let sync_guard = self
                        .engine_bridge
                        .as_ref()
                        .map(|_| lock_unpoisoned(&self.engine_sync_gate));
                    (sync_plan, sync_guard)
                };
                let sync_res = self.execute_engine_sync(plan);
                drop(sync_guard);
                sync_res?;
            }
        }

        Ok(())
    }

    fn submit_chat_turn(&self, req: CrewChatRequest) -> Result<TurnId, ProtocolError> {
        if req.prompt.trim().is_empty() {
            return Err(ProtocolError::InvalidCommand(
                "chat prompt must not be empty".to_owned(),
            ));
        }
        let role = req.explicit_target.unwrap_or(CrewRole::Producer);

        let mut guard = lock_unpoisoned(&self.inner);
        let turn_id = TurnId(self.next_turn_id.fetch_add(1, Ordering::Relaxed));
        Self::broadcast(&mut guard, BackendEvent::TurnStarted { turn_id, role });
        Ok(turn_id)
    }

    fn subscribe_events(&self) -> async_channel::Receiver<BackendEvent> {
        let mut guard = lock_unpoisoned(&self.inner);
        guard.subscribers.retain(|tx| !tx.is_closed());
        let (tx, rx) = async_channel::bounded(guard.event_capacity);
        let initial_snapshot = guard.store.snapshot();
        let _ = tx.force_send(BackendEvent::SnapshotUpdated(initial_snapshot));
        guard.subscribers.push(tx);
        rx
    }
}

#[derive(Copy, Clone)]
struct CommandSyncFlags {
    updates_graphs: bool,
    updates_transport: bool,
    updates_ab_slot: bool,
    seek_pos: Option<SamplePos>,
}

fn classify_command(cmd: &ProjectCommand) -> CommandSyncFlags {
    match *cmd {
        ProjectCommand::SetPlaying(_) => CommandSyncFlags {
            updates_graphs: false,
            updates_transport: true,
            updates_ab_slot: false,
            seek_pos: None,
        },
        ProjectCommand::Seek(pos) => CommandSyncFlags {
            updates_graphs: false,
            updates_transport: true,
            updates_ab_slot: false,
            seek_pos: Some(pos),
        },
        ProjectCommand::SetBpm(_)
        | ProjectCommand::SetTimeSignature(_)
        | ProjectCommand::SetLoopRange(_) => CommandSyncFlags {
            updates_graphs: true,
            updates_transport: true,
            updates_ab_slot: false,
            seek_pos: None,
        },
        ProjectCommand::SetAbSlot(_) | ProjectCommand::ToggleAbSlot => CommandSyncFlags {
            updates_graphs: false,
            updates_transport: false,
            updates_ab_slot: true,
            seek_pos: None,
        },
        ProjectCommand::BeginPreview { .. }
        | ProjectCommand::AcceptPreview
        | ProjectCommand::RevertPreview => CommandSyncFlags {
            updates_graphs: true,
            updates_transport: false,
            updates_ab_slot: true,
            seek_pos: None,
        },
        ProjectCommand::SendLiveMidi { .. } | ProjectCommand::SaveProject { .. } => {
            CommandSyncFlags {
                updates_graphs: false,
                updates_transport: false,
                updates_ab_slot: false,
                seek_pos: None,
            }
        }
        _ => CommandSyncFlags {
            updates_graphs: true,
            updates_transport: false,
            updates_ab_slot: false,
            seek_pos: None,
        },
    }
}
