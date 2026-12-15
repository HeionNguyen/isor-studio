use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use isor_core::{DEFAULT_SAMPLE_RATE, RevisionId, SamplePos};
use isor_protocol::{
    AbSlot, AcpHarnessKind, ActionPill, ActionPillId, ActionPillTarget, AtomicTelemetryBank,
    AudioClipSnapshot, BackendEvent, CrewChatRequest, CrewRole, CrewTurnEvent,
    DEFAULT_EVENT_CHANNEL_CAPACITY, DecodedAudioBuffer, EngineBridge, EngineTelemetrySnapshot,
    ExportFormat, ExportJob, FormatError, ImportJob, JobId, JobKind, JobProgress, JobStage,
    JobStatus, LiveMidiMessage, MAX_TELEMETRY_TRACKS, McpMutationResult, McpToolId,
    PreviewAcousticUpdate, ProjectCommand, ProtocolError, QuickChoicePrompt, QuickChoiceReply,
    RealtimeTelemetryReader, SampleAuditionState, SampleCatalogState, SampleSearchResponse,
    SessionViewSnapshot, SieveAcousticAlert, StereoPeakRms, StudioBackendHandle, TransportMeta,
    TurnId, async_channel, format_stem_filename, validate_role_isor_write_path,
};

use crate::error::SessionError;
use crate::media::{
    compute_export_window, decode_audio_bytes_to_planar_f32, encode_flac_24bit_stereo,
    encode_wav_stereo, export_session_to_smf_format1, import_audio_file, import_smf_bytes_to_clip,
    resample_planar_f32,
};
use crate::persistence::{
    atomic_write_file, load_isor_folder, persist_audio_asset_to_project, save_isor_folder,
    stage_role_preview_state,
};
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

/// Maximum non-terminal `JobProgressUpdated` milestones emitted per job (reserving slot 25 for terminal status).
const MAX_NON_TERMINAL_JOB_UPDATES: usize = 24;

/// Maximum bounded ring capacity for recorded standalone crew/turn events in [`SessionBackend`].
const MAX_RECORDED_CREW_EVENTS: usize = 4096;

struct ActiveJobEntry {
    cancelled: Arc<AtomicBool>,
}

struct ActiveJobGuard<'a> {
    backend: &'a SessionBackend,
    job_id: JobId,
}

impl<'a> ActiveJobGuard<'a> {
    const fn new(backend: &'a SessionBackend, job_id: JobId) -> Self {
        Self { backend, job_id }
    }
}

impl Drop for ActiveJobGuard<'_> {
    fn drop(&mut self) {
        self.backend.unregister_active_job(self.job_id);
    }
}

struct BackendInner {
    store: SessionStore,
    subscribers: Vec<async_channel::Sender<BackendEvent>>,
    event_capacity: usize,
    open_epoch: u64,
    active_jobs: BTreeMap<JobId, ActiveJobEntry>,
    action_pills: Vec<ActionPill>,
    quick_choices: Vec<QuickChoicePrompt>,
    quick_choice_replies: VecDeque<QuickChoiceReply>,
    cancelled_turns: VecDeque<Option<TurnId>>,
    crew_turn_events: VecDeque<CrewTurnEvent>,
    latest_acoustic_alerts: Option<(RevisionId, Vec<SieveAcousticAlert>)>,
    audition_state: SampleAuditionState,
    last_audition_seq: u64,
}

/// Atomic state, Action Pill metadata, and optional role-scoped staging path returned by a
/// preview mutation closure inside [`SessionBackend::apply_preview_mutation`].
#[derive(Clone, Debug)]
pub struct PreviewMutationPlan<T> {
    pub next_state: SessionState,
    pub summary: String,
    pub target: ActionPillTarget,
    pub staged_rel_path: Option<String>,
    pub output: T,
}

struct JobProgressThrottler {
    job_id: JobId,
    kind: JobKind,
    emitted_non_terminal: usize,
    last_stage: Option<JobStage>,
    last_fraction: f32,
}

impl JobProgressThrottler {
    const fn new(job_id: JobId, kind: JobKind) -> Self {
        Self {
            job_id,
            kind,
            emitted_non_terminal: 0,
            last_stage: None,
            last_fraction: -1.0,
        }
    }

    fn emit_running(
        &mut self,
        backend: &SessionBackend,
        stage: JobStage,
        completed_units: u64,
        total_units: u64,
        fraction: f32,
        message: impl Into<Arc<str>>,
    ) {
        if self.emitted_non_terminal >= MAX_NON_TERMINAL_JOB_UPDATES {
            return;
        }
        let clamped_frac = if fraction.is_finite() {
            fraction.clamp(0.0, 0.99)
        } else {
            0.0
        };
        let stage_changed = self.last_stage != Some(stage);
        let frac_advanced = (clamped_frac - self.last_fraction) >= 0.05;
        if self.emitted_non_terminal > 0 && !stage_changed && !frac_advanced {
            return;
        }
        let safe_total = total_units.max(1);
        let safe_done = completed_units.min(safe_total);
        if let Ok(progress) = JobProgress::new(
            self.job_id,
            self.kind,
            JobStatus::Running,
            stage,
            safe_done,
            safe_total,
            clamped_frac,
            message,
            Vec::new(),
        ) {
            self.emitted_non_terminal += 1;
            self.last_stage = Some(stage);
            self.last_fraction = clamped_frac;
            backend.broadcast_event(BackendEvent::JobProgressUpdated(progress));
        }
    }

    fn emit_terminal(
        &self,
        backend: &SessionBackend,
        status: JobStatus,
        stage: JobStage,
        message: impl Into<Arc<str>>,
        output_paths: Vec<PathBuf>,
    ) {
        let (done, total, frac) = if status == JobStatus::Completed {
            (100_u64, 100_u64, 1.0_f32)
        } else {
            (0_u64, 100_u64, 0.0_f32)
        };
        if let Ok(progress) = JobProgress::new(
            self.job_id,
            self.kind,
            status,
            stage,
            done,
            total,
            frac,
            message,
            output_paths,
        ) {
            backend.broadcast_event(BackendEvent::JobProgressUpdated(progress));
        }
    }
}

#[derive(Default)]
struct EngineSyncPlan {
    graphs: Option<(SessionViewSnapshot, Option<SessionViewSnapshot>, AbSlot)>,
    transport: Option<(TransportMeta, Option<SamplePos>)>,
    ab_slot: Option<AbSlot>,
}

