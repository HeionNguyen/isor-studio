//! Slice 03 integration tests for `SessionBackend` + `EngineBridge`, `SessionTelemetry`,
//! and zero-churn real-time `ProjectCommand::SendLiveMidi` routing.

use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

use isor_core::{Pitch, RevisionId, SamplePos, TimeSignature, TrackId};
use isor_protocol::{
    AbSlot, AtomicTelemetryBank, BackendEvent, EngineBridge, LiveMidiMessage, LiveMidiSource,
    LoopRange, MidiChannel, ProjectCommand, ProtocolError, RealtimeTelemetryReader,
    SessionViewSnapshot, StereoPeakRms, StudioBackendHandle, TrackKind, TransportMeta,
};
use isor_session::{SessionBackend, SessionState, save_isor_folder};

#[derive(Clone, Debug)]
struct RecordedGraphSync {
    base_revision: RevisionId,
    base_track_count: usize,
    has_preview: bool,
    preview_bass_pan: Option<f32>,
    active_slot: AbSlot,
}

#[derive(Clone, Debug)]
struct RecordedMidiCall {
    target_track_id: Option<TrackId>,
    target_track_index: Option<u16>,
    message: LiveMidiMessage,
    source: LiveMidiSource,
}

#[derive(Default)]
struct RecordingBridgeInner {
    graph_syncs: Vec<RecordedGraphSync>,
    transports: Vec<(TransportMeta, Option<SamplePos>)>,
    ab_slots: Vec<AbSlot>,
    live_midi: Vec<RecordedMidiCall>,
}

struct RecordingEngineBridge {
    telemetry: Arc<AtomicTelemetryBank>,
    inner: Mutex<RecordingBridgeInner>,
}

impl RecordingEngineBridge {
    fn new(sample_rate: u32) -> Self {
        Self {
            telemetry: Arc::new(AtomicTelemetryBank::new(sample_rate)),
            inner: Mutex::new(RecordingBridgeInner::default()),
        }
    }

    fn graph_syncs(&self) -> Vec<RecordedGraphSync> {
        self.inner.lock().expect("lock").graph_syncs.clone()
    }

    fn transports(&self) -> Vec<(TransportMeta, Option<SamplePos>)> {
        self.inner.lock().expect("lock").transports.clone()
    }

    fn ab_slots(&self) -> Vec<AbSlot> {
        self.inner.lock().expect("lock").ab_slots.clone()
    }

    fn live_midi(&self) -> Vec<RecordedMidiCall> {
        self.inner.lock().expect("lock").live_midi.clone()
    }
}

impl EngineBridge for RecordingEngineBridge {
    fn telemetry(&self) -> Arc<dyn RealtimeTelemetryReader> {
        Arc::clone(&self.telemetry) as Arc<dyn RealtimeTelemetryReader>
    }

    fn sync_session_graphs(
        &self,
        base_snapshot: &SessionViewSnapshot,
        preview_snapshot: Option<&SessionViewSnapshot>,
        active_slot: AbSlot,
    ) -> Result<(), ProtocolError> {
        self.inner
            .lock()
            .expect("lock")
            .graph_syncs
            .push(RecordedGraphSync {
                base_revision: base_snapshot.revision_id,
                base_track_count: base_snapshot.tracks.len(),
                has_preview: preview_snapshot.is_some(),
                preview_bass_pan: preview_snapshot
                    .and_then(|p| p.tracks.get(1))
                    .map(|t| t.pan),
                active_slot,
            });
        Ok(())
    }

    fn apply_transport(
        &self,
        transport: &TransportMeta,
        seek: Option<SamplePos>,
    ) -> Result<(), ProtocolError> {
        self.telemetry.set_rt_playing(transport.is_playing);
        if let Some(pos) = seek {
            self.telemetry.set_playhead_samples(pos.as_u64());
        }
        self.inner
            .lock()
            .expect("lock")
            .transports
            .push((transport.clone(), seek));
        Ok(())
    }

    fn set_active_ab_slot(&self, slot: AbSlot) -> Result<(), ProtocolError> {
        self.inner.lock().expect("lock").ab_slots.push(slot);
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
        self.telemetry.record_midi_message(message);
        self.inner
            .lock()
            .expect("lock")
            .live_midi
            .push(RecordedMidiCall {
                target_track_id: target_track_id.cloned(),
                target_track_index,
                message,
                source,
            });
        Ok(())
    }
}

