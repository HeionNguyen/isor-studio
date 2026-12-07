//! Slice 03 integration tests for `SessionBackend` + `EngineBridge`, `SessionTelemetry`,
//! and zero-churn real-time `ProjectCommand::SendLiveMidi` routing.

use std::sync::{Arc, Mutex};
use isor_core::{Pitch, RevisionId, SamplePos, TimeSignature, TrackId};
use isor_protocol::{
    AbSlot, AtomicTelemetryBank, BackendEvent, EngineBridge, LiveMidiMessage, LiveMidiSource,
    LoopRange, MidiChannel, ProjectCommand, ProtocolError, RealtimeTelemetryReader,
    SessionViewSnapshot, StereoPeakRms, StudioBackendHandle, TrackKind, TransportMeta,
};
use isor_session::{SessionBackend, SessionState};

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
        self.inner.lock().expect("lock").graph_syncs.push(RecordedGraphSync {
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
    assert!(!telemetry.midi_in_active(), "releasing sole active note clears midi_in_active");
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
    let note_on_g = LiveMidiMessage::note_on(
        MidiChannel::CH1,
        Pitch::from_midi(67).expect("G4"),
        96,
    )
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
    assert_eq!(bridge.graph_syncs().last().expect("sync").base_track_count, 2);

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
