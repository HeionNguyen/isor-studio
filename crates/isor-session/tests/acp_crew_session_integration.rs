//! Integration tests for standalone ACP harness selection, Quick-Choice replies,
//! turn cancellation, and `SessionBackend` Studio Crew event helpers.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use isor_core::{DEFAULT_SAMPLE_RATE, SamplePos, TrackId};
use isor_protocol::{
    AbSlot, AcpHarnessKind, AtomicTelemetryBank, BackendEvent, CrewChatRequest, CrewRole,
    CrewRoutingMode, CrewTurnEvent, EngineBridge, FormatError, LiveMidiMessage, LiveMidiSource,
    MockStudioBackend, ProjectCommand, ProtocolError, QuickChoiceOption, QuickChoicePrompt,
    QuickChoiceReply, RealtimeTelemetryReader, SessionViewSnapshot, StudioBackendHandle,
    TransportMeta, TurnId,
};
use isor_session::{SessionBackend, SessionState, SessionStore, SessionTelemetry};

struct CountingEngineBridge {
    telemetry: Arc<AtomicTelemetryBank>,
    graph_sync_calls: AtomicUsize,
    transport_calls: AtomicUsize,
    ab_slot_calls: AtomicUsize,
}

impl CountingEngineBridge {
    fn new(sample_rate: u32) -> Self {
        Self {
            telemetry: Arc::new(AtomicTelemetryBank::new(sample_rate)),
            graph_sync_calls: AtomicUsize::new(0),
            transport_calls: AtomicUsize::new(0),
            ab_slot_calls: AtomicUsize::new(0),
        }
    }

    fn counts(&self) -> (usize, usize, usize) {
        (
            self.graph_sync_calls.load(Ordering::Acquire),
            self.transport_calls.load(Ordering::Acquire),
            self.ab_slot_calls.load(Ordering::Acquire),
        )
    }
}

impl EngineBridge for CountingEngineBridge {
    fn telemetry(&self) -> Arc<dyn RealtimeTelemetryReader> {
        Arc::clone(&self.telemetry) as Arc<dyn RealtimeTelemetryReader>
    }