#[test]
fn standalone_send_live_midi_zero_churn_validation_and_telemetry() {
    let backend = SessionBackend::new(SessionState::default());
    let events_rx = backend.subscribe_events();

    // Drain initial SnapshotUpdated emitted on subscription.
    let initial_evt = events_rx.try_recv().expect("initial snapshot event");
    assert!(matches!(initial_evt, BackendEvent::SnapshotUpdated(_)));

    let telemetry = backend.telemetry();
    assert_eq!(telemetry.midi_in_event_count(), 0);
    assert!(!telemetry.midi_in_active());
    assert_eq!(telemetry.last_midi_message(), None);

    // 1. `None` target_track_id on an empty (0-track) session succeeds cleanly.
    let note_on =
        LiveMidiMessage::note_on(MidiChannel::CH1, Pitch::MIDDLE_C, 100).expect("valid NoteOn");
    backend
        .send_command(ProjectCommand::SendLiveMidi {
            target_track_id: None,
            message: note_on,
            source: LiveMidiSource::ComputerKeyboard,
        })
        .expect("None target on empty session must succeed");

    assert_eq!(backend.snapshot().revision_id, RevisionId::INITIAL);
    assert!(
        events_rx.try_recv().is_err(),
        "SendLiveMidi MUST NOT emit SnapshotUpdated"
    );
    assert_eq!(telemetry.midi_in_event_count(), 1);
    assert!(telemetry.midi_in_active());
    assert_eq!(telemetry.last_midi_message(), Some(note_on));

    // 2. Add a track (`revision_id` -> 1, `can_undo` -> true), then verify SendLiveMidi leaves
    // revision_id, Undo/Redo stacks, and event channel untouched.
    let trk_keys = TrackId::new("trk_keys").expect("track id");
    backend
        .send_command(ProjectCommand::AddTrack {
            track_id: trk_keys.clone(),
            name: "Keys".to_owned(),
            kind: TrackKind::Midi,
            register_hint: None,
        })
        .expect("add track");
    let _ = events_rx.try_recv().expect("AddTrack snapshot event");
    let rev_before = backend.snapshot().revision_id;
    assert_eq!(rev_before, RevisionId::new(1));
    assert!(backend.snapshot().can_undo);
    assert!(!backend.snapshot().can_redo);

    let note_off =
        LiveMidiMessage::note_off(MidiChannel::CH1, Pitch::MIDDLE_C, 0).expect("valid NoteOff");
    backend
        .send_command(ProjectCommand::SendLiveMidi {
            target_track_id: Some(trk_keys),
            message: note_off,
            source: LiveMidiSource::ComputerKeyboard,
        })
        .expect("SendLiveMidi to existing track");

    assert_eq!(backend.snapshot().revision_id, rev_before);
    assert!(backend.snapshot().can_undo);
    assert!(!backend.snapshot().can_redo);
    assert!(
        events_rx.try_recv().is_err(),
        "SendLiveMidi must never emit BackendEvent::SnapshotUpdated"
    );
    assert_eq!(telemetry.midi_in_event_count(), 2);
    assert!(
        !telemetry.midi_in_active(),
        "releasing sole active note clears midi_in_active"
    );
    assert_eq!(telemetry.last_midi_message(), Some(note_off));

    // 3. Unknown TrackId returns `ProtocolError::NotFound { kind: "track", .. }` without bumping count.
    let unknown = TrackId::new("trk_ghost").expect("ghost id");
    let err = backend
        .send_command(ProjectCommand::SendLiveMidi {
            target_track_id: Some(unknown),
            message: note_on,
            source: LiveMidiSource::HardwarePort,
        })
        .expect_err("unknown track must fail");
    assert_eq!(
        err,
        ProtocolError::NotFound {
            kind: "track",
            id: "trk_ghost".to_owned(),
        }
    );
    assert_eq!(telemetry.midi_in_event_count(), 2);

    // 4. `AllNotesOff` clears `midi_in_active` even if multiple notes were held.
    backend
        .send_command(ProjectCommand::SendLiveMidi {
            target_track_id: None,
            message: note_on,
            source: LiveMidiSource::HardwarePort,
        })
        .expect("note on 1");
    let note_on_g =
        LiveMidiMessage::note_on(MidiChannel::CH1, Pitch::from_midi(67).expect("G4"), 96)
            .expect("note on 2");
    backend
        .send_command(ProjectCommand::SendLiveMidi {
            target_track_id: None,
            message: note_on_g,
            source: LiveMidiSource::HardwarePort,
        })
        .expect("note on 2");
    assert!(telemetry.midi_in_active());
    assert_eq!(telemetry.midi_in_event_count(), 4);

    backend
        .send_command(ProjectCommand::SendLiveMidi {
            target_track_id: None,
            message: LiveMidiMessage::AllNotesOff { channel: None },
            source: LiveMidiSource::ComputerKeyboard,
        })
        .expect("all notes off");
    assert!(!telemetry.midi_in_active());
    assert_eq!(telemetry.midi_in_event_count(), 5);

    // Standalone transport & telemetry reader coverage.
    backend
        .send_command(ProjectCommand::SetPlaying(true))
        .expect("play");
    assert!(telemetry.is_rt_playing());
    backend
        .send_command(ProjectCommand::Seek(SamplePos::new(96_000)))
        .expect("seek");
    assert_eq!(telemetry.playhead_samples(), 96_000);

    backend.session_telemetry().set_master_meter(StereoPeakRms {
        peak_l: 0.5,
        peak_r: 0.4,
        rms_l: 0.25,
        rms_r: 0.2,
    });
    assert_eq!(telemetry.master_meter().peak_l, 0.5);
}

