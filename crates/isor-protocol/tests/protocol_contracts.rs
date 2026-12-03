use std::sync::Arc;

use isor_core::{BarBeat, RevisionId, SamplePos, SectionId, TrackId};
use isor_protocol::{
    AbSlot, BackendEvent, ChordEvent, ChordTrackTomlDto, CrewChatRequest, CrewRole,
    DEFAULT_EVENT_CHANNEL_CAPACITY, FxDeviceTomlDto, InstrumentTomlDto, LoopRange,
    MacroSlotTomlDto, MacroTargetTomlDto, MixerTomlDto, MockStudioBackend, MusicalDiffSummary,
    ProjectCommand, ProtocolError, RackTomlDto, SessionTomlDto, SessionViewSnapshot,
    SidechainRoute, SongSection, StereoPeakRms, StudioBackendHandle, TrackKind, TransportMeta,
    TurnId,
};

#[test]
fn mock_studio_backend_commands_events_and_lock_free_telemetry() -> Result<(), ProtocolError> {
    let backend = MockStudioBackend::new(SessionViewSnapshot::default());
    let rx = backend.subscribe_events();

    let initial = rx.try_recv();
    assert!(matches!(
        initial,
        Ok(BackendEvent::SnapshotUpdated(ref s)) if s.revision_id == RevisionId::INITIAL
    ));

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
    assert!(snap.can_undo);
    assert!(!snap.can_redo);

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

#[test]
fn mock_crud_undo_redo_and_ab_preview_lifecycle() -> Result<(), ProtocolError> {
    let backend = MockStudioBackend::default();
    let drums_id = TrackId::new("trk_drums")?;
    let rhodes_id = TrackId::new("trk_rhodes")?;
    let intro_id = SectionId::new("sec_intro")?;
    let verse_id = SectionId::new("sec_verse1")?;

    // Track CRUD + Sidechain cleanup when source track is removed.
    backend.send_command(ProjectCommand::AddTrack {
        track_id: drums_id.clone(),
        name: "BoomBap Kit".to_owned(),
        kind: TrackKind::Midi,
        register_hint: Some("percussion".to_owned()),
    })?;
    backend.send_command(ProjectCommand::AddTrack {
        track_id: rhodes_id.clone(),
        name: "Warm Rhodes".to_owned(),
        kind: TrackKind::Midi,
        register_hint: Some("C3..C5".to_owned()),
    })?;
    backend.send_command(ProjectCommand::SetTrackSidechain {
        track_id: rhodes_id.clone(),
        sidechain: Some(SidechainRoute::new(drums_id.clone(), -3.5, 140.0)?),
    })?;

    // Structural sharing: mutating Rhodes gain preserves Drums Arc pointer.
    let before_drums_arc = Arc::clone(&backend.snapshot().tracks[0]);
    backend.send_command(ProjectCommand::SetTrackGainDb {
        track_id: rhodes_id.clone(),
        gain_db: -4.5,
    })?;
    assert!(Arc::ptr_eq(&before_drums_arc, &backend.snapshot().tracks[0]));

    // Section CRUD & Chord CRUD.
    backend.send_command(ProjectCommand::AddSection(SongSection::new(
        intro_id.clone(),
        "Intro",
        1,
        4,
        "#4F6D7A",
    )?))?;
    backend.send_command(ProjectCommand::AddSection(SongSection::new(
        verse_id.clone(),
        "Verse 1",
        5,
        8,
        "#56A3A6",
    )?))?;
    backend.send_command(ProjectCommand::SetChordEvent(ChordEvent::parse_wire(
        "5.1: Fm9",
    )?))?;
    backend.send_command(ProjectCommand::SetChordEvent(ChordEvent::parse_wire(
        "1.1: DbMaj7",
    )?))?;

    let snap = backend.snapshot();
    assert_eq!(snap.sections.len(), 2);
    assert_eq!(snap.chords.len(), 2);
    assert_eq!(snap.chords[0].to_wire_string(), "1.1: DbMaj7");
    assert_eq!(snap.chords[1].to_wire_string(), "5.1: Fm9");

    backend.send_command(ProjectCommand::RemoveChordEvent {
        position: BarBeat::new(1, 1, 0),
    })?;
    assert_eq!(backend.snapshot().chords.len(), 1);
    backend.send_command(ProjectCommand::RemoveSection {
        section_id: intro_id,
    })?;
    assert_eq!(backend.snapshot().sections.len(), 1);

    // Preview B fork -> edit -> A/B toggle -> Revert leaves OriginalA intact.
    backend.send_command(ProjectCommand::BeginPreview {
        summary: "Darker Lo-Fi tempo".to_owned(),
    })?;
    backend.send_command(ProjectCommand::SetBpm(78.0))?;
    assert_eq!(backend.snapshot().transport.bpm, 78.0);
    backend.send_command(ProjectCommand::ToggleAbSlot)?;
    assert_eq!(backend.snapshot().active_ab_slot, AbSlot::OriginalA);
    assert_eq!(backend.snapshot().transport.bpm, 120.0);
    backend.send_command(ProjectCommand::RevertPreview)?;
    assert!(!backend.snapshot().has_pending_preview);
    assert_eq!(backend.snapshot().transport.bpm, 120.0);

    // Preview B fork -> edit -> Accept -> Undo restores 120.0 BPM; Redo reapplies 86.0 BPM.
    backend.send_command(ProjectCommand::BeginPreview {
        summary: "Set Lo-Fi 86 BPM".to_owned(),
    })?;
    backend.send_command(ProjectCommand::SetBpm(86.0))?;
    backend.send_command(ProjectCommand::AcceptPreview)?;
    assert!(!backend.snapshot().has_pending_preview);
    assert_eq!(backend.snapshot().transport.bpm, 86.0);

    backend.send_command(ProjectCommand::Undo)?;
    assert_eq!(backend.snapshot().transport.bpm, 120.0);
    assert!(backend.snapshot().can_redo);

    backend.send_command(ProjectCommand::Redo)?;
    assert_eq!(backend.snapshot().transport.bpm, 86.0);

    // Removing Drums cleans up Rhodes' sidechain reference cleanly.
    backend.send_command(ProjectCommand::RemoveTrack { track_id: drums_id })?;
    let after_rm = backend.snapshot();
    assert_eq!(after_rm.tracks.len(), 1);
    assert!(after_rm.tracks[0].sidechain.is_none());

    Ok(())
}

#[test]
fn toml_dtos_parse_spec_and_round_trip_with_zero_byte_drift() -> Result<(), Box<dyn std::error::Error>>
{
    let session_spec = r##"
schema_version = 1
title = "Midnight Lo-Fi"
bpm = 86.00
time_signature = [4, 4]
ppq = 960

[key_signature]
root = "F"
mode = "aeolian"
scale_lock = true

[[sections]]
id = "sec_intro"
name = "Intro"
bar_start = 1
length_bars = 4
color = "#4F6D7A"

[[sections]]
id = "sec_verse1"
name = "Verse 1"
bar_start = 5
length_bars = 8
color = "#56A3A6"

[chords]
events = [
  "1.1: Fm9", "3.1: DbMaj7",
  "5.1: Fm9", "7.1: Cm7", "9.1: DbMaj7", "11.1: C7b9"
]

[[tracks]]
id = "trk_drums"
name = "BoomBap Kit"
kind = "midi"
register_hint = "percussion"
score_file = "scores/trk_drums.score"
rack_file = "racks/trk_drums.rack.toml"

[[tracks]]
id = "trk_rhodes"
name = "Warm Rhodes"
kind = "midi"
register_hint = "C3..C5"
score_file = "scores/trk_rhodes.score"
rack_file = "racks/trk_rhodes.rack.toml"
"##;

    let parsed_session: SessionTomlDto = toml::from_str(session_spec)?;
    let serialized_session_1 = toml::to_string_pretty(&parsed_session)?;
    let reparsed_session: SessionTomlDto = toml::from_str(&serialized_session_1)?;
    let serialized_session_2 = toml::to_string_pretty(&reparsed_session)?;
    assert_eq!(parsed_session, reparsed_session);
    assert_eq!(serialized_session_1.as_bytes(), serialized_session_2.as_bytes());

    let mixer_spec = r#"
schema_version = 1

[master]
gain_db = 0.00
limiter_ceiling_dbtp = -1.00

[[strips]]
track_id = "trk_drums"
gain_db = -2.50
pan = 0.00
mute = false
solo = false
hpf_hz = 28.0

[[strips]]
track_id = "trk_rhodes"
gain_db = -4.50
pan = -0.12
mute = false
solo = false
hpf_hz = 135.0
sidechain_source = { track_id = "trk_drums", amount_db = -3.50, release_ms = 140.0 }
"#;

    let parsed_mixer: MixerTomlDto = toml::from_str(mixer_spec)?;
    let serialized_mixer_1 = toml::to_string_pretty(&parsed_mixer)?;
    let reparsed_mixer: MixerTomlDto = toml::from_str(&serialized_mixer_1)?;
    let serialized_mixer_2 = toml::to_string_pretty(&reparsed_mixer)?;
    assert_eq!(parsed_mixer, reparsed_mixer);
    assert_eq!(serialized_mixer_1.as_bytes(), serialized_mixer_2.as_bytes());

    let rack_spec = r#"
schema_version = 1
track_id = "trk_rhodes"

[instrument]
kind = "core.inst.keys"
preset = "vintage-mk1-warm"
params = { tine_bell = 0.2800, tremolo_depth = 0.3500, release_ms = 420.0 }

[[fx_chain]]
id = "fx_sat"
kind = "core.fx.sat"
enabled = true
params = { drive = 0.2200, tone = -0.1500, mix = 0.6000 }

[[macros]]
slot = 1
label = "Warmth"
value = 0.4500
targets = [
  { device = "fx_sat", param = "drive", min = 0.0500, max = 0.6500 },
]
"#;

    let parsed_rack: RackTomlDto = toml::from_str(rack_spec)?;
    let serialized_rack_1 = toml::to_string_pretty(&parsed_rack)?;
    let reparsed_rack: RackTomlDto = toml::from_str(&serialized_rack_1)?;
    let serialized_rack_2 = toml::to_string_pretty(&reparsed_rack)?;
    assert_eq!(parsed_rack, reparsed_rack);
    assert_eq!(serialized_rack_1.as_bytes(), serialized_rack_2.as_bytes());

    Ok(())
}

#[test]
fn serde_deserialize_rejects_domain_invariant_bypasses() {
    // Unsupported schema_version
    let bad_version = r#"
schema_version = 99
title = "Bad"
bpm = 120.0
time_signature = [4, 4]
ppq = 960
[key_signature]
root = "C"
mode = "ionian"
scale_lock = true
"#;
    assert!(toml::from_str::<SessionTomlDto>(bad_version).is_err());

    // Path traversal in score_file
    let path_traversal = r#"
schema_version = 1
title = "Traversal"
bpm = 120.0
time_signature = [4, 4]
ppq = 960
[key_signature]
root = "C"
mode = "ionian"
scale_lock = true
[[tracks]]
id = "trk_1"
name = "Lead"
kind = "midi"
score_file = "../outside.score"
"#;
    assert!(toml::from_str::<SessionTomlDto>(path_traversal).is_err());

    // Overlapping sections & u32::MAX overflow span
    let overlapping_sections = r##"
schema_version = 1
title = "Overlap"
bpm = 120.0
time_signature = [4, 4]
ppq = 960
[key_signature]
root = "C"
mode = "ionian"
scale_lock = true
[[sections]]
id = "sec_a"
name = "A"
bar_start = 1
length_bars = 6
color = "#111111"
[[sections]]
id = "sec_b"
name = "B"
bar_start = 5
length_bars = 4
color = "#222222"
"##;
    assert!(toml::from_str::<SessionTomlDto>(overlapping_sections).is_err());

    // Self-sidechain in mixer.toml
    let self_sidechain = r#"
schema_version = 1
[master]
gain_db = 0.0
limiter_ceiling_dbtp = -1.0
[[strips]]
track_id = "trk_bass"
gain_db = 0.0
pan = 0.0
mute = false
solo = false
sidechain_source = { track_id = "trk_bass", amount_db = -4.0, release_ms = 100.0 }
"#;
    assert!(toml::from_str::<MixerTomlDto>(self_sidechain).is_err());

    // Standalone #[serde(try_from)] validation on Rack sub-DTOs, TransportMeta, and MusicalDiffSummary
    assert!(toml::from_str::<InstrumentTomlDto>(r#"kind = "   ""#).is_err());
    assert!(
        toml::from_str::<FxDeviceTomlDto>(
            r#"
id = "fx_eq"
kind = ""
enabled = true
"#
        )
        .is_err()
    );
    assert!(
        toml::from_str::<MacroTargetTomlDto>(
            r#"
device = ""
param = "cutoff"
min = 0.0
max = 1.0
"#
        )
        .is_err()
    );
    assert!(
        toml::from_str::<MacroSlotTomlDto>(
            r#"
slot = 0
label = "Warmth"
value = 0.5
"#
        )
        .is_err()
    );
    assert!(
        toml::from_str::<MacroSlotTomlDto>(
            r#"
slot = 9
label = "Warmth"
value = 0.5
"#
        )
        .is_err()
    );
    assert!(
        toml::from_str::<MacroSlotTomlDto>(
            r#"
slot = 1
label = "Warmth"
value = 1.5
"#
        )
        .is_err()
    );
    assert!(
        toml::from_str::<TransportMeta>(
            r#"
title = "Valid"
bpm = 120.0
ppq = 7
is_playing = false
[time_signature]
numerator = 4
denominator = 4
[scale]
root = "C"
mode = "ionian"
scale_lock = true
"#
        )
        .is_err()
    );
    assert!(
        toml::from_str::<TransportMeta>(
            r#"
title = "   "
bpm = 120.0
ppq = 960
is_playing = false
[time_signature]
numerator = 4
denominator = 4
[scale]
root = "C"
mode = "ionian"
scale_lock = true
"#
        )
        .is_err()
    );
    assert!(
        toml::from_str::<MusicalDiffSummary>(
            r#"
base_revision = 0
preview_revision = 1
summary = "   "
clipped_samples = 0
"#
        )
        .is_err()
    );
    assert!(toml::from_str::<ChordTrackTomlDto>(r#"events = ["0.1: Cmaj7"]"#).is_err());
}

#[test]
fn mock_force_send_retains_latest_snapshot_and_blocks_undo_during_preview()
-> Result<(), ProtocolError> {
    let backend = MockStudioBackend::default();
    let rx = backend.subscribe_events();

    // 1. Burst > DEFAULT_EVENT_CHANNEL_CAPACITY commands without draining `rx`:
    // `force_send` must evict stale snapshots and retain the final revision!
    let burst_count = DEFAULT_EVENT_CHANNEL_CAPACITY + 40;
    for step in 0..burst_count {
        backend.send_command(ProjectCommand::SetBpm(80.0 + (step as f64) * 0.5))?;
    }

    let mut last_snapshot = None;
    while let Ok(evt) = rx.try_recv() {
        if let BackendEvent::SnapshotUpdated(snap) = evt {
            last_snapshot = Some(snap);
        }
    }
    let drained_final = last_snapshot.ok_or_else(|| {
        ProtocolError::InvalidCommand("expected at least one drained snapshot".to_owned())
    })?;
    assert_eq!(drained_final.revision_id, backend.snapshot().revision_id);
    assert_eq!(drained_final.transport.bpm, backend.snapshot().transport.bpm);

    // 2. While `has_pending_preview` is true, `can_undo` and `can_redo` are false,
    // and `Undo` / `Redo` commands are rejected without mutating `OriginalA` or `PreviewB`.
    let pre_preview_bpm = backend.snapshot().transport.bpm;
    assert!(backend.snapshot().can_undo);

    backend.send_command(ProjectCommand::BeginPreview {
        summary: "Test preview isolation".to_owned(),
    })?;
    backend.send_command(ProjectCommand::SetBpm(140.0))?;

    let preview_snap = backend.snapshot();
    assert!(preview_snap.has_pending_preview);
    assert!(!preview_snap.can_undo);
    assert!(!preview_snap.can_redo);
    assert!(backend.send_command(ProjectCommand::Undo).is_err());
    assert!(backend.send_command(ProjectCommand::Redo).is_err());

    // Revert restores exact pre-preview OriginalA BPM and re-exposes `can_undo`.
    backend.send_command(ProjectCommand::RevertPreview)?;
    let reverted = backend.snapshot();
    assert!(!reverted.has_pending_preview);
    assert_eq!(reverted.transport.bpm, pre_preview_bpm);
    assert!(reverted.can_undo);

    Ok(())
}