type SyncCommitPlan<'a> = Option<(EngineSyncPlan, Option<std::sync::MutexGuard<'a, ()>>)>;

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
    next_action_pill_id: Arc<AtomicU64>,
    next_audition_seq: Arc<AtomicU64>,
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
            next_action_pill_id: Arc::new(AtomicU64::new(1)),
            next_audition_seq: Arc::new(AtomicU64::new(0)),
            inner: Arc::new(Mutex::new(BackendInner {
                store,
                subscribers: Vec::new(),
                event_capacity: event_capacity.max(1),
                open_epoch: 0,
                active_jobs: BTreeMap::new(),
                action_pills: Vec::new(),
                quick_choices: Vec::new(),
                quick_choice_replies: VecDeque::new(),
                cancelled_turns: VecDeque::new(),
                crew_turn_events: VecDeque::new(),
                latest_acoustic_alerts: None,
                audition_state: SampleAuditionState::stopped(),
                last_audition_seq: 0,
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
    pub fn preview_state(&self) -> Option<SessionState> {
        lock_unpoisoned(&self.inner)
            .store
            .preview_branch()
            .map(|branch| branch.state().clone())
    }

    /// Atomically reads `(preview_or_base_state, revision_id, has_pending_preview)`.
    #[must_use]
    pub fn preview_or_base_state(&self) -> (SessionState, RevisionId, bool) {
        let guard = lock_unpoisoned(&self.inner);
        (
            guard.store.preview_or_base_state().clone(),
            guard.store.revision_id(),
            guard.store.has_pending_preview(),
        )
    }

    /// Atomically reads `(preview_or_base_state, base_state_if_preview_active, revision_id, has_pending_preview)`
    /// under a single short lock so offline acoustic analysis can compare `PreviewB` against `OriginalA`
    /// after releasing `self.inner`.
    #[must_use]
    pub fn preview_and_base_states(
        &self,
    ) -> (SessionState, Option<SessionState>, RevisionId, bool) {
        let guard = lock_unpoisoned(&self.inner);
        let has_pending_preview = guard.store.has_pending_preview();
        let active = guard.store.preview_or_base_state().clone();
        let base = if has_pending_preview {
            Some(guard.store.base_state().clone())
        } else {
            None
        };
        (active, base, guard.store.revision_id(), has_pending_preview)
    }

    #[must_use]
    pub fn project_path(&self) -> Option<PathBuf> {
        lock_unpoisoned(&self.inner)
            .store
            .project_path()
            .map(Path::to_path_buf)
    }

    /// Allocates the next monotonic [`ActionPillId`] (`>= 1`).
    #[must_use]
    pub fn next_action_pill_id(&self) -> ActionPillId {
        let raw = self
            .next_action_pill_id
            .fetch_add(1, Ordering::Relaxed)
            .max(1);
        ActionPillId::new(raw).unwrap_or(ActionPillId::FIRST)
    }

    /// Records `pill` and broadcasts [`BackendEvent::ActionPillAdded`] via `force_send` inside the state lock.
    pub fn emit_action_pill(&self, pill: ActionPill) {
        let mut guard = lock_unpoisoned(&self.inner);
        guard.action_pills.push(pill.clone());
        Self::broadcast(&mut guard, BackendEvent::ActionPillAdded(pill));
    }

    /// Records `prompt` and broadcasts [`BackendEvent::QuickChoicesReported`] via `force_send` inside the state lock.
    pub fn emit_quick_choices(&self, prompt: QuickChoicePrompt) {
        let mut guard = lock_unpoisoned(&self.inner);
        guard.quick_choices.push(prompt.clone());
        Self::broadcast(&mut guard, BackendEvent::QuickChoicesReported(prompt));
    }

    #[must_use]
    pub fn recorded_action_pills(&self) -> Vec<ActionPill> {
        lock_unpoisoned(&self.inner).action_pills.clone()
    }

    #[must_use]
    pub fn recorded_quick_choices(&self) -> Vec<QuickChoicePrompt> {
        lock_unpoisoned(&self.inner).quick_choices.clone()
    }

    /// Allocates the next monotonic [`TurnId`] (`>= 1`).
    #[must_use]
    pub fn allocate_turn_id(&self) -> TurnId {
        let raw = self.next_turn_id.fetch_add(1, Ordering::Relaxed).max(1);
        TurnId::new(raw)
    }

    /// Returns the currently selected [`AcpHarnessKind`] (defaults to [`AcpHarnessKind::AgyAcp`]).
    #[must_use]
    pub fn selected_harness(&self) -> AcpHarnessKind {
        lock_unpoisoned(&self.inner).store.selected_harness()
    }

    /// Records `event` and broadcasts [`BackendEvent::CrewTurn`] via `force_send` inside the state lock.
    pub fn emit_crew_turn_event(&self, event: CrewTurnEvent) {
        let mut guard = lock_unpoisoned(&self.inner);
        if guard.crew_turn_events.len() >= MAX_RECORDED_CREW_EVENTS {
            let _ = guard.crew_turn_events.pop_front();
        }
        guard.crew_turn_events.push_back(event.clone());
        Self::broadcast(&mut guard, BackendEvent::CrewTurn(event));
    }

    /// Updates the selected [`AcpHarnessKind`] and broadcasts [`BackendEvent::HarnessSelected`]
    /// via `force_send` inside the state lock.
    pub fn emit_harness_selected(&self, harness: AcpHarnessKind) {
        let mut guard = lock_unpoisoned(&self.inner);
        guard.store.set_selected_harness(harness);
        Self::broadcast(&mut guard, BackendEvent::HarnessSelected(harness));
    }

    /// Broadcasts [`BackendEvent::TurnStarted`] via `force_send` inside the state lock.
    pub fn emit_turn_started(&self, turn_id: TurnId, role: CrewRole) {
        let mut guard = lock_unpoisoned(&self.inner);
        Self::broadcast(&mut guard, BackendEvent::TurnStarted { turn_id, role });
    }

    /// Broadcasts [`BackendEvent::TurnCompleted`] via `force_send` inside the state lock.
    pub fn emit_turn_completed(&self, turn_id: TurnId) {
        let mut guard = lock_unpoisoned(&self.inner);
        Self::broadcast(&mut guard, BackendEvent::TurnCompleted { turn_id });
    }

    /// Returns the most recently broadcast one-shot [`SampleAuditionState`].
    #[must_use]
    pub fn sample_audition_state(&self) -> SampleAuditionState {
        lock_unpoisoned(&self.inner).audition_state.clone()
    }

    /// Broadcasts [`BackendEvent::SampleCatalogUpdated`] via `force_send` inside the state lock.
    pub fn emit_sample_catalog_updated(&self, state: SampleCatalogState) {
        let mut guard = lock_unpoisoned(&self.inner);
        Self::broadcast(&mut guard, BackendEvent::SampleCatalogUpdated(state));
    }

    /// Broadcasts [`BackendEvent::SampleSearchResults`] via `force_send` inside the state lock.
    pub fn emit_sample_search_results(&self, response: SampleSearchResponse) {
        let mut guard = lock_unpoisoned(&self.inner);
        Self::broadcast(&mut guard, BackendEvent::SampleSearchResults(response));
    }

    /// Updates tracked audition state and broadcasts [`BackendEvent::SampleAuditionStateChanged`]
    /// via `force_send` inside the state lock, advancing the monotonic audition sequence watermark
    /// so in-flight older audition commands cannot clobber this state.
    pub fn emit_sample_audition_state(&self, state: SampleAuditionState) {
        let mut guard = lock_unpoisoned(&self.inner);
        let audition_seq = self.allocate_audition_seq();
        guard.last_audition_seq = guard.last_audition_seq.max(audition_seq);
        guard.audition_state = state.clone();
        Self::broadcast(&mut guard, BackendEvent::SampleAuditionStateChanged(state));
    }

    #[must_use]
    pub fn recorded_quick_choice_replies(&self) -> Vec<QuickChoiceReply> {
        lock_unpoisoned(&self.inner)
            .quick_choice_replies
            .iter()
            .cloned()
            .collect()
    }

    #[must_use]
    pub fn cancelled_turn_ids(&self) -> Vec<Option<TurnId>> {
        lock_unpoisoned(&self.inner)
            .cancelled_turns
            .iter()
            .copied()
            .collect()
    }

    #[must_use]
    pub fn recorded_crew_turn_events(&self) -> Vec<CrewTurnEvent> {
        lock_unpoisoned(&self.inner)
            .crew_turn_events
            .iter()
            .cloned()
            .collect()
    }

    /// Updates acoustic metrics on the active [`PreviewBranch`] and broadcasts `BackendEvent::SnapshotUpdated`.
    pub fn set_preview_acoustic_metrics(
        &self,
        integrated_lufs: Option<f32>,
        true_peak_dbtp: Option<f32>,
        clipped_samples: u64,
    ) -> Result<(), ProtocolError> {
        let mut guard = lock_unpoisoned(&self.inner);
        let snap = guard.store.set_preview_acoustic_metrics(
            integrated_lufs,
            true_peak_dbtp,
            clipped_samples,
        )?;
        guard.latest_acoustic_alerts = None;
        Self::broadcast(&mut guard, BackendEvent::SnapshotUpdated(snap));
        Ok(())
    }

    /// Updates acoustic metrics on the active [`PreviewBranch`] if one is pending, returning `Ok(false)` otherwise.
    pub fn update_preview_acoustic_metrics_if_active(
        &self,
        integrated_lufs: Option<f32>,
        true_peak_dbtp: Option<f32>,
        clipped_samples: u64,
    ) -> Result<bool, ProtocolError> {
        let mut guard = lock_unpoisoned(&self.inner);
        if let Some(snap) = guard.store.update_preview_acoustic_metrics_if_active(
            integrated_lufs,
            true_peak_dbtp,
            clipped_samples,
        )? {
            guard.latest_acoustic_alerts = None;
            Self::broadcast(&mut guard, BackendEvent::SnapshotUpdated(snap));
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Applies a validated [`PreviewAcousticUpdate`] to the active [`PreviewBranch`] and
    /// broadcasts `BackendEvent::SnapshotUpdated`.
    pub fn set_preview_acoustic_update(
        &self,
        update: PreviewAcousticUpdate,
    ) -> Result<(), ProtocolError> {
        let mut guard = lock_unpoisoned(&self.inner);
        let snap = guard.store.set_preview_acoustic_update(update)?;
        guard.latest_acoustic_alerts = None;
        Self::broadcast(&mut guard, BackendEvent::SnapshotUpdated(snap));
        Ok(())
    }

    /// Applies a validated [`PreviewAcousticUpdate`] if a [`PreviewBranch`] is pending,
    /// returning `Ok(false)` otherwise.
    pub fn update_preview_acoustic_update_if_active(
        &self,
        update: PreviewAcousticUpdate,
    ) -> Result<bool, ProtocolError> {
        let mut guard = lock_unpoisoned(&self.inner);
        if let Some(snap) = guard
            .store
            .update_preview_acoustic_update_if_active(update)?
        {
            guard.latest_acoustic_alerts = None;
            Self::broadcast(&mut guard, BackendEvent::SnapshotUpdated(snap));
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Atomically commits offline acoustic analysis results for `expected_revision`.
    ///
    /// - Validates `preview_update` (if present) and every alert before acquiring `self.inner`.
    /// - If a concurrent mutation already advanced `revision_id` past `expected_revision`,
    ///   returns `Ok(false)` without overwriting newer state or alerts.
    /// - If `preview_update` is `Some(upd)` and a preview branch is active, applies `upd`
    ///   (advancing `revision_id` to `new_rev`), broadcasts `BackendEvent::SnapshotUpdated`
    ///   via `force_send`, caches `latest_acoustic_alerts` at `new_rev`, and returns `Ok(true)`.
    /// - Otherwise (no preview active or `preview_update` is `None`), caches `latest_acoustic_alerts`
    ///   at `expected_revision` and returns `Ok(true)`.
    pub fn record_acoustic_analysis_result(
        &self,
        expected_revision: RevisionId,
        preview_update: Option<PreviewAcousticUpdate>,
        alerts: Vec<SieveAcousticAlert>,
    ) -> Result<bool, ProtocolError> {
        let normalized_update = preview_update
            .map(PreviewAcousticUpdate::normalized)
            .transpose()?;
        for alert in &alerts {
            alert.validate()?;
        }

        let mut guard = lock_unpoisoned(&self.inner);
        let current_rev = guard.store.revision_id();
        if current_rev != expected_revision {
            return Ok(false);
        }

        if let Some(upd) = normalized_update
            && guard.store.has_pending_preview()
        {
            let snap = guard.store.set_preview_acoustic_update(upd)?;
            let new_rev = snap.revision_id;
            guard.latest_acoustic_alerts = Some((new_rev, alerts));
            Self::broadcast(&mut guard, BackendEvent::SnapshotUpdated(snap));
            return Ok(true);
        }

        guard.latest_acoustic_alerts = Some((current_rev, alerts));
        Ok(true)
    }

    /// Returns cached acoustic alerts only when their bound `RevisionId` matches the current
    /// session revision, preventing stale alerts from leaking across mutations.
    #[must_use]
    pub fn latest_acoustic_alerts(&self) -> Vec<SieveAcousticAlert> {
        let guard = lock_unpoisoned(&self.inner);
        let current_rev = guard.store.revision_id();
        match guard.latest_acoustic_alerts {
            Some((rev, ref alerts)) if rev == current_rev => alerts.clone(),
            _ => Vec::new(),
        }
    }

    /// Caches acoustic alerts for the current session revision (for deterministic tests and direct updates).
    pub fn set_latest_acoustic_alerts_for_current_revision(&self, alerts: Vec<SieveAcousticAlert>) {
        let mut guard = lock_unpoisoned(&self.inner);
        let rev = guard.store.revision_id();
        guard.latest_acoustic_alerts = Some((rev, alerts));
    }

    /// Executes a Studio Crew preview mutation inside a single synchronous critical section:
    ///
    /// - Enforces tool-to-role permissions and disjoint `.isor/` write-path ownership.
    /// - Forks `PreviewBranch` from `base_state` if none exists and mutates ONLY `preview.state`
    ///   (never mutating `base_state` or pushing `undo_stack`, switching `active_ab_slot` to `PreviewB`).
    /// - Stages role-owned drafts exclusively under `<project_path>/.isor-cache/preview/<rel_path>` when open.
    /// - Broadcasts `BackendEvent::SnapshotUpdated` and `BackendEvent::ActionPillAdded` via `force_send`
    ///   inside `self.inner`, acquires `self.engine_sync_gate`, drops `self.inner`, and syncs `EngineBridge`.
    pub fn apply_preview_mutation<M, T>(
        &self,
        role: CrewRole,
        tool: McpToolId,
        turn_id: Option<TurnId>,
        mutator: M,
    ) -> Result<(McpMutationResult, T), ProtocolError>
    where
        M: FnOnce(&SessionState) -> Result<PreviewMutationPlan<T>, ProtocolError>,
    {
        if !tool.is_allowed_for(role) {
            return Err(ProtocolError::PermissionDenied {
                role,
                target: tool.as_str().to_owned(),
                reason: format!(
                    "role {} is not permitted to invoke '{}'",
                    role.mention_tag(),
                    tool.as_str()
                ),
            });
        }

        let ((mutation_result, output), plan, sync_guard) = {
            let mut guard = lock_unpoisoned(&self.inner);
            let project_dir = guard.store.project_path().map(Path::to_path_buf);

            // Inspect preview/base state and run domain mutator + path validation before committing to store.
            let plan_out = mutator(guard.store.preview_or_base_state())?;
            if let Some(ref rel_path) = plan_out.staged_rel_path {
                validate_role_isor_write_path(role, rel_path)?;
            }

            let PreviewMutationPlan {
                next_state,
                summary,
                target,
                staged_rel_path,
                output,
            } = plan_out;

            let pill_id = self.next_action_pill_id();
            let summary_for_store: Arc<str> = Arc::from(summary.trim());
            let (snap, preview_rev, staged_file_recorded) =
                guard
                    .store
                    .mutate_preview_state(summary_for_store, |_, next_rev| {
                        let staged = match (project_dir.as_deref(), staged_rel_path.as_deref()) {
                            (Some(dir), Some(rel)) => {
                                let _ = stage_role_preview_state(dir, role, rel, &next_state)?;
                                Some(rel.to_owned())
                            }
                            _ => None,
                        };
                        let _ = next_rev;
                        Ok((next_state, staged))
                    })?;

            let pill = ActionPill::new(
                pill_id,
                turn_id,
                role,
                tool,
                summary.as_str(),
                target,
                Some(preview_rev),
            )?;
            let mutation_res = McpMutationResult::new(
                tool,
                role,
                preview_rev,
                summary,
                pill.clone(),
                staged_file_recorded,
            )?;

            guard.latest_acoustic_alerts = None;
            guard.action_pills.push(pill.clone());
            let sync_plan = if self.engine_bridge.is_some() {
                EngineSyncPlan {
                    graphs: Some((
                        guard.store.base_snapshot(),
                        guard.store.preview_snapshot(),
                        guard.store.active_ab_slot(),
                    )),
                    transport: Some((snap.transport.clone(), None)),
                    ab_slot: Some(snap.active_ab_slot),
                }
            } else {
                EngineSyncPlan::default()
            };

            Self::broadcast(&mut guard, BackendEvent::SnapshotUpdated(snap));
            Self::broadcast(&mut guard, BackendEvent::ActionPillAdded(pill));
            let sync_guard = self
                .engine_bridge
                .as_ref()
                .map(|_| lock_unpoisoned(&self.engine_sync_gate));
            ((mutation_res, output), sync_plan, sync_guard)
        };

        let sync_res = self.execute_engine_sync(plan);
        drop(sync_guard);
        sync_res?;
        Ok((mutation_result, output))
    }

    #[must_use]
    pub fn subscriber_count(&self) -> usize {
        let mut guard = lock_unpoisoned(&self.inner);
        guard.subscribers.retain(|tx| !tx.is_closed());
        guard.subscribers.len()
    }

    #[must_use]
    pub fn active_job_count(&self) -> usize {
        lock_unpoisoned(&self.inner).active_jobs.len()
    }

    fn broadcast(inner: &mut BackendInner, event: BackendEvent) {
        inner
            .subscribers
            .retain(|tx| tx.force_send(event.clone()).is_ok());
    }

    fn broadcast_event(&self, event: BackendEvent) {
        let mut guard = lock_unpoisoned(&self.inner);
        Self::broadcast(&mut guard, event);
    }

    fn register_active_job(&self, job_id: JobId) -> Result<Arc<AtomicBool>, ProtocolError> {
        let mut guard = lock_unpoisoned(&self.inner);
        if guard.active_jobs.contains_key(&job_id) {
            return Err(ProtocolError::InvalidCommand(format!(
                "media job {job_id} is already running"
            )));
        }
        let cancel_flag = Arc::new(AtomicBool::new(false));
        guard.active_jobs.insert(
            job_id,
            ActiveJobEntry {
                cancelled: Arc::clone(&cancel_flag),
            },
        );
        Ok(cancel_flag)
    }

    fn unregister_active_job(&self, job_id: JobId) {
        let mut guard = lock_unpoisoned(&self.inner);
        let _ = guard.active_jobs.remove(&job_id);
    }

    fn handle_import_media(&self, job: ImportJob) -> Result<(), ProtocolError> {
        job.validate()?;
        let media_kind = job.media_kind()?;
        let stem_label = job
            .source_path
            .file_stem()
            .and_then(|s| s.to_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Imported Media")
            .to_owned();

        let (
            captured_epoch,
            sample_rate,
            time_signature,
            ppq,
            project_dir,
            cancel_flag,
            target_validation,
        ) = {
            let mut guard = lock_unpoisoned(&self.inner);
            if guard.active_jobs.contains_key(&job.job_id) {
                return Err(ProtocolError::InvalidCommand(format!(
                    "media job {} is already running",
                    job.job_id
                )));
            }
            let target_validation = guard
                .store
                .active_state()
                .validate_import_target_track(job.target_track_id.as_ref(), media_kind);
            let cancel_flag = Arc::new(AtomicBool::new(false));
            guard.active_jobs.insert(
                job.job_id,
                ActiveJobEntry {
                    cancelled: Arc::clone(&cancel_flag),
                },
            );
            let sr = self.telemetry().sample_rate().max(1);
            (
                guard.open_epoch,
                sr,
                guard.store.active_state().time_signature(),
                guard.store.active_state().ppq(),
                guard.store.project_path().map(Path::to_path_buf),
                cancel_flag,
                target_validation,
            )
        };
        let active_job_guard = ActiveJobGuard::new(self, job.job_id);

        let mut throttler = JobProgressThrottler::new(job.job_id, JobKind::Import);

        let result: Result<(), SessionError> = if let Err(err) = target_validation {
            Err(SessionError::Protocol(err))
        } else if media_kind.is_audio() {
            (|| -> Result<(), SessionError> {
                throttler.emit_running(
                    self,
                    JobStage::Queued,
                    0,
                    100,
                    0.0,
                    format!("Queued import for {stem_label}"),
                );
                let asset = import_audio_file(
                    &job.source_path,
                    sample_rate,
                    Some(&cancel_flag),
                    Some(job.job_id),
                    |stage_name, frac| {
                        let stage = match stage_name {
                            "resampling" => JobStage::Resampling,
                            "mipmap" => JobStage::BuildingMipmap,
                            _ => JobStage::Decoding,
                        };
                        let done = (frac * 100.0).round() as u64;
                        throttler.emit_running(
                            self,
                            stage,
                            done,
                            100,
                            frac,
                            format!("Importing {stem_label} ({stage_name})"),
                        );
                    },
                )?;

                if cancel_flag.load(Ordering::Acquire) {
                    return Err(SessionError::JobCancelled { job_id: job.job_id });
                }

                if let Some(ref dir) = project_dir {
                    persist_audio_asset_to_project(dir, &asset)?;
                }

                let commit_plan: Result<SyncCommitPlan<'_>, ProtocolError> = (|| {
                    let mut guard = lock_unpoisoned(&self.inner);
                    let _ = guard.active_jobs.remove(&job.job_id);
                    if cancel_flag.load(Ordering::Acquire) || guard.open_epoch != captured_epoch {
                        return Ok(None);
                    }
                    let clip_id = guard
                        .store
                        .active_state()
                        .next_unique_clip_id(job.target_track_id.as_ref(), "clip_audio");
                    let clip = AudioClipSnapshot::new(
                        clip_id,
                        stem_label.as_str(),
                        asset.asset_id,
                        job.place_at_tick,
                        asset.buffer.frame_len(),
                        0,
                        asset.buffer.sample_rate,
                        0.0,
                        0,
                        0,
                    )?
                    .with_audio_buffer(asset.buffer)
                    .with_waveform(asset.waveform);

                    let snap = guard.store.commit_imported_audio_clip(
                        job.target_track_id.as_ref(),
                        &stem_label,
                        clip,
                    )?;
                    guard.latest_acoustic_alerts = None;
                    let sync_plan = if self.engine_bridge.is_some() {
                        EngineSyncPlan {
                            graphs: Some((
                                guard.store.base_snapshot(),
                                guard.store.preview_snapshot(),
                                guard.store.active_ab_slot(),
                            )),
                            transport: None,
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
                    Ok(Some((sync_plan, sync_guard)))
                })();

                match commit_plan {
                    Ok(Some((plan, sync_guard))) => {
                        let sync_res = self.execute_engine_sync(plan);
                        drop(sync_guard);
                        sync_res.map_err(SessionError::Protocol)
                    }
                    Ok(None) => Err(SessionError::JobCancelled { job_id: job.job_id }),
                    Err(err) => Err(SessionError::Protocol(err)),
                }
            })()
        } else {
            (|| -> Result<(), SessionError> {
                throttler.emit_running(
                    self,
                    JobStage::Queued,
                    0,
                    100,
                    0.0,
                    format!("Queued import for {stem_label}"),
                );
                throttler.emit_running(
                    self,
                    JobStage::CompilingMidi,
                    35,
                    100,
                    0.35,
                    format!("Parsing MIDI {stem_label}"),
                );
                if cancel_flag.load(Ordering::Acquire) {
                    return Err(SessionError::JobCancelled { job_id: job.job_id });
                }
                let raw_bytes = fs::read(&job.source_path).map_err(|source| SessionError::Io {
                    path: job.source_path.clone(),
                    source,
                })?;
                if cancel_flag.load(Ordering::Acquire) {
                    return Err(SessionError::JobCancelled { job_id: job.job_id });
                }

                let provisional_id = isor_core::ClipId::new("clip_midi_import")?;
                let (parsed_clip, _score_dsl) = import_smf_bytes_to_clip(
                    &raw_bytes,
                    &job.source_path,
                    provisional_id,
                    &stem_label,
                    job.place_at_tick,
                    time_signature,
                    ppq,
                )?;

                let commit_plan: Result<SyncCommitPlan<'_>, ProtocolError> = (|| {
                    let mut guard = lock_unpoisoned(&self.inner);
                    let _ = guard.active_jobs.remove(&job.job_id);
                    if cancel_flag.load(Ordering::Acquire) || guard.open_epoch != captured_epoch {
                        return Ok(None);
                    }
                    let unique_id = guard
                        .store
                        .active_state()
                        .next_unique_clip_id(job.target_track_id.as_ref(), "clip_midi");
                    let mut final_clip = parsed_clip;
                    final_clip.id = unique_id;
                    let snap = guard.store.commit_imported_midi_clip(
                        job.target_track_id.as_ref(),
                        &stem_label,
                        final_clip,
                    )?;
                    guard.latest_acoustic_alerts = None;
                    let sync_plan = if self.engine_bridge.is_some() {
                        EngineSyncPlan {
                            graphs: Some((
                                guard.store.base_snapshot(),
                                guard.store.preview_snapshot(),
                                guard.store.active_ab_slot(),
                            )),
                            transport: None,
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
                    Ok(Some((sync_plan, sync_guard)))
                })();

                match commit_plan {
                    Ok(Some((plan, sync_guard))) => {
                        let sync_res = self.execute_engine_sync(plan);
                        drop(sync_guard);
                        sync_res.map_err(SessionError::Protocol)
                    }
                    Ok(None) => Err(SessionError::JobCancelled { job_id: job.job_id }),
                    Err(err) => Err(SessionError::Protocol(err)),
                }
            })()
        };

        drop(active_job_guard);

        match result {
            Ok(()) => {
                throttler.emit_terminal(
                    self,
                    JobStatus::Completed,
                    JobStage::Completed,
                    format!("Imported {stem_label}"),
                    Vec::new(),
                );
                Ok(())
            }
            Err(SessionError::JobCancelled { .. }) => {
                throttler.emit_terminal(
                    self,
                    JobStatus::Cancelled,
                    JobStage::Cancelled,
                    format!("Cancelled import {}", job.job_id),
                    Vec::new(),
                );
                Ok(())
            }
            Err(err) => {
                let proto_err = ProtocolError::from(err);
                throttler.emit_terminal(
                    self,
                    JobStatus::Failed,
                    JobStage::Failed,
                    format!("Import failed: {proto_err}"),
                    Vec::new(),
                );
                Err(proto_err)
            }
        }
    }

    fn handle_export_media(&self, job: ExportJob) -> Result<(), ProtocolError> {
        job.validate()?;
        let cancel_flag = self.register_active_job(job.job_id)?;
        let active_job_guard = ActiveJobGuard::new(self, job.job_id);
        let snapshot = {
            let guard = lock_unpoisoned(&self.inner);
            guard.store.snapshot()
        };

        let mut throttler = JobProgressThrottler::new(job.job_id, JobKind::Export);
        throttler.emit_running(
            self,
            JobStage::Queued,
            0,
            100,
            0.0,
            format!("Starting export {}", job.job_id),
        );

        let export_res: Result<Vec<PathBuf>, SessionError> = match job.format {
            ExportFormat::StandardMidiFormat1 => (|| {
                if cancel_flag.load(Ordering::Acquire) {
                    return Err(SessionError::JobCancelled { job_id: job.job_id });
                }
                throttler.emit_running(
                    self,
                    JobStage::EncodingOutput,
                    50,
                    100,
                    0.5,
                    "Encoding Standard MIDI Format 1",
                );
                let midi_bytes = export_session_to_smf_format1(&snapshot, job.bar_range)?;
                if cancel_flag.load(Ordering::Acquire) {
                    return Err(SessionError::JobCancelled { job_id: job.job_id });
                }
                atomic_write_file(&job.output_path, &midi_bytes)?;
                Ok(vec![job.output_path.clone()])
            })(),
            ExportFormat::MasterWav { bit_depth } => (|| {
                let bridge = self.engine_bridge.as_ref().ok_or_else(|| {
                    SessionError::Protocol(ProtocolError::BackendUnavailable(
                        "offline WAV export requires an attached EngineBridge".to_owned(),
                    ))
                })?;
                let (start_sample, frame_count) =
                    compute_export_window(&snapshot, job.sample_rate, job.bar_range)?;
                let rendered = bridge
                    .render_offline_master(
                        &snapshot,
                        job.sample_rate,
                        start_sample,
                        frame_count,
                        &mut |done, total| {
                            if cancel_flag.load(Ordering::Acquire) {
                                return false;
                            }
                            let frac = if total > 0 {
                                ((done as f64 / total as f64) as f32) * 0.80
                            } else {
                                0.80
                            };
                            throttler.emit_running(
                                self,
                                JobStage::RenderingAudio,
                                done,
                                total.max(1),
                                frac,
                                "Rendering master audio",
                            );
                            true
                        },
                    )
                    .map_err(|err| {
                        if cancel_flag.load(Ordering::Acquire) {
                            SessionError::JobCancelled { job_id: job.job_id }
                        } else {
                            SessionError::Protocol(err)
                        }
                    })?;

                if cancel_flag.load(Ordering::Acquire) {
                    return Err(SessionError::JobCancelled { job_id: job.job_id });
                }
                throttler.emit_running(
                    self,
                    JobStage::EncodingOutput,
                    85,
                    100,
                    0.85,
                    format!("Encoding WAV ({})", bit_depth.label()),
                );
                let wav_bytes = encode_wav_stereo(&rendered, bit_depth)?;
                if cancel_flag.load(Ordering::Acquire) {
                    return Err(SessionError::JobCancelled { job_id: job.job_id });
                }
                atomic_write_file(&job.output_path, &wav_bytes)?;
                Ok(vec![job.output_path.clone()])
            })(),
            ExportFormat::MasterFlac24 => (|| {
                let bridge = self.engine_bridge.as_ref().ok_or_else(|| {
                    SessionError::Protocol(ProtocolError::BackendUnavailable(
                        "offline FLAC export requires an attached EngineBridge".to_owned(),
                    ))
                })?;
                let (start_sample, frame_count) =
                    compute_export_window(&snapshot, job.sample_rate, job.bar_range)?;
                let rendered = bridge
                    .render_offline_master(
                        &snapshot,
                        job.sample_rate,
                        start_sample,
                        frame_count,
                        &mut |done, total| {
                            if cancel_flag.load(Ordering::Acquire) {
                                return false;
                            }
                            let frac = if total > 0 {
                                ((done as f64 / total as f64) as f32) * 0.80
                            } else {
                                0.80
                            };
                            throttler.emit_running(
                                self,
                                JobStage::RenderingAudio,
                                done,
                                total.max(1),
                                frac,
                                "Rendering master audio for FLAC",
                            );
                            true
                        },
                    )
                    .map_err(|err| {
                        if cancel_flag.load(Ordering::Acquire) {
                            SessionError::JobCancelled { job_id: job.job_id }
                        } else {
                            SessionError::Protocol(err)
                        }
                    })?;

                if cancel_flag.load(Ordering::Acquire) {
                    return Err(SessionError::JobCancelled { job_id: job.job_id });
                }
                throttler.emit_running(
                    self,
                    JobStage::EncodingOutput,
                    85,
                    100,
                    0.85,
                    "Encoding 24-bit FLAC",
                );
                let flac_bytes = encode_flac_24bit_stereo(&rendered)?;
                if cancel_flag.load(Ordering::Acquire) {
                    return Err(SessionError::JobCancelled { job_id: job.job_id });
                }
                atomic_write_file(&job.output_path, &flac_bytes)?;
                Ok(vec![job.output_path.clone()])
            })(),
            ExportFormat::StemsWav {
                bit_depth,
                include_master_bus,
            } => (|| {
                let bridge = self.engine_bridge.as_ref().ok_or_else(|| {
                    SessionError::Protocol(ProtocolError::BackendUnavailable(
                        "offline stems export requires an attached EngineBridge".to_owned(),
                    ))
                })?;
                let (start_sample, frame_count) =
                    compute_export_window(&snapshot, job.sample_rate, job.bar_range)?;
                let stems = bridge
                    .render_offline_stems(
                        &snapshot,
                        job.sample_rate,
                        start_sample,
                        frame_count,
                        include_master_bus,
                        &mut |done, total| {
                            if cancel_flag.load(Ordering::Acquire) {
                                return false;
                            }
                            let frac = if total > 0 {
                                ((done as f64 / total as f64) as f32) * 0.75
                            } else {
                                0.75
                            };
                            throttler.emit_running(
                                self,
                                JobStage::RenderingAudio,
                                done,
                                total.max(1),
                                frac,
                                "Rendering synchronized multitrack stems",
                            );
                            true
                        },
                    )
                    .map_err(|err| {
                        if cancel_flag.load(Ordering::Acquire) {
                            SessionError::JobCancelled { job_id: job.job_id }
                        } else {
                            SessionError::Protocol(err)
                        }
                    })?;

                if cancel_flag.load(Ordering::Acquire) {
                    return Err(SessionError::JobCancelled { job_id: job.job_id });
                }

                fs::create_dir_all(&job.output_path).map_err(|source| SessionError::Io {
                    path: job.output_path.clone(),
                    source,
                })?;

                let mut written_paths = Vec::with_capacity(stems.len().max(1));
                let stem_count = stems.len();
                for (idx, (track_id, buf)) in stems.into_iter().enumerate() {
                    if cancel_flag.load(Ordering::Acquire) {
                        return Err(SessionError::JobCancelled { job_id: job.job_id });
                    }
                    let track_name = snapshot
                        .tracks
                        .iter()
                        .find(|t| t.id == track_id)
                        .map_or(track_id.as_str(), |t| t.name.as_ref());
                    let filename = format_stem_filename(idx + 1, track_name);
                    let dest_path = job.output_path.join(filename);
                    let frac = 0.75 + 0.22 * (((idx + 1) as f32) / (stem_count.max(1) as f32));
                    throttler.emit_running(
                        self,
                        JobStage::EncodingOutput,
                        (idx + 1) as u64,
                        stem_count.max(1) as u64,
                        frac,
                        format!("Encoding stem {}", track_name),
                    );
                    let wav_bytes = encode_wav_stereo(&buf, bit_depth)?;
                    if cancel_flag.load(Ordering::Acquire) {
                        return Err(SessionError::JobCancelled { job_id: job.job_id });
                    }
                    atomic_write_file(&dest_path, &wav_bytes)?;
                    written_paths.push(dest_path);
                }

                Ok(written_paths)
            })(),
        };

        drop(active_job_guard);

        match export_res {
            Ok(output_paths) => {
                throttler.emit_terminal(
                    self,
                    JobStatus::Completed,
                    JobStage::Completed,
                    format!("Exported {} artifact(s)", output_paths.len()),
                    output_paths,
                );
                Ok(())
            }
            Err(SessionError::JobCancelled { .. }) => {
                throttler.emit_terminal(
                    self,
                    JobStatus::Cancelled,
                    JobStage::Cancelled,
                    format!("Cancelled export {}", job.job_id),
                    Vec::new(),
                );
                Ok(())
            }
            Err(err) => {
                let proto_err = ProtocolError::from(err);
                throttler.emit_terminal(
                    self,
                    JobStatus::Failed,
                    JobStage::Failed,
                    format!("Export failed: {proto_err}"),
                    Vec::new(),
                );
                Err(proto_err)
            }
        }
    }

    fn handle_cancel_job(&self, job_id: JobId) -> Result<(), ProtocolError> {
        if job_id.as_u64() == 0 {
            return Err(ProtocolError::Format(FormatError::InvalidJobSpec(
                "cancel job_id must be >= 1",
            )));
        }
        let guard = lock_unpoisoned(&self.inner);
        if let Some(entry) = guard.active_jobs.get(&job_id) {
            entry.cancelled.store(true, Ordering::Release);
        }
        // Benign no-op when `job_id` is not active (already completed, failed, cancelled, or unknown):
        // never fabricate a synthetic `JobStatus::Cancelled` event that could clobber terminal state.
        Ok(())
    }

    fn allocate_audition_seq(&self) -> u64 {
        self.next_audition_seq
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1)
    }

    fn commit_audition_state_if_newer(
        &self,
        audition_seq: u64,
        state: SampleAuditionState,
    ) -> bool {
        let mut guard = lock_unpoisoned(&self.inner);
        if audition_seq > guard.last_audition_seq {
            guard.last_audition_seq = audition_seq;
            guard.audition_state = state.clone();
            Self::broadcast(&mut guard, BackendEvent::SampleAuditionStateChanged(state));
            true
        } else {
            false
        }
    }

    fn handle_audition_sample(
        &self,
        sample_id: Option<String>,
        path: PathBuf,
        gain_db: f32,
    ) -> Result<(), ProtocolError> {
        let playing_state = SampleAuditionState::playing(sample_id, path.clone(), None, gain_db)?;

        let raw_bytes = fs::read(&path).map_err(|source| SessionError::Io {
            path: path.clone(),
            source,
        })?;
        let ext_hint = path.extension().and_then(|e| e.to_str());
        let decoded_planar =
            decode_audio_bytes_to_planar_f32(raw_bytes, ext_hint, &path, None, None)?;

        let target_sample_rate = self.telemetry().sample_rate().max(1);
        let final_planar = if decoded_planar.sample_rate != target_sample_rate {
            resample_planar_f32(
                &decoded_planar.planar,
                decoded_planar.sample_rate,
                target_sample_rate,
            )?
        } else {
            decoded_planar.planar
        };

        let decoded_buffer = if decoded_planar.channels == 1 {
            let mono = final_planar.into_iter().next().unwrap_or_default();
            Arc::new(DecodedAudioBuffer::new_mono(target_sample_rate, mono)?)
        } else {
            let mut iter = final_planar.into_iter();
            let left = iter.next().unwrap_or_default();
            let right = iter.next().unwrap_or_else(|| left.clone());
            Arc::new(DecodedAudioBuffer::new_stereo(
                target_sample_rate,
                left,
                right,
            )?)
        };

        let audition_seq = {
            let _sync_guard = lock_unpoisoned(&self.engine_sync_gate);
            if let Some(ref bridge) = self.engine_bridge {
                bridge.trigger_sample_audition(decoded_buffer, playing_state.gain_db)?;
            }
            self.allocate_audition_seq()
        };

        self.commit_audition_state_if_newer(audition_seq, playing_state);
        Ok(())
    }

    fn handle_stop_sample_audition(&self) -> Result<(), ProtocolError> {
        let audition_seq = {
            let _sync_guard = lock_unpoisoned(&self.engine_sync_gate);
            if let Some(ref bridge) = self.engine_bridge {
                bridge.stop_sample_audition()?;
            }
            self.allocate_audition_seq()
        };

        self.commit_audition_state_if_newer(audition_seq, SampleAuditionState::stopped());
        Ok(())
    }

    fn execute_engine_sync(&self, plan: EngineSyncPlan) -> Result<(), ProtocolError> {
        let Some(ref bridge) = self.engine_bridge else {
            return Ok(());
        };
        if let Some((base_snap, preview_snap, active_slot)) = plan.graphs {
            bridge.sync_session_graphs(&base_snap, preview_snap.as_ref(), active_slot)?;
        }
        if let Some(slot) = plan.ab_slot {
            bridge.set_active_ab_slot(slot)?;
        }
        if let Some((transport, seek)) = plan.transport {
            bridge.apply_transport(&transport, seek)?;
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
                    guard.latest_acoustic_alerts = None;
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
                    guard.latest_acoustic_alerts = None;
                    Self::broadcast(&mut guard, BackendEvent::SnapshotUpdated(snap));
                }
            }
            ProjectCommand::ImportMedia(job) => {
                return self.handle_import_media(job);
            }
            ProjectCommand::ExportMedia(job) => {
                return self.handle_export_media(job);
            }
            ProjectCommand::CancelJob { job_id } => {
                return self.handle_cancel_job(job_id);
            }
            ProjectCommand::SetAcpHarness(harness) => {
                let mut guard = lock_unpoisoned(&self.inner);
                let _ = guard
                    .store
                    .apply_command(ProjectCommand::SetAcpHarness(harness))?;
                Self::broadcast(&mut guard, BackendEvent::HarnessSelected(harness));
                return Ok(());
            }
            ProjectCommand::SelectQuickChoice(reply) => {
                let mut guard = lock_unpoisoned(&self.inner);
                let _ = guard
                    .store
                    .apply_command(ProjectCommand::SelectQuickChoice(reply.clone()))?;
                if guard.quick_choice_replies.len() >= MAX_RECORDED_CREW_EVENTS {
                    let _ = guard.quick_choice_replies.pop_front();
                }
                guard.quick_choice_replies.push_back(reply);
                return Ok(());
            }
            ProjectCommand::CancelCrewTurn { turn_id } => {
                let mut guard = lock_unpoisoned(&self.inner);
                let _ = guard
                    .store
                    .apply_command(ProjectCommand::CancelCrewTurn { turn_id })?;
                if guard.cancelled_turns.len() >= MAX_RECORDED_CREW_EVENTS {
                    let _ = guard.cancelled_turns.pop_front();
                }
                guard.cancelled_turns.push_back(turn_id);
                return Ok(());
            }
            ProjectCommand::AuditionSample {
                sample_id,
                path,
                gain_db,
            } => {
                return self.handle_audition_sample(sample_id, path, gain_db);
            }
            ProjectCommand::StopSampleAudition => {
                return self.handle_stop_sample_audition();
            }
            catalog_cmd @ (ProjectCommand::AddSampleFolder { .. }
            | ProjectCommand::RemoveSampleFolder { .. }
            | ProjectCommand::RescanSampleCatalog { .. }
            | ProjectCommand::QuerySampleCatalog(_)) => {
                let mut guard = lock_unpoisoned(&self.inner);
                let _ = guard.store.apply_command(catalog_cmd)?;
                return Ok(());
            }
            other => {
                let (plan, sync_guard) = {
                    let mut guard = lock_unpoisoned(&self.inner);
                    let sync_kind = classify_command(&other);
                    let snap = guard.store.apply_command(other)?;
                    guard.latest_acoustic_alerts = None;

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
        let turn_id = self.allocate_turn_id();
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
        | ProjectCommand::SetLoopRange(_)
        | ProjectCommand::Undo
        | ProjectCommand::Redo => CommandSyncFlags {
            updates_graphs: true,
            updates_transport: true,
            updates_ab_slot: false,
            seek_pos: None,
        },
        ProjectCommand::SetAbSlot(_) | ProjectCommand::ToggleAbSlot => CommandSyncFlags {
            updates_graphs: false,
            updates_transport: true,
            updates_ab_slot: true,
            seek_pos: None,
        },
        ProjectCommand::BeginPreview { .. }
        | ProjectCommand::AcceptPreview
        | ProjectCommand::RevertPreview => CommandSyncFlags {
            updates_graphs: true,
            updates_transport: true,
            updates_ab_slot: true,
            seek_pos: None,
        },
        ProjectCommand::SendLiveMidi { .. }
        | ProjectCommand::SaveProject { .. }
        | ProjectCommand::SetAcpHarness(_)
        | ProjectCommand::SelectQuickChoice(_)
        | ProjectCommand::CancelCrewTurn { .. }
        | ProjectCommand::AddSampleFolder { .. }
        | ProjectCommand::RemoveSampleFolder { .. }
        | ProjectCommand::RescanSampleCatalog { .. }
        | ProjectCommand::QuerySampleCatalog(_)
        | ProjectCommand::AuditionSample { .. }
        | ProjectCommand::StopSampleAudition => CommandSyncFlags {
            updates_graphs: false,
            updates_transport: false,
            updates_ab_slot: false,
            seek_pos: None,
        },
        ProjectCommand::SetDrumPadSample { .. } | ProjectCommand::ClearDrumPadSample { .. } => {
            CommandSyncFlags {
                updates_graphs: true,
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

#[cfg(test)]
mod tests {
    use super::*;

    fn drain_events(
        rx: &isor_protocol::async_channel::Receiver<BackendEvent>,
    ) -> Vec<BackendEvent> {
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        events
    }

    #[test]
    fn emit_sample_audition_state_advances_sequence_watermark_and_rejects_stale_updates()
    -> Result<(), Box<dyn std::error::Error>> {
        let backend = SessionBackend::new(SessionState::default());
        let rx = backend.subscribe_events();
        let _ = drain_events(&rx);

        // Simulate an in-flight audition/stop handler that already allocated its sequence
        // number under `engine_sync_gate` before releasing `engine_sync_gate` and waiting
        // to acquire `self.inner`.
        let stale_seq = backend.allocate_audition_seq();
        assert_eq!(stale_seq, 1);

        let manual_playing = SampleAuditionState::playing(
            Some("smp-manual".to_owned()),
            PathBuf::from("/samples/manual_kick.wav"),
            Some(Arc::from("Manual Kick")),
            -1.5,
        )?;
        backend.emit_sample_audition_state(manual_playing.clone());

        assert_eq!(backend.next_audition_seq.load(Ordering::Acquire), 2);
        assert_eq!(lock_unpoisoned(&backend.inner).last_audition_seq, 2);
        assert_eq!(backend.sample_audition_state(), manual_playing);
        assert_eq!(
            drain_events(&rx),
            vec![BackendEvent::SampleAuditionStateChanged(
                manual_playing.clone()
            )]
        );

        // Stale handler from `stale_seq` (1 < 2) must not clobber state or emit an event.
        let stale_playing = SampleAuditionState::playing(
            Some("smp-stale".to_owned()),
            PathBuf::from("/samples/stale_snare.wav"),
            Some(Arc::from("Stale Snare")),
            -4.0,
        )?;
        assert!(!backend.commit_audition_state_if_newer(stale_seq, stale_playing));
        assert!(!backend.commit_audition_state_if_newer(stale_seq, SampleAuditionState::stopped()));
        // Strict monotonicity: equal sequence watermark (2 == 2) must also be rejected.
        assert!(!backend.commit_audition_state_if_newer(2, SampleAuditionState::stopped()));
        assert_eq!(lock_unpoisoned(&backend.inner).last_audition_seq, 2);
        assert_eq!(backend.sample_audition_state(), manual_playing);
        assert!(drain_events(&rx).is_empty());

        // A genuinely newer audition command allocates seq 3 (> 2) and commits cleanly.
        backend.send_command(ProjectCommand::StopSampleAudition)?;
        assert_eq!(backend.next_audition_seq.load(Ordering::Acquire), 3);
        assert_eq!(lock_unpoisoned(&backend.inner).last_audition_seq, 3);
        assert_eq!(
            backend.sample_audition_state(),
            SampleAuditionState::stopped()
        );
        assert_eq!(
            drain_events(&rx),
            vec![BackendEvent::SampleAuditionStateChanged(
                SampleAuditionState::stopped()
            )]
        );

        // A subsequent `emit_sample_audition_state` advances the watermark to 4 so
        // another earlier sequence (3) cannot overwrite it either.
        let second_manual = SampleAuditionState::playing(
            Some("smp-manual-2".to_owned()),
            PathBuf::from("/samples/manual_hat.wav"),
            Some(Arc::from("Manual Hat")),
            0.0,
        )?;
        backend.emit_sample_audition_state(second_manual.clone());
        assert_eq!(backend.next_audition_seq.load(Ordering::Acquire), 4);
        assert_eq!(lock_unpoisoned(&backend.inner).last_audition_seq, 4);
        assert!(!backend.commit_audition_state_if_newer(3, SampleAuditionState::stopped()));
        assert_eq!(backend.sample_audition_state(), second_manual);
        assert_eq!(
            drain_events(&rx),
            vec![BackendEvent::SampleAuditionStateChanged(second_manual)]
        );

        Ok(())
    }
}