#[test]
fn engine_bridge_graph_sync_preview_transport_ab_and_single_count_midi() {
    let bridge = Arc::new(RecordingEngineBridge::new(48_000));
    let bridge_dyn: Arc<dyn EngineBridge> = Arc::clone(&bridge) as Arc<dyn EngineBridge>;
    let backend = SessionBackend::with_engine_bridge(SessionState::default(), bridge_dyn);
    assert!(backend.engine_bridge().is_some());

    // Initial constructor syncs initial graph + initial transport.
    assert_eq!(bridge.graph_syncs().len(), 1);
    assert_eq!(bridge.transports().len(), 1);

    // Add two tracks (`trk_drums` at index 0, `trk_bass` at index 1).
    let trk_drums = TrackId::new("trk_drums").expect("drums id");
    let trk_bass = TrackId::new("trk_bass").expect("bass id");
    backend
        .send_command(ProjectCommand::AddTrack {
            track_id: trk_drums,
            name: "Drums".to_owned(),
            kind: TrackKind::Midi,
            register_hint: Some("percussion".to_owned()),
        })
        .expect("add drums");
    backend
        .send_command(ProjectCommand::AddTrack {
            track_id: trk_bass.clone(),
            name: "Bass".to_owned(),
            kind: TrackKind::Midi,
            register_hint: None,
        })
        .expect("add bass");
    assert_eq!(
        bridge.graph_syncs().last().expect("sync").base_track_count,
        2
    );

    // Transport commands forward via `apply_transport`.
    backend
        .send_command(ProjectCommand::SetPlaying(true))
        .expect("set playing");
    assert!(backend.telemetry().is_rt_playing());

    backend
        .send_command(ProjectCommand::Seek(SamplePos::new(24_000)))
        .expect("seek");
    assert_eq!(backend.telemetry().playhead_samples(), 24_000);

    backend
        .send_command(ProjectCommand::SetBpm(128.0))
        .expect("set bpm");
    backend
        .send_command(ProjectCommand::SetTimeSignature(
            TimeSignature::new(3, 4).expect("3/4"),
        ))
        .expect("set time sig");
    let loop_range = LoopRange::new(1, 5, true).expect("loop 1..5");
    backend
        .send_command(ProjectCommand::SetLoopRange(Some(loop_range)))
        .expect("set loop range");
    let (last_transport, _) = bridge.transports().last().cloned().expect("last transport");
    assert_eq!(last_transport.bpm, 128.0);
    assert_eq!(last_transport.time_signature.numerator(), 3);
    assert_eq!(last_transport.loop_range, Some(loop_range));

    // Preview branching (`BeginPreview`, preview edit, `ToggleAbSlot`, `SetAbSlot`, `RevertPreview`, `AcceptPreview`).
    backend
        .send_command(ProjectCommand::BeginPreview {
            summary: "Pan bass right".to_owned(),
        })
        .expect("begin preview");
    assert!(!backend.snapshot().can_undo);
    assert!(!backend.snapshot().can_redo);
    assert!(
        backend.send_command(ProjectCommand::Undo).is_err(),
        "Undo must remain rejected while preview is pending"
    );

    backend
        .send_command(ProjectCommand::SetTrackPan {
            track_id: trk_bass.clone(),
            pan: 0.65,
        })
        .expect("pan bass in PreviewB");
    let preview_sync = bridge.graph_syncs().last().cloned().expect("preview sync");
    assert!(preview_sync.has_preview);
    assert!(preview_sync.base_revision.as_u64() >= 1);
    assert_eq!(preview_sync.active_slot, AbSlot::PreviewB);
    assert!((preview_sync.preview_bass_pan.expect("bass pan") - 0.65).abs() < 1e-4);
    // OriginalA (`base_state`) has pan 0.0, while `PreviewB` has pan 0.65 (on track 1, track 0 is 0.0).
    assert_eq!(backend.base_state().tracks()[1].pan, 0.0);
    assert!((backend.active_state().tracks()[1].pan - 0.65).abs() < 1e-4);

    backend
        .send_command(ProjectCommand::ToggleAbSlot)
        .expect("toggle to A");
    assert_eq!(bridge.ab_slots().last().copied(), Some(AbSlot::OriginalA));
    backend
        .send_command(ProjectCommand::SetAbSlot(AbSlot::PreviewB))
        .expect("set slot B");
    assert_eq!(bridge.ab_slots().last().copied(), Some(AbSlot::PreviewB));

    backend
        .send_command(ProjectCommand::AcceptPreview)
        .expect("accept preview");
    let accepted_sync = bridge.graph_syncs().last().cloned().expect("accepted sync");
    assert!(!accepted_sync.has_preview);
    assert_eq!(accepted_sync.active_slot, AbSlot::OriginalA);
    assert!(backend.snapshot().can_undo);

    // Undo / Redo resync session graphs cleanly.
    let sync_count_before_undo = bridge.graph_syncs().len();
    backend.send_command(ProjectCommand::Undo).expect("undo");
    backend.send_command(ProjectCommand::Redo).expect("redo");
    assert_eq!(bridge.graph_syncs().len(), sync_count_before_undo + 2);

    // SendLiveMidi resolves `trk_bass` -> `target_track_index == Some(1)`, bumps `midi_in_event_count`
    // by EXACTLY `1` (never double-counted!), and emits zero `SnapshotUpdated` events.
    let events_rx = backend.subscribe_events();
    let _ = events_rx.try_recv().expect("initial sub event");
    let rev_before_midi = backend.snapshot().revision_id;

    let note_on =
        LiveMidiMessage::note_on(MidiChannel::CH1, Pitch::CONCERT_A4, 115).expect("valid NoteOn");
    backend
        .send_command(ProjectCommand::SendLiveMidi {
            target_track_id: Some(trk_bass.clone()),
            message: note_on,
            source: LiveMidiSource::ComputerKeyboard,
        })
        .expect("bridged SendLiveMidi");

    assert_eq!(
        backend.telemetry().midi_in_event_count(),
        1,
        "bridged SendLiveMidi must increment midi_in_event_count by exactly 1"
    );
    assert_eq!(
        backend.session_telemetry().midi_in_event_count(),
        1,
        "session_telemetry() delegating reader must also report count == 1"
    );
    assert!(backend.telemetry().midi_in_active());
    assert_eq!(backend.snapshot().revision_id, rev_before_midi);
    assert!(events_rx.try_recv().is_err());

    let midi_calls = bridge.live_midi();
    assert_eq!(midi_calls.len(), 1);
    assert_eq!(midi_calls[0].target_track_id.as_ref(), Some(&trk_bass));
    assert_eq!(midi_calls[0].target_track_index, Some(1));
    assert_eq!(midi_calls[0].message, note_on);
    assert_eq!(midi_calls[0].source, LiveMidiSource::ComputerKeyboard);

    // RevertPreview also syncs `preview_snapshot = None` and resets `AbSlot::OriginalA`.
    backend
        .send_command(ProjectCommand::BeginPreview {
            summary: "Temporary preview".to_owned(),
        })
        .expect("begin second preview");
    backend
        .send_command(ProjectCommand::RevertPreview)
        .expect("revert preview");
    let reverted_sync = bridge.graph_syncs().last().cloned().expect("reverted sync");
    assert!(!reverted_sync.has_preview);
    assert_eq!(reverted_sync.active_slot, AbSlot::OriginalA);
}