    fn sync_session_graphs(
        &self,
        _base_snapshot: &SessionViewSnapshot,
        _preview_snapshot: Option<&SessionViewSnapshot>,
        _active_slot: AbSlot,
    ) -> Result<(), ProtocolError> {
        self.graph_sync_calls.fetch_add(1, Ordering::AcqRel);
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
        self.transport_calls.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    fn set_active_ab_slot(&self, _slot: AbSlot) -> Result<(), ProtocolError> {
        self.ab_slot_calls.fetch_add(1, Ordering::AcqRel);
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

fn drain_events(rx: &isor_protocol::async_channel::Receiver<BackendEvent>) -> Vec<BackendEvent> {
    let mut events = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        events.push(ev);
    }
    events
}

#[test]
fn session_store_handles_acp_and_crew_commands_without_revision_bump_or_history_pollution()
-> Result<(), Box<dyn std::error::Error>> {
    let mut store = SessionStore::new(SessionState::default());
    assert_eq!(store.selected_harness(), AcpHarnessKind::AgyAcp);

    // Build Undo and Redo history so we can verify zero history mutation.
    let _ = store.apply_command(ProjectCommand::SetTitle("Crew Groove".to_owned()))?;
    let _ = store.apply_command(ProjectCommand::SetBpm(98.0))?;
    let _ = store.apply_command(ProjectCommand::Undo)?;
    assert_eq!(store.undo_depth(), 1);
    assert_eq!(store.redo_depth(), 1);
    let baseline_rev = store.revision_id();

    let snap_after_harness =
        store.apply_command(ProjectCommand::SetAcpHarness(AcpHarnessKind::Codex))?;
    assert_eq!(store.selected_harness(), AcpHarnessKind::Codex);
    assert_eq!(snap_after_harness.revision_id, baseline_rev);
    assert_eq!(store.undo_depth(), 1);
    assert_eq!(store.redo_depth(), 1);

    let reply = QuickChoiceReply::new(
        Some(TurnId::new(1)),
        CrewRole::Producer,
        "neo-soul",
        "Neo-soul halftime",
    )?;
    let snap_after_choice = store.apply_command(ProjectCommand::SelectQuickChoice(reply))?;
    assert_eq!(snap_after_choice.revision_id, baseline_rev);
    assert_eq!(store.undo_depth(), 1);
    assert_eq!(store.redo_depth(), 1);

    // Malformed QuickChoiceReply with blank option_id is rejected without mutating revision.
    let invalid_reply = QuickChoiceReply {
        turn_id: Some(TurnId::new(1)),
        role: CrewRole::Producer,
        option_id: Arc::from("   "),
        option_label: Arc::from("Valid label"),
    };
    let err = store.apply_command(ProjectCommand::SelectQuickChoice(invalid_reply));
    assert!(matches!(
        err,
        Err(ProtocolError::Format(FormatError::EmptyField {
            field: "quick_choice_reply.option_id"
        }))
    ));
    assert_eq!(store.revision_id(), baseline_rev);

    // CancelCrewTurn succeeds both with explicit TurnId and active-turn wildcard None.
    let snap_cancel_one = store.apply_command(ProjectCommand::CancelCrewTurn {
        turn_id: Some(TurnId::new(1)),
    })?;
    let snap_cancel_all = store.apply_command(ProjectCommand::CancelCrewTurn { turn_id: None })?;
    assert_eq!(snap_cancel_one.revision_id, baseline_rev);
    assert_eq!(snap_cancel_all.revision_id, baseline_rev);
    assert_eq!(store.undo_depth(), 1);
    assert_eq!(store.redo_depth(), 1);

    // Works cleanly while a PreviewBranch is pending as well.
    let preview_snap = store.apply_command(ProjectCommand::BeginPreview {
        summary: "Draft arrangement".to_owned(),
    })?;
    let preview_rev = preview_snap.revision_id;
    let after_claude =
        store.apply_command(ProjectCommand::SetAcpHarness(AcpHarnessKind::ClaudeCode))?;
    assert_eq!(store.selected_harness(), AcpHarnessKind::ClaudeCode);
    assert_eq!(after_claude.revision_id, preview_rev);
    assert!(after_claude.has_pending_preview);

    Ok(())
}

#[test]
fn session_backend_acp_commands_match_mock_backend_and_avoid_spurious_snapshots_or_engine_sync()
-> Result<(), Box<dyn std::error::Error>> {
    let bridge = Arc::new(CountingEngineBridge::new(DEFAULT_SAMPLE_RATE));
    let backend = SessionBackend::with_engine_bridge(
        SessionState::default(),
        Arc::clone(&bridge) as Arc<dyn EngineBridge>,
    );
    let mock = MockStudioBackend::new(backend.snapshot());

    // Initial constructor performs 1 graph sync and 1 transport sync.
    assert_eq!(bridge.counts(), (1, 1, 0));

    let rx_real = backend.subscribe_events();
    let rx_mock = mock.subscribe_events();

    // Drain initial SnapshotUpdated emitted on subscription.
    assert_eq!(drain_events(&rx_real).len(), 1);
    assert_eq!(drain_events(&rx_mock).len(), 1);

    let baseline_rev = backend.snapshot().revision_id;
    assert_eq!(backend.selected_harness(), AcpHarnessKind::AgyAcp);
    assert_eq!(mock.selected_harness(), AcpHarnessKind::AgyAcp);

    // 1. SetAcpHarness updates selected_harness and emits ONLY BackendEvent::HarnessSelected.
    backend.send_command(ProjectCommand::SetAcpHarness(AcpHarnessKind::Codex))?;
    mock.send_command(ProjectCommand::SetAcpHarness(AcpHarnessKind::Codex))?;

    assert_eq!(backend.selected_harness(), AcpHarnessKind::Codex);
    assert_eq!(mock.selected_harness(), AcpHarnessKind::Codex);
    assert_eq!(
        drain_events(&rx_real),
        vec![BackendEvent::HarnessSelected(AcpHarnessKind::Codex)]
    );
    assert_eq!(
        drain_events(&rx_mock),
        vec![BackendEvent::HarnessSelected(AcpHarnessKind::Codex)]
    );

    // 2. SelectQuickChoice validates, records reply, and emits zero SnapshotUpdated events.
    let reply = QuickChoiceReply::new(
        Some(TurnId::new(3)),
        CrewRole::Sound,
        "warm-rhodes",
        "Warm tine saturation",
    )?;
    backend.send_command(ProjectCommand::SelectQuickChoice(reply.clone()))?;
    mock.send_command(ProjectCommand::SelectQuickChoice(reply.clone()))?;

    assert_eq!(
        backend.recorded_quick_choice_replies(),
        mock.recorded_quick_choice_replies()
    );
    assert_eq!(backend.recorded_quick_choice_replies(), vec![reply]);

    let bad_reply = QuickChoiceReply {
        turn_id: None,
        role: CrewRole::Sound,
        option_id: Arc::from("ok"),
        option_label: Arc::from(""),
    };
    assert!(
        backend
            .send_command(ProjectCommand::SelectQuickChoice(bad_reply.clone()))
            .is_err()
    );
    assert!(
        mock.send_command(ProjectCommand::SelectQuickChoice(bad_reply))
            .is_err()
    );
    assert_eq!(backend.recorded_quick_choice_replies().len(), 1);

    // 3. CancelCrewTurn records target turn IDs without SnapshotUpdated or EngineBridge churn.
    backend.send_command(ProjectCommand::CancelCrewTurn {
        turn_id: Some(TurnId::new(3)),
    })?;
    backend.send_command(ProjectCommand::CancelCrewTurn { turn_id: None })?;
    mock.send_command(ProjectCommand::CancelCrewTurn {
        turn_id: Some(TurnId::new(3)),
    })?;
    mock.send_command(ProjectCommand::CancelCrewTurn { turn_id: None })?;

    assert_eq!(backend.cancelled_turn_ids(), mock.cancelled_turn_ids());
    assert_eq!(
        backend.cancelled_turn_ids(),
        vec![Some(TurnId::new(3)), None]
    );

    assert!(drain_events(&rx_real).is_empty());
    assert!(drain_events(&rx_mock).is_empty());
    assert_eq!(backend.snapshot().revision_id, baseline_rev);
    assert_eq!(bridge.counts(), (1, 1, 0));

    Ok(())
}

#[test]
fn session_backend_crew_turn_helpers_allocate_monotonic_ids_and_force_send_under_overflow()
-> Result<(), Box<dyn std::error::Error>> {
    let backend = SessionBackend::default();
    let rx_fast = backend.subscribe_events();
    let _ = drain_events(&rx_fast);

    let t1 = backend.allocate_turn_id();
    let t2 = backend.allocate_turn_id();
    let t3 = backend.submit_chat_turn(CrewChatRequest::new(
        "@composer lay down a 4-bar minor 9th chord progression",
        Some(CrewRole::Composer),
    )?)?;
    assert_eq!(t1, TurnId::new(1));
    assert_eq!(t2, TurnId::new(2));
    assert_eq!(t3, TurnId::new(3));
    let _ = drain_events(&rx_fast);

    backend.emit_harness_selected(AcpHarnessKind::ClaudeCode);
    assert_eq!(backend.selected_harness(), AcpHarnessKind::ClaudeCode);

    backend.emit_turn_started(t1, CrewRole::Producer);

    let routed = CrewTurnEvent::TurnRouted {
        turn_id: t1,
        mode: CrewRoutingMode::ParallelCrew,
        initial_role: CrewRole::Producer,
        harness: AcpHarnessKind::ClaudeCode,
    };
    let spawned = CrewTurnEvent::RoleSpawned {
        turn_id: t1,
        role: CrewRole::Producer,
        reused_warm: false,
    };
    let chunk = CrewTurnEvent::RoleMessageChunk {
        turn_id: t1,
        role: CrewRole::Producer,
        text: Arc::from("Setting 92 BPM pocket and handing off to @composer + @sound."),
        is_thought: false,
    };
    let handoff = CrewTurnEvent::HandoffTriggered {
        turn_id: t1,
        from: CrewRole::Producer,
        targets: Arc::from([CrewRole::Composer, CrewRole::Sound]),
        parallel: true,
        hop: 1,
    };
    let choice_prompt = QuickChoicePrompt::new(
        Some(t1),
        CrewRole::Producer,
        "Select drum kit character",
        vec![
            QuickChoiceOption::new("dusty", "Dusty 12-bit", None)?,
            QuickChoiceOption::new("clean", "Clean studio kit", None)?,
        ],
    )?;
    let quick_choice_ev = CrewTurnEvent::QuickChoiceRequested(choice_prompt);
    let finished = CrewTurnEvent::TurnFinished {
        turn_id: t1,
        mode: CrewRoutingMode::ParallelCrew,
        completed_roles: Arc::from([
            CrewRole::Producer,
            CrewRole::Composer,
            CrewRole::Sound,
            CrewRole::Mixer,
        ]),
        has_pending_preview: true,
    };

    for ev in [
        routed.clone(),
        spawned.clone(),
        chunk.clone(),
        handoff.clone(),
        quick_choice_ev.clone(),
        finished.clone(),
    ] {
        ev.validate()?;
        backend.emit_crew_turn_event(ev);
    }
    backend.emit_turn_completed(t1);

    let fast_events = drain_events(&rx_fast);
    assert_eq!(
        fast_events,
        vec![
            BackendEvent::HarnessSelected(AcpHarnessKind::ClaudeCode),
            BackendEvent::TurnStarted {
                turn_id: t1,
                role: CrewRole::Producer,
            },
            BackendEvent::CrewTurn(routed.clone()),
            BackendEvent::CrewTurn(spawned.clone()),
            BackendEvent::CrewTurn(chunk.clone()),
            BackendEvent::CrewTurn(handoff.clone()),
            BackendEvent::CrewTurn(quick_choice_ev.clone()),
            BackendEvent::CrewTurn(finished.clone()),
            BackendEvent::TurnCompleted { turn_id: t1 },
        ]
    );
    assert_eq!(
        backend.recorded_crew_turn_events(),
        vec![
            routed.clone(),
            spawned.clone(),
            chunk.clone(),
            handoff.clone(),
            quick_choice_ev.clone(),
            finished.clone(),
        ]
    );

    // Bounded subscriber (`event_capacity = 4`) receiving > 10 events without draining:
    // `force_send` must evict older stale items and retain the 4 newest events ending in `TurnCompleted`.
    let small_backend = SessionBackend::with_config(
        SessionStore::new(SessionState::default()),
        4,
        Arc::new(SessionTelemetry::new(DEFAULT_SAMPLE_RATE)),
    );
    let rx_full = small_backend.subscribe_events();
    small_backend.emit_harness_selected(AcpHarnessKind::ClaudeCode);
    small_backend.emit_turn_started(t1, CrewRole::Producer);
    for ev in [
        routed,
        spawned,
        chunk,
        handoff,
        quick_choice_ev,
        finished.clone(),
    ] {
        small_backend.emit_crew_turn_event(ev);
    }
    small_backend.emit_turn_completed(t1);

    let retained_tail = drain_events(&rx_full);
    assert_eq!(retained_tail.len(), 4);
    assert_eq!(
        retained_tail.get(2),
        Some(&BackendEvent::CrewTurn(finished))
    );
    assert_eq!(
        retained_tail.get(3),
        Some(&BackendEvent::TurnCompleted { turn_id: t1 })
    );

    Ok(())
}
