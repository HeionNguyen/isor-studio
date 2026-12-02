use isor_core::{RevisionId, SamplePos};
use isor_protocol::{
    AbSlot, BackendEvent, CrewChatRequest, CrewRole, LoopRange, MockStudioBackend, ProjectCommand,
    ProtocolError, SessionViewSnapshot, StereoPeakRms, StudioBackendHandle, TurnId,
};

#[test]
fn mock_studio_backend_commands_events_and_lock_free_telemetry() -> Result<(), ProtocolError> {
    let backend = MockStudioBackend::new(SessionViewSnapshot::default());
    let rx = backend.subscribe_events();

    // Initial subscription receives current baseline snapshot immediately.
    let initial = rx.try_recv();
    assert!(matches!(
        initial,
        Ok(BackendEvent::SnapshotUpdated(ref s)) if s.revision_id == RevisionId::INITIAL
    ));

    // Telemetry updates and reads without allocation.
    backend.mock_telemetry().set_rt_cpu_load_permille(145);
    backend.mock_telemetry().set_track_meters(&[
        StereoPeakRms {
            peak_l: 0.75,
            peak_r: 0.70,
            rms_l: 0.35,
            rms_r: 0.32,
        },
        StereoPeakRms {
            peak_l: 0.50,
            peak_r: 0.48,
            rms_l: 0.20,
            rms_r: 0.19,
        },
    ]);

    backend.send_command(ProjectCommand::SetBpm(86.0))?;
    backend.send_command(ProjectCommand::Seek(SamplePos::new(96_000)))?;
    backend.send_command(ProjectCommand::ToggleAbSlot)?;
    backend.send_command(ProjectCommand::SetLoopRange(Some(LoopRange {
        start_bar: 5,
        end_bar: 13,
        enabled: true,
    })))?;

    let snap = backend.snapshot();
    assert_eq!(snap.revision_id, RevisionId::new(4));
    assert_eq!(snap.transport.bpm, 86.0);
    assert_eq!(snap.active_ab_slot, AbSlot::PreviewB);

    let telemetry = backend.telemetry();
    assert_eq!(telemetry.playhead_samples(), 96_000);
    assert_eq!(telemetry.sample_rate(), 48_000);
    assert_eq!(telemetry.rt_cpu_load_permille(), 145);

    let mut meters = [StereoPeakRms::default(); 3];
    telemetry.read_track_meters(&mut meters);
    assert_eq!(meters[0].peak_l, 0.75);
    assert_eq!(meters[1].peak_r, 0.48);
    assert_eq!(meters[2], StereoPeakRms::default());

    let turn_id = backend.submit_chat_turn(CrewChatRequest {
        prompt: "Create warm 8-bar Lo-Fi Rhodes intro".to_owned(),
        explicit_target: Some(CrewRole::Composer),
    })?;
    assert_eq!(turn_id, TurnId(1));
    assert_eq!(backend.recorded_commands().len(), 4);
    assert_eq!(backend.recorded_chat_turns().len(), 1);

    // Invalid BPM and empty prompt are rejected with typed ProtocolError.
    assert!(backend.send_command(ProjectCommand::SetBpm(0.0)).is_err());
    assert!(
        backend
            .submit_chat_turn(CrewChatRequest {
                prompt: "   ".to_owned(),
                explicit_target: None,
            })
            .is_err()
    );
    Ok(())
}