const SYNC_TEST_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, PartialEq, Eq)]
enum BridgeOp {
    SyncGraphs {
        active_revision: RevisionId,
        has_preview: bool,
        active_slot: AbSlot,
    },
    ApplyTransport {
        is_playing: bool,
        seek: Option<SamplePos>,
    },
    SetActiveAbSlot(AbSlot),
    LiveMidi {
        target_track_index: Option<u16>,
        message: LiveMidiMessage,
    },
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct ResidentBridgeState {
    is_playing: bool,
    active_slot: AbSlot,
    has_preview: bool,
}

impl Default for ResidentBridgeState {
    fn default() -> Self {
        Self {
            is_playing: false,
            active_slot: AbSlot::OriginalA,
            has_preview: false,
        }
    }
}

type PauseSyncHook = (mpsc::Sender<RevisionId>, mpsc::Receiver<()>);

struct GatedOrderBridge {
    telemetry: Arc<AtomicTelemetryBank>,
    pause_next_graph_sync: Mutex<Option<PauseSyncHook>>,
    ops: Mutex<Vec<BridgeOp>>,
    resident: Mutex<ResidentBridgeState>,
}

impl GatedOrderBridge {
    fn new(sample_rate: u32) -> Self {
        Self {
            telemetry: Arc::new(AtomicTelemetryBank::new(sample_rate)),
            pause_next_graph_sync: Mutex::new(None),
            ops: Mutex::new(Vec::new()),
            resident: Mutex::new(ResidentBridgeState::default()),
        }
    }

    fn arm_pause_next_graph_sync(&self) -> (mpsc::Receiver<RevisionId>, mpsc::Sender<()>) {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        *self.pause_next_graph_sync.lock().expect("pause hook lock") =
            Some((entered_tx, release_rx));
        (entered_rx, release_tx)
    }

    fn clear_ops(&self) {
        self.ops.lock().expect("ops lock").clear();
    }

    fn observed_ops(&self) -> Vec<BridgeOp> {
        self.ops.lock().expect("ops lock").clone()
    }

    fn resident_state(&self) -> ResidentBridgeState {
        *self.resident.lock().expect("resident lock")
    }
}

impl EngineBridge for GatedOrderBridge {
    fn telemetry(&self) -> Arc<dyn RealtimeTelemetryReader> {
        Arc::clone(&self.telemetry) as Arc<dyn RealtimeTelemetryReader>
    }

    fn sync_session_graphs(
        &self,
        base_snapshot: &SessionViewSnapshot,
        preview_snapshot: Option<&SessionViewSnapshot>,
        active_slot: AbSlot,
    ) -> Result<(), ProtocolError> {
        let active_revision = match (active_slot, preview_snapshot) {
            (AbSlot::PreviewB, Some(preview)) => preview.revision_id,
            _ => base_snapshot.revision_id,
        };

        let maybe_hook = self
            .pause_next_graph_sync
            .lock()
            .expect("pause hook lock")
            .take();
        if let Some((entered_tx, release_rx)) = maybe_hook {
            entered_tx
                .send(active_revision)
                .expect("signal entered sync_session_graphs");
            release_rx
                .recv_timeout(SYNC_TEST_TIMEOUT)
                .expect("timed out waiting for release_tx in sync_session_graphs");
        }

        {
            let mut resident = self.resident.lock().expect("resident lock");
            resident.has_preview = preview_snapshot.is_some();
            resident.active_slot = active_slot;
        }
        self.ops
            .lock()
            .expect("ops lock")
            .push(BridgeOp::SyncGraphs {
                active_revision,
                has_preview: preview_snapshot.is_some(),
                active_slot,
            });
        Ok(())
    }

    fn apply_transport(
        &self,
        transport: &TransportMeta,
        seek: Option<SamplePos>,
    ) -> Result<(), ProtocolError> {
        self.telemetry.set_rt_playing(transport.is_playing);
        if let Some(pos) = seek {
            self.telemetry.set_playhead_samples(pos.as_u64());
        }
        self.resident.lock().expect("resident lock").is_playing = transport.is_playing;
        self.ops
            .lock()
            .expect("ops lock")
            .push(BridgeOp::ApplyTransport {
                is_playing: transport.is_playing,
                seek,
            });
        Ok(())
    }

    fn set_active_ab_slot(&self, slot: AbSlot) -> Result<(), ProtocolError> {
        self.resident.lock().expect("resident lock").active_slot = slot;
        self.ops
            .lock()
            .expect("ops lock")
            .push(BridgeOp::SetActiveAbSlot(slot));
        Ok(())
    }

    fn send_live_midi(
        &self,
        _target_track_id: Option<&TrackId>,
        target_track_index: Option<u16>,
        message: LiveMidiMessage,
        _source: LiveMidiSource,
    ) -> Result<(), ProtocolError> {
        message.validate()?;
        self.telemetry.record_midi_message(message);
        self.ops.lock().expect("ops lock").push(BridgeOp::LiveMidi {
            target_track_index,
            message,
        });
        Ok(())
    }
}

fn spawn_snapshot_observer(
    backend: &SessionBackend,
) -> (mpsc::Receiver<SessionViewSnapshot>, thread::JoinHandle<()>) {
    let events_rx = backend.subscribe_events();
    let (snap_tx, snap_rx) = mpsc::sync_channel(32);
    let handle = thread::spawn(move || {
        while let Ok(evt) = events_rx.recv_blocking() {
            if let BackendEvent::SnapshotUpdated(snap) = evt
                && snap_tx.send(snap).is_err()
            {
                break;
            }
        }
    });
    (snap_rx, handle)
}

#[test]
fn engine_sync_gate_serializes_concurrent_revisions_without_blocking_live_midi_or_snapshots() {
    let bridge = Arc::new(GatedOrderBridge::new(48_000));
    let bridge_dyn: Arc<dyn EngineBridge> = Arc::clone(&bridge) as Arc<dyn EngineBridge>;
    let backend = SessionBackend::with_engine_bridge(SessionState::default(), bridge_dyn);

    let trk_keys = TrackId::new("trk_keys").expect("valid track id");
    backend
        .send_command(ProjectCommand::AddTrack {
            track_id: trk_keys.clone(),
            name: "Keys".to_owned(),
            kind: TrackKind::Midi,
            register_hint: None,
        })
        .expect("add track at rev 1");
    assert_eq!(backend.snapshot().revision_id, RevisionId::new(1));

    let (snap_rx, observer_join) = spawn_snapshot_observer(&backend);
    let initial_sub_snap = snap_rx
        .recv_timeout(SYNC_TEST_TIMEOUT)
        .expect("initial subscription snapshot");
    assert_eq!(initial_sub_snap.revision_id, RevisionId::new(1));

    bridge.clear_ops();
    let (entered_rx, release_tx) = bridge.arm_pause_next_graph_sync();

    // Thread A dispatches a slow graph-compiling command at `rev = 2` (`BeginPreview`).
    let backend_a = backend.clone();
    let (done_a_tx, done_a_rx) = mpsc::channel();
    let thread_a = thread::spawn(move || {
        let res = backend_a.send_command(ProjectCommand::BeginPreview {
            summary: "Preview chord".to_owned(),
        });
        let _ = done_a_tx.send(res);
    });

    // Wait until Thread A is paused inside `EngineBridge::sync_session_graphs` (`rev = 2`).
    let paused_rev = entered_rx
        .recv_timeout(SYNC_TEST_TIMEOUT)
        .expect("Thread A must enter sync_session_graphs");
    assert_eq!(paused_rev, RevisionId::new(2));
    let snap_rev_2 = snap_rx
        .recv_timeout(SYNC_TEST_TIMEOUT)
        .expect("SnapshotUpdated for rev 2 must broadcast before graph sync");
    assert_eq!(snap_rev_2.revision_id, RevisionId::new(2));
    assert_eq!(snap_rev_2.active_ab_slot, AbSlot::PreviewB);

    // While Thread A holds `engine_sync_gate` inside `sync_session_graphs`, verify on a separate
    // thread that `backend.snapshot()` AND `ProjectCommand::SendLiveMidi` complete immediately
    // without blocking (proving `self.inner` was dropped before `execute_engine_sync`).
    let note_on =
        LiveMidiMessage::note_on(MidiChannel::CH1, Pitch::MIDDLE_C, 108).expect("valid NoteOn");
    let backend_probe = backend.clone();
    let trk_probe = trk_keys.clone();
    let (probe_tx, probe_rx) = mpsc::channel();
    let probe_thread = thread::spawn(move || {
        let snap = backend_probe.snapshot();
        let midi_res = backend_probe.send_command(ProjectCommand::SendLiveMidi {
            target_track_id: Some(trk_probe),
            message: note_on,
            source: LiveMidiSource::ComputerKeyboard,
        });
        let _ = probe_tx.send((snap, midi_res));
    });

    let (probed_snap, midi_res) = probe_rx
        .recv_timeout(SYNC_TEST_TIMEOUT)
        .expect("snapshot() and SendLiveMidi must not block on engine_sync_gate");
    probe_thread.join().expect("join probe thread");
    midi_res.expect("SendLiveMidi must succeed while graph sync is in flight");
    assert_eq!(probed_snap.revision_id, RevisionId::new(2));
    assert_eq!(backend.telemetry().midi_in_event_count(), 1);
    assert_eq!(
        bridge.observed_ops(),
        vec![BridgeOp::LiveMidi {
            target_track_index: Some(0),
            message: note_on,
        }],
        "LiveMidi must reach EngineBridge immediately while rev 2 SyncGraphs is still paused"
    );

    // Spawn Thread B to dispatch fast commands at `rev = 3` (`SetPlaying(true)`) and
    // `rev = 4` (`SetAbSlot(AbSlot::OriginalA)`).
    let backend_b = backend.clone();
    let (done_b_tx, done_b_rx) = mpsc::channel();
    let thread_b = thread::spawn(move || {
        let r1 = backend_b.send_command(ProjectCommand::SetPlaying(true));
        let r2 = backend_b.send_command(ProjectCommand::SetAbSlot(AbSlot::OriginalA));
        let _ = done_b_tx.send((r1, r2));
    });

    // Wait until Thread B has committed `rev = 3` (`SetPlaying(true)`) to `self.inner` and
    // queued behind Thread A on `engine_sync_gate`.
    let snap_rev_3 = snap_rx
        .recv_timeout(SYNC_TEST_TIMEOUT)
        .expect("Thread B must commit rev 3 to store before blocking on engine_sync_gate");
    assert_eq!(snap_rev_3.revision_id, RevisionId::new(3));
    assert!(snap_rev_3.transport.is_playing);

    // Before unblocking Thread A, `EngineBridge` MUST NOT have observed `rev = 3` or `rev = 4`!
    assert_eq!(
        bridge.observed_ops(),
        vec![BridgeOp::LiveMidi {
            target_track_index: Some(0),
            message: note_on,
        }],
        "fast commands at rev >= 3 must wait on engine_sync_gate rather than overtaking rev 2"
    );

    // Unblock Thread A and wait for both threads to finish.
    release_tx.send(()).expect("release Thread A");

    let snap_rev_4 = snap_rx
        .recv_timeout(SYNC_TEST_TIMEOUT)
        .expect("Thread B must commit rev 4 after rev 3 sync");
    assert_eq!(snap_rev_4.revision_id, RevisionId::new(4));
    assert_eq!(snap_rev_4.active_ab_slot, AbSlot::OriginalA);

    done_a_rx
        .recv_timeout(SYNC_TEST_TIMEOUT)
        .expect("Thread A completion")
        .expect("BeginPreview must succeed");
    let (res_play, res_slot) = done_b_rx
        .recv_timeout(SYNC_TEST_TIMEOUT)
        .expect("Thread B completion");
    res_play.expect("SetPlaying(true) must succeed");
    res_slot.expect("SetAbSlot(OriginalA) must succeed");

    thread_a.join().expect("join Thread A");
    thread_b.join().expect("join Thread B");
    drop(snap_rx);
    let _ = observer_join;

    // Verify `EngineBridge` executed `rev = 2` (`SyncGraphs` + `SetActiveAbSlot(PreviewB)` + `ApplyTransport`)
    // strictly BEFORE `rev = 3` (`ApplyTransport`) and `rev = 4` (`SetActiveAbSlot(OriginalA)` + `ApplyTransport`).
    assert_eq!(
        bridge.observed_ops(),
        vec![
            BridgeOp::LiveMidi {
                target_track_index: Some(0),
                message: note_on,
            },
            BridgeOp::SyncGraphs {
                active_revision: RevisionId::new(2),
                has_preview: true,
                active_slot: AbSlot::PreviewB,
            },
            BridgeOp::SetActiveAbSlot(AbSlot::PreviewB),
            BridgeOp::ApplyTransport {
                is_playing: false,
                seek: None,
            },
            BridgeOp::ApplyTransport {
                is_playing: true,
                seek: None,
            },
            BridgeOp::SetActiveAbSlot(AbSlot::OriginalA),
            BridgeOp::ApplyTransport {
                is_playing: true,
                seek: None,
            },
        ]
    );

    // Final state on `EngineBridge` matches `backend.snapshot()` at `rev = 4`.
    let final_snap = backend.snapshot();
    assert_eq!(final_snap.revision_id, RevisionId::new(4));
    assert!(final_snap.transport.is_playing);
    assert_eq!(final_snap.active_ab_slot, AbSlot::OriginalA);
    assert!(final_snap.has_pending_preview);
    assert_eq!(
        bridge.resident_state(),
        ResidentBridgeState {
            is_playing: true,
            active_slot: AbSlot::OriginalA,
            has_preview: true,
        }
    );
}

#[test]
fn engine_sync_gate_serializes_open_project_against_concurrent_transport() {
    let temp_dir = std::env::temp_dir().join(format!(
        "isor_open_sync_gate_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("unix epoch")
            .as_nanos()
    ));
    save_isor_folder(&temp_dir, &SessionState::default()).expect("save temp .isor project");

    let bridge = Arc::new(GatedOrderBridge::new(48_000));
    let bridge_dyn: Arc<dyn EngineBridge> = Arc::clone(&bridge) as Arc<dyn EngineBridge>;
    let backend = SessionBackend::with_engine_bridge(SessionState::default(), bridge_dyn);

    let (snap_rx, _observer_join) = spawn_snapshot_observer(&backend);
    let _ = snap_rx
        .recv_timeout(SYNC_TEST_TIMEOUT)
        .expect("initial subscription snapshot");

    bridge.clear_ops();
    let (entered_rx, release_tx) = bridge.arm_pause_next_graph_sync();

    let backend_a = backend.clone();
    let open_path = temp_dir.clone();
    let (done_a_tx, done_a_rx) = mpsc::channel();
    let thread_a = thread::spawn(move || {
        let res = backend_a.send_command(ProjectCommand::OpenProject { path: open_path });
        let _ = done_a_tx.send(res);
    });

    let paused_rev = entered_rx
        .recv_timeout(SYNC_TEST_TIMEOUT)
        .expect("OpenProject must enter sync_session_graphs");
    assert_eq!(paused_rev, RevisionId::new(1));
    let opened_snap = snap_rx
        .recv_timeout(SYNC_TEST_TIMEOUT)
        .expect("OpenProject SnapshotUpdated");
    assert_eq!(opened_snap.revision_id, RevisionId::new(1));
    assert!(!opened_snap.transport.is_playing);

    // Non-blocking snapshot read while OpenProject holds `engine_sync_gate`.
    let (probe_tx, probe_rx) = mpsc::channel();
    let backend_probe = backend.clone();
    let probe_thread = thread::spawn(move || {
        let _ = probe_tx.send(backend_probe.snapshot().revision_id);
    });
    assert_eq!(
        probe_rx
            .recv_timeout(SYNC_TEST_TIMEOUT)
            .expect("snapshot() must not block during OpenProject sync"),
        RevisionId::new(1)
    );
    probe_thread.join().expect("join probe");

    // Concurrent `SetPlaying(true)` at `rev = 2` must wait on `engine_sync_gate` so `OpenProject`
    // cannot overwrite `is_playing` back to `false`.
    let backend_b = backend.clone();
    let (done_b_tx, done_b_rx) = mpsc::channel();
    let thread_b = thread::spawn(move || {
        let res = backend_b.send_command(ProjectCommand::SetPlaying(true));
        let _ = done_b_tx.send(res);
    });

    let playing_snap = snap_rx
        .recv_timeout(SYNC_TEST_TIMEOUT)
        .expect("SetPlaying(true) SnapshotUpdated at rev 2");
    assert_eq!(playing_snap.revision_id, RevisionId::new(2));
    assert!(playing_snap.transport.is_playing);
    assert!(
        bridge.observed_ops().is_empty(),
        "SetPlaying(true) must not overtake OpenProject on EngineBridge"
    );

    release_tx.send(()).expect("release OpenProject");

    done_a_rx
        .recv_timeout(SYNC_TEST_TIMEOUT)
        .expect("OpenProject completion")
        .expect("OpenProject succeeds");
    done_b_rx
        .recv_timeout(SYNC_TEST_TIMEOUT)
        .expect("SetPlaying completion")
        .expect("SetPlaying succeeds");
    thread_a.join().expect("join Thread A");
    thread_b.join().expect("join Thread B");

    let _ = std::fs::remove_dir_all(&temp_dir);

    assert_eq!(
        bridge.observed_ops(),
        vec![
            BridgeOp::SyncGraphs {
                active_revision: RevisionId::new(1),
                has_preview: false,
                active_slot: AbSlot::OriginalA,
            },
            BridgeOp::ApplyTransport {
                is_playing: false,
                seek: Some(SamplePos::ZERO),
            },
            BridgeOp::ApplyTransport {
                is_playing: true,
                seek: None,
            },
        ]
    );
    assert!(backend.snapshot().transport.is_playing);
    assert!(bridge.resident_state().is_playing);
}

#[derive(Clone, Debug, PartialEq)]
enum SlotSyncTrace {
    SyncGraphs {
        base_bpm: f64,
        preview_bpm: Option<f64>,
        active_slot: AbSlot,
    },
    SetAbSlot(AbSlot),
    ApplyTransport {
        bpm: f64,
        loop_range: Option<LoopRange>,
    },
}

#[derive(Clone, Debug)]
struct SimulatedEngineSlots {
    slot_a_bpm: f64,
    slot_b_bpm: Option<f64>,
    active_slot: AbSlot,
    loop_end_samples: Option<u64>,
    trace: Vec<SlotSyncTrace>,
}

struct SlotIsolationAuditBridge {
    telemetry: Arc<AtomicTelemetryBank>,
    state: Mutex<SimulatedEngineSlots>,
}

impl SlotIsolationAuditBridge {
    fn new(sample_rate: u32) -> Self {
        Self {
            telemetry: Arc::new(AtomicTelemetryBank::new(sample_rate)),
            state: Mutex::new(SimulatedEngineSlots {
                slot_a_bpm: 120.0,
                slot_b_bpm: None,
                active_slot: AbSlot::OriginalA,
                loop_end_samples: None,
                trace: Vec::new(),
            }),
        }
    }

    fn loop_end_for(transport: &TransportMeta, sample_rate: u32) -> Option<u64> {
        let lr = transport.loop_range?;
        if !lr.enabled {
            return None;
        }
        let bars = u64::from(lr.end_bar.saturating_sub(lr.start_bar));
        let beats_per_bar = f64::from(transport.time_signature.numerator())
            * (4.0 / f64::from(transport.time_signature.denominator()));
        let total_beats = (bars as f64) * beats_per_bar;
        Some(((total_beats * 60.0 / transport.bpm) * f64::from(sample_rate)).round() as u64)
    }

    fn take_trace(&self) -> Vec<SlotSyncTrace> {
        std::mem::take(&mut self.state.lock().expect("audit lock").trace)
    }

    fn snapshot_slots(&self) -> SimulatedEngineSlots {
        self.state.lock().expect("audit lock").clone()
    }
}

impl EngineBridge for SlotIsolationAuditBridge {
    fn telemetry(&self) -> Arc<dyn RealtimeTelemetryReader> {
        Arc::clone(&self.telemetry) as Arc<dyn RealtimeTelemetryReader>
    }

    fn sync_session_graphs(
        &self,
        base_snapshot: &SessionViewSnapshot,
        preview_snapshot: Option<&SessionViewSnapshot>,
        active_slot: AbSlot,
    ) -> Result<(), ProtocolError> {
        let sr = self.telemetry.sample_rate();
        let mut guard = self.state.lock().expect("audit lock");
        guard.slot_a_bpm = base_snapshot.transport.bpm;
        guard.slot_b_bpm = preview_snapshot.map(|p| p.transport.bpm);
        guard.active_slot = active_slot;
        let active_transport = match (active_slot, preview_snapshot) {
            (AbSlot::PreviewB, Some(prev)) => &prev.transport,
            _ => &base_snapshot.transport,
        };
        guard.loop_end_samples = Self::loop_end_for(active_transport, sr);
        guard.trace.push(SlotSyncTrace::SyncGraphs {
            base_bpm: base_snapshot.transport.bpm,
            preview_bpm: preview_snapshot.map(|p| p.transport.bpm),
            active_slot,
        });
        Ok(())
    }

    fn apply_transport(
        &self,
        transport: &TransportMeta,
        seek: Option<SamplePos>,
    ) -> Result<(), ProtocolError> {
        if let Some(pos) = seek {
            self.telemetry.set_playhead_samples(pos.as_u64());
        }
        self.telemetry.set_rt_playing(transport.is_playing);

        let sr = self.telemetry.sample_rate();
        let mut guard = self.state.lock().expect("audit lock");
        // Mirrors `AudioEngine::apply_transport` active-slot isolation: compares and updates only
        // the currently active slot's cached graph BPM, never overwriting `slot_a` while in `PreviewB`.
        match guard.active_slot {
            AbSlot::PreviewB if guard.slot_b_bpm.is_some() => {
                guard.slot_b_bpm = Some(transport.bpm);
            }
            _ => {
                guard.slot_a_bpm = transport.bpm;
            }
        }
        guard.loop_end_samples = Self::loop_end_for(transport, sr);
        guard.trace.push(SlotSyncTrace::ApplyTransport {
            bpm: transport.bpm,
            loop_range: transport.loop_range,
        });
        Ok(())
    }

    fn set_active_ab_slot(&self, slot: AbSlot) -> Result<(), ProtocolError> {
        let mut guard = self.state.lock().expect("audit lock");
        guard.active_slot = slot;
        guard.trace.push(SlotSyncTrace::SetAbSlot(slot));
        Ok(())
    }

    fn send_live_midi(
        &self,
        _target_track_id: Option<&TrackId>,
        _target_track_index: Option<u16>,
        message: LiveMidiMessage,
        _source: LiveMidiSource,
    ) -> Result<(), ProtocolError> {
        self.telemetry.record_midi_message(message);
        Ok(())
    }
}

#[test]
fn preview_b_tempo_mutation_ab_switch_revert_accept_undo_redo_preserve_slot_a_and_loop_bounds() {
    use isor_protocol::{ActionPillTarget, CrewRole, McpToolId};
    use isor_session::PreviewMutationPlan;

    let bridge = Arc::new(SlotIsolationAuditBridge::new(48_000));
    let bridge_dyn: Arc<dyn EngineBridge> = Arc::clone(&bridge) as Arc<dyn EngineBridge>;

    let initial_88 = SessionState::default().with_bpm(88.0).expect("88 bpm");
    let backend = SessionBackend::with_engine_bridge(initial_88, bridge_dyn);
    let loop_two_bars = LoopRange::new(1, 3, true).expect("loop 1..3");
    backend
        .send_command(ProjectCommand::SetLoopRange(Some(loop_two_bars)))
        .expect("enable loop 1..3");
    backend
        .send_command(ProjectCommand::SetPlaying(true))
        .expect("start playback");
    let _ = bridge.take_trace();

    // 1. `@producer` mutates `PreviewB` to `96.0 BPM` (`session.set_globals`):
    // `execute_engine_sync` MUST run `SyncGraphs` -> `SetAbSlot(PreviewB)` -> `ApplyTransport(96.0)`.
    let _ = backend
        .apply_preview_mutation(
            CrewRole::Producer,
            McpToolId::SessionSetGlobals,
            None,
            |state| {
                let next_state = state.with_bpm(96.0)?;
                Ok(PreviewMutationPlan {
                    next_state,
                    summary: "Bump tempo to 96 BPM".to_owned(),
                    target: ActionPillTarget::default(),
                    staged_rel_path: None,
                    output: (),
                })
            },
        )
        .expect("preview 96 bpm mutation");

    assert_eq!(
        bridge.take_trace(),
        vec![
            SlotSyncTrace::SyncGraphs {
                base_bpm: 88.0,
                preview_bpm: Some(96.0),
                active_slot: AbSlot::PreviewB,
            },
            SlotSyncTrace::SetAbSlot(AbSlot::PreviewB),
            SlotSyncTrace::ApplyTransport {
                bpm: 96.0,
                loop_range: Some(loop_two_bars),
            },
        ]
    );
    let after_preview = bridge.snapshot_slots();
    assert_eq!(after_preview.slot_a_bpm, 88.0);
    assert_eq!(after_preview.slot_b_bpm, Some(96.0));
    assert_eq!(after_preview.loop_end_samples, Some(240_000));

    // Seeking while in `PreviewB` keeps `slot_a` strictly at `88.0 BPM`.
    backend
        .send_command(ProjectCommand::Seek(SamplePos::new(120_000)))
        .expect("seek in PreviewB");
    let _ = bridge.take_trace();
    assert_eq!(bridge.snapshot_slots().slot_a_bpm, 88.0);

    // 2. Switch `PreviewB (96 BPM) -> OriginalA (88 BPM)`: `SetAbSlot(OriginalA)` MUST precede
    // `ApplyTransport(88.0 BPM)` so neither `slot_a` nor `slot_b` is clobbered and `loop_end_samples`
    // updates immediately to `261_818` (`88 BPM`).
    backend
        .send_command(ProjectCommand::ToggleAbSlot)
        .expect("toggle B -> A");
    assert_eq!(
        bridge.take_trace(),
        vec![
            SlotSyncTrace::SetAbSlot(AbSlot::OriginalA),
            SlotSyncTrace::ApplyTransport {
                bpm: 88.0,
                loop_range: Some(loop_two_bars),
            },
        ]
    );
    let on_a = bridge.snapshot_slots();
    assert_eq!(on_a.slot_a_bpm, 88.0);
    assert_eq!(on_a.slot_b_bpm, Some(96.0));
    assert_eq!(on_a.loop_end_samples, Some(261_818));

    // Switch back `OriginalA -> PreviewB` via `SetAbSlot(PreviewB)` and then `RevertPreview`.
    backend
        .send_command(ProjectCommand::SetAbSlot(AbSlot::PreviewB))
        .expect("set slot B");
    assert_eq!(
        bridge.take_trace(),
        vec![
            SlotSyncTrace::SetAbSlot(AbSlot::PreviewB),
            SlotSyncTrace::ApplyTransport {
                bpm: 96.0,
                loop_range: Some(loop_two_bars),
            },
        ]
    );
    assert_eq!(bridge.snapshot_slots().loop_end_samples, Some(240_000));

    backend
        .send_command(ProjectCommand::RevertPreview)
        .expect("revert preview");
    assert_eq!(
        bridge.take_trace(),
        vec![
            SlotSyncTrace::SyncGraphs {
                base_bpm: 88.0,
                preview_bpm: None,
                active_slot: AbSlot::OriginalA,
            },
            SlotSyncTrace::SetAbSlot(AbSlot::OriginalA),
            SlotSyncTrace::ApplyTransport {
                bpm: 88.0,
                loop_range: Some(loop_two_bars),
            },
        ]
    );
    let after_revert = bridge.snapshot_slots();
    assert_eq!(after_revert.slot_a_bpm, 88.0);
    assert_eq!(after_revert.slot_b_bpm, None);
    assert_eq!(after_revert.loop_end_samples, Some(261_818));

    // 3. Verify `BeginPreview` -> `SetBpm(96.0)` -> `AcceptPreview` -> `Undo` -> `Redo` also keep
    // transport loop bounds synchronized across every history transition.
    backend
        .send_command(ProjectCommand::BeginPreview {
            summary: "Try 96 BPM".to_owned(),
        })
        .expect("begin preview");
    backend
        .send_command(ProjectCommand::SetBpm(96.0))
        .expect("set 96 bpm in preview");
    backend
        .send_command(ProjectCommand::AcceptPreview)
        .expect("accept 96 bpm");
    assert_eq!(bridge.snapshot_slots().slot_a_bpm, 96.0);
    assert_eq!(bridge.snapshot_slots().loop_end_samples, Some(240_000));

    let _ = bridge.take_trace();
    backend
        .send_command(ProjectCommand::Undo)
        .expect("undo to 88 bpm");
    assert_eq!(
        bridge.take_trace(),
        vec![
            SlotSyncTrace::SyncGraphs {
                base_bpm: 88.0,
                preview_bpm: None,
                active_slot: AbSlot::OriginalA,
            },
            SlotSyncTrace::ApplyTransport {
                bpm: 88.0,
                loop_range: Some(loop_two_bars),
            },
        ]
    );
    assert_eq!(bridge.snapshot_slots().loop_end_samples, Some(261_818));

    backend
        .send_command(ProjectCommand::Redo)
        .expect("redo to 96 bpm");
    assert_eq!(
        bridge.take_trace(),
        vec![
            SlotSyncTrace::SyncGraphs {
                base_bpm: 96.0,
                preview_bpm: None,
                active_slot: AbSlot::OriginalA,
            },
            SlotSyncTrace::ApplyTransport {
                bpm: 96.0,
                loop_range: Some(loop_two_bars),
            },
        ]
    );
    assert_eq!(bridge.snapshot_slots().loop_end_samples, Some(240_000));
}
