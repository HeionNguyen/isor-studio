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

#[test]
fn slice02_midi_clip_note_editing_scale_lock_and_structural_sharing() -> Result<(), Box<dyn std::error::Error>>
{
    use isor_core::{ClipId, NoteId, Pitch, PitchClass, Scale, ScaleMode, Tick};
    use isor_protocol::{
        CompiledMidiClip, CompiledMidiNote, DEFAULT_MIDI_VELOCITY, GridResolution, HumanizeSpec,
        MidiNotePatch, MidiNoteSpec, ScoreClipMode, ScoreDiagnostic, ScoreDiagnosticKind,
        ScoreDiagnosticSeverity, ScoreSpan, TrackSnapshot,
    };

    let backend = MockStudioBackend::default();
    let drums_id = TrackId::new("trk_drums")?;
    let rhodes_id = TrackId::new("trk_rhodes")?;
    let audio_id = TrackId::new("trk_vox")?;

    backend.send_command(ProjectCommand::SetScale(Scale::new(
        PitchClass::F,
        ScaleMode::Aeolian,
        true,
    )))?;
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
    backend.send_command(ProjectCommand::AddTrack {
        track_id: audio_id.clone(),
        name: "Vocal Stem".to_owned(),
        kind: TrackKind::Audio,
        register_hint: None,
    })?;

    // Audio tracks reject MIDI clips.
    let bad_audio_clip = CompiledMidiClip::empty_notes_clip(ClipId::new("clip_vox")?, "Vox", 1, 4)?;
    assert!(
        backend
            .send_command(ProjectCommand::UpsertMidiClip {
                track_id: audio_id,
                clip: bad_audio_clip,
            })
            .is_err()
    );

    // Upsert two non-overlapping clips on Rhodes; overlapping clips are rejected.
    let clip_intro_id = ClipId::new("clip_intro")?;
    let clip_verse_id = ClipId::new("clip_verse")?;
    let clip_intro = CompiledMidiClip::empty_notes_clip(clip_intro_id.clone(), "Intro Keys", 1, 4)?;
    let clip_verse = CompiledMidiClip::new(
        clip_verse_id.clone(),
        "Verse Chords",
        5,
        8,
        None,
        ScoreClipMode::Voicing,
        GridResolution::Sixteenth,
        Some(Arc::from("neo-soul-laidback")),
        960,
        HumanizeSpec::new(9.0, 15.0, 18.0, 0.0, 108)?,
        vec![CompiledMidiNote::new_authored(
            NoteId::new(1),
            Pitch::parse("F3")?,
            Tick::ZERO,
            960 * 2,
            84,
        )?],
    )?;

    backend.send_command(ProjectCommand::UpsertMidiClip {
        track_id: rhodes_id.clone(),
        clip: clip_verse,
    })?;
    backend.send_command(ProjectCommand::UpsertMidiClip {
        track_id: rhodes_id.clone(),
        clip: clip_intro,
    })?;

    // Overlapping clip [3..7) collides with [1..5) and [5..13).
    let clash_clip = CompiledMidiClip::empty_notes_clip(ClipId::new("clip_clash")?, "Clash", 3, 4)?;
    assert!(
        backend
            .send_command(ProjectCommand::UpsertMidiClip {
                track_id: rhodes_id.clone(),
                clip: clash_clip,
            })
            .is_err()
    );

    // Structural sharing: editing clip_verse on Rhodes preserves Drums Arc<TrackSnapshot>
    // AND preserves sibling clip_intro Arc<CompiledMidiClip>!
    let snap_before_note = backend.snapshot();
    assert_eq!(snap_before_note.tracks[1].clips[0].id, clip_intro_id);
    assert_eq!(snap_before_note.tracks[1].clips[1].id, clip_verse_id);
    let drums_arc_before = Arc::clone(&snap_before_note.tracks[0]);
    let intro_clip_arc_before = Arc::clone(&snap_before_note.tracks[1].clips[0]);

    // Scale-Lock active (F Aeolian = F, G, Ab, Bb, C, Db, Eb):
    // Drawing F#3 (out-of-scale) on pitched Rhodes track snaps to F3!
    backend.send_command(ProjectCommand::AddMidiNote {
        track_id: rhodes_id.clone(),
        clip_id: clip_verse_id.clone(),
        note: MidiNoteSpec::new(
            None,
            Pitch::parse("F#3")?,
            Tick::new(960),
            480,
            DEFAULT_MIDI_VELOCITY,
        )?,
    })?;

    let snap_after_add = backend.snapshot();
    assert!(Arc::ptr_eq(&drums_arc_before, &snap_after_add.tracks[0]));
    assert!(Arc::ptr_eq(
        &intro_clip_arc_before,
        &snap_after_add.tracks[1].clips[0]
    ));
    let verse_notes = &snap_after_add.tracks[1].clips[1].notes;
    assert_eq!(verse_notes.len(), 2);
    assert_eq!(verse_notes[1].id, NoteId::new(2));
    assert_eq!(verse_notes[1].pitch, Pitch::parse("F3")?);

    // Percussion tracks (`register_hint = "percussion"`) do NOT snap D1 or F#1 drum pads!
    let drum_clip_id = ClipId::new("drum_groove")?;
    backend.send_command(ProjectCommand::UpsertMidiClip {
        track_id: drums_id.clone(),
        clip: CompiledMidiClip::empty_notes_clip(drum_clip_id.clone(), "Drums", 1, 2)?,
    })?;
    backend.send_command(ProjectCommand::AddMidiNote {
        track_id: drums_id.clone(),
        clip_id: drum_clip_id,
        note: MidiNoteSpec::new(None, Pitch::parse("F#1")?, Tick::ZERO, 240, 100)?,
    })?;
    assert_eq!(
        backend.snapshot().tracks[0].clips[0].notes[0].pitch,
        Pitch::parse("F#1")?
    );

    // UpdateMidiNote (move + resize + velocity) -> SetClipGrooveHumanize (100% -> 0%) -> DeleteMidiNote -> Undo/Redo.
    backend.send_command(ProjectCommand::UpdateMidiNote {
        track_id: rhodes_id.clone(),
        clip_id: clip_verse_id.clone(),
        note_id: NoteId::new(2),
        patch: MidiNotePatch::new(
            Some(Pitch::parse("Ab3")?),
            Some(Tick::new(1920)),
            Some(960),
            Some(110),
        )?,
    })?;
    backend.send_command(ProjectCommand::SetClipGrooveHumanize {
        track_id: rhodes_id.clone(),
        clip_id: clip_verse_id.clone(),
        groove: Some("neo-soul-laidback".to_owned()),
        humanize: HumanizeSpec::new(9.0, 15.0, 18.0, 1.0, 108)?,
    })?;
    let humanized_note = backend.snapshot().tracks[1].clips[1].notes[1];
    assert_eq!(humanized_note.authored_start_tick, Tick::new(1920));
    assert_eq!(humanized_note.authored_velocity, 110);

    // Setting humanize amount back to 0.0 restores exact authored start_tick and velocity!
    backend.send_command(ProjectCommand::SetClipGrooveHumanize {
        track_id: rhodes_id.clone(),
        clip_id: clip_verse_id.clone(),
        groove: Some("neo-soul-laidback".to_owned()),
        humanize: HumanizeSpec::new(9.0, 15.0, 18.0, 0.0, 108)?,
    })?;
    let unhumanized_note = backend.snapshot().tracks[1].clips[1].notes[1];
    assert_eq!(unhumanized_note.start_tick, Tick::new(1920));
    assert_eq!(unhumanized_note.velocity, 110);

    backend.send_command(ProjectCommand::DeleteMidiNote {
        track_id: rhodes_id.clone(),
        clip_id: clip_verse_id.clone(),
        note_id: NoteId::new(2),
    })?;
    assert_eq!(backend.snapshot().tracks[1].clips[1].notes.len(), 1);

    backend.send_command(ProjectCommand::Undo)?;
    assert_eq!(backend.snapshot().tracks[1].clips[1].notes.len(), 2);

    // Invalid header in SetTrackScoreDsl returns structured ScoreCompilation diagnostic with 1-indexed line/column!
    let bad_dsl_err = backend.send_command(ProjectCommand::SetTrackScoreDsl {
        track_id: rhodes_id.clone(),
        score_dsl: "\n  @wrong-header v9".to_owned(),
    });
    assert!(matches!(
        bad_dsl_err,
        Err(ProtocolError::ScoreCompilation { ref diagnostics })
            if diagnostics.len() == 1 && diagnostics[0].span == ScoreSpan { line: 2, column: 3, length: 16 }
    ));

    // Serde round-trip & #[serde(try_from)] invariant guards on all Slice 02 structs.
    let clip_snapshot = (*backend.snapshot().tracks[1].clips[1]).clone();
    let clip_toml = toml::to_string_pretty(&clip_snapshot)?;
    let reparsed_clip: CompiledMidiClip = toml::from_str(&clip_toml)?;
    assert_eq!(clip_snapshot, reparsed_clip);
    assert_eq!(toml::to_string_pretty(&reparsed_clip)?, clip_toml);

    let diag = ScoreDiagnostic::new(
        ScoreDiagnosticSeverity::Warning,
        ScoreDiagnosticKind::ScaleLockOutOfKey,
        ScoreSpan::new(5, 12, 3)?,
        Some(clip_verse_id),
        "Note F#3 is outside F Aeolian",
        Some(Pitch::parse("F3")?),
    )?;
    let diag_toml = toml::to_string_pretty(&diag)?;
    let reparsed_diag: ScoreDiagnostic = toml::from_str(&diag_toml)?;
    assert_eq!(diag, reparsed_diag);

    let trk_snap = (*backend.snapshot().tracks[1]).clone();
    let trk_toml = toml::to_string_pretty(&trk_snap)?;
    let reparsed_trk: TrackSnapshot = toml::from_str(&trk_toml)?;
    assert_eq!(trk_snap, reparsed_trk);

    // Reject invariant bypasses via raw TOML Deserialization:
    assert!(toml::from_str::<ScoreSpan>("line = 0\ncolumn = 1\nlength = 1").is_err());
    assert!(toml::from_str::<HumanizeSpec>("timing_ms = -1.0\namount = 0.5").is_err());
    assert!(toml::from_str::<HumanizeSpec>("timing_ms = 5.0\namount = 1.5").is_err());
    assert!(
        toml::from_str::<CompiledMidiNote>(
            "id = 1\npitch = 60\nstart_tick = 0\nduration_ticks = 0\nvelocity = 100"
        )
        .is_err()
    );
    assert!(
        toml::from_str::<CompiledMidiNote>(
            "id = 1\npitch = 60\nstart_tick = 0\nduration_ticks = 240\nvelocity = 0"
        )
        .is_err()
    );
    assert!(
        toml::from_str::<MidiNoteSpec>(
            "pitch = 60\nstart_tick = 0\nduration_ticks = 240\nvelocity = 128"
        )
        .is_err()
    );
    assert!(toml::from_str::<MidiNotePatch>("").is_err());
    assert!(toml::from_str::<MidiNotePatch>("duration_ticks = 0").is_err());
    assert!(
        toml::from_str::<CompiledMidiClip>(
            "id = \"bad\"\nbar_start = 1\nlength_bars = 4\nloop_bars = 8"
        )
        .is_err()
    );

    Ok(())
}

#[derive(serde::Serialize, serde::Deserialize)]
struct MidiTomlEnvelope {
    channel: isor_protocol::MidiChannel,
    source: isor_protocol::LiveMidiSource,
    message: isor_protocol::LiveMidiMessage,
}

struct LegacyMinimalTelemetry;

impl isor_protocol::RealtimeTelemetryReader for LegacyMinimalTelemetry {
    fn playhead_samples(&self) -> u64 {
        1_024
    }

    fn sample_rate(&self) -> u32 {
        44_100
    }

    fn read_track_meters(&self, out: &mut [StereoPeakRms]) {
        out.fill(StereoPeakRms::SILENCE);
    }

    fn rt_cpu_load_permille(&self) -> u16 {
        80
    }
}

#[test]
fn slice03_midi_validation_serde_and_midi1_wire_codec() -> Result<(), Box<dyn std::error::Error>> {
    use isor_core::Pitch;
    use isor_protocol::{
        LiveMidiMessage, LiveMidiSource, MAX_PITCH_BEND, MIN_PITCH_BEND, MidiChannel, RtMidiEvent,
    };

    assert!(!std::mem::needs_drop::<RtMidiEvent>());
    assert_eq!(MidiChannel::default(), MidiChannel::CH1);
    assert_eq!(MidiChannel::CH1.as_u8(), 0);
    assert_eq!(LiveMidiSource::default(), LiveMidiSource::ComputerKeyboard);

    for raw_ch in 0..=15_u8 {
        let ch = MidiChannel::new(raw_ch)?;
        assert_eq!(ch.as_u8(), raw_ch);
    }
    assert!(MidiChannel::new(16).is_err());
    assert!(MidiChannel::new(255).is_err());

    let ch3 = MidiChannel::new(2)?;
    let c4 = Pitch::MIDDLE_C;
    assert!(LiveMidiMessage::note_on(ch3, c4, 0).is_err());
    assert!(LiveMidiMessage::note_on(ch3, c4, 128).is_err());
    assert!(LiveMidiMessage::note_off(ch3, c4, 128).is_err());
    assert!(LiveMidiMessage::control_change(ch3, 128, 64).is_err());
    assert!(LiveMidiMessage::control_change(ch3, 64, 128).is_err());
    assert!(LiveMidiMessage::pitch_bend(ch3, MIN_PITCH_BEND - 1).is_err());
    assert!(LiveMidiMessage::pitch_bend(ch3, MAX_PITCH_BEND + 1).is_err());

    // MIDI 1.0 byte codec round-trips & normalization rules
    let note_on = LiveMidiMessage::note_on(ch3, c4, 100)?;
    assert_eq!(note_on.to_midi1_bytes(), [0x92, 60, 100]);
    assert_eq!(
        LiveMidiMessage::from_midi1_bytes(&[0x92, 60, 100]),
        Some(note_on)
    );

    // Running-status NoteOn vel=0 normalizes to NoteOff { release_velocity: 0 }
    let normalized_off = LiveMidiMessage::from_midi1_bytes(&[0x95, 64, 0]);
    assert_eq!(
        normalized_off,
        Some(LiveMidiMessage::note_off(
            MidiChannel::new(5)?,
            Pitch::from_midi(64)?,
            0
        )?)
    );

    let note_off = LiveMidiMessage::note_off(ch3, c4, 42)?;
    assert_eq!(note_off.to_midi1_bytes(), [0x82, 60, 42]);
    assert_eq!(
        LiveMidiMessage::from_midi1_bytes(&[0x82, 60, 42]),
        Some(note_off)
    );

    let mod_wheel = LiveMidiMessage::control_change(ch3, 1, 99)?;
    assert_eq!(mod_wheel.to_midi1_bytes(), [0xB2, 1, 99]);
    assert_eq!(
        LiveMidiMessage::from_midi1_bytes(&[0xB2, 1, 99]),
        Some(mod_wheel)
    );

    // CC 120 (All Sound Off) and CC 123 (All Notes Off) map to AllNotesOff { channel: Some(ch) }
    assert_eq!(
        LiveMidiMessage::from_midi1_bytes(&[0xB4, 120, 0]),
        Some(LiveMidiMessage::AllNotesOff {
            channel: Some(MidiChannel::new(4)?),
        })
    );
    assert_eq!(
        LiveMidiMessage::from_midi1_bytes(&[0xB4, 123, 0]),
        Some(LiveMidiMessage::AllNotesOff {
            channel: Some(MidiChannel::new(4)?),
        })
    );
    assert_eq!(
        (LiveMidiMessage::AllNotesOff { channel: None }).to_midi1_bytes(),
        [0xB0, 123, 0]
    );
    assert_eq!(
        (LiveMidiMessage::AllNotesOff {
            channel: Some(MidiChannel::new(7)?),
        })
        .to_midi1_bytes(),
        [0xB7, 123, 0]
    );

    // 14-bit PitchBend endpoints & center
    for bend_val in [MIN_PITCH_BEND, -1_234, 0, 2_048, MAX_PITCH_BEND] {
        let pb = LiveMidiMessage::pitch_bend(ch3, bend_val)?;
        let bytes = pb.to_midi1_bytes();
        assert_eq!(LiveMidiMessage::from_midi1_bytes(&bytes), Some(pb));
    }
    assert_eq!(
        LiveMidiMessage::pitch_bend(MidiChannel::CH1, 0)?.to_midi1_bytes(),
        [0xE0, 0x00, 0x40]
    );

    // Reject truncated, corrupted data-byte MSB, and unsupported status messages
    assert_eq!(LiveMidiMessage::from_midi1_bytes(&[]), None);
    assert_eq!(LiveMidiMessage::from_midi1_bytes(&[0x90, 60]), None);
    assert_eq!(LiveMidiMessage::from_midi1_bytes(&[0x90, 0x80, 100]), None);
    assert_eq!(LiveMidiMessage::from_midi1_bytes(&[0x90, 60, 0x80]), None);
    assert_eq!(LiveMidiMessage::from_midi1_bytes(&[0xC0, 12, 0]), None);
    assert_eq!(LiveMidiMessage::from_midi1_bytes(&[0xF0, 0x7E, 0x7F]), None);

    // Serde round-trip for all 5 LiveMidiMessage variants
    let valid_messages = [
        note_on,
        note_off,
        mod_wheel,
        LiveMidiMessage::pitch_bend(ch3, -512)?,
        LiveMidiMessage::AllNotesOff { channel: None },
        LiveMidiMessage::AllNotesOff { channel: Some(ch3) },
    ];
    for msg in valid_messages {
        let env = MidiTomlEnvelope {
            channel: ch3,
            source: LiveMidiSource::HardwarePort,
            message: msg,
        };
        let encoded = toml::to_string_pretty(&env)?;
        let decoded: MidiTomlEnvelope = toml::from_str(&encoded)?;
        assert_eq!(decoded.channel, env.channel);
        assert_eq!(decoded.source, env.source);
        assert_eq!(decoded.message, env.message);
    }

    // #[serde(try_from)] invariant rejections
    assert!(
        toml::from_str::<MidiTomlEnvelope>(
            "channel = 16\nsource = \"computer_keyboard\"\n[message.NoteOn]\nchannel = 0\npitch = 60\nvelocity = 100"
        )
        .is_err()
    );
    assert!(
        toml::from_str::<MidiTomlEnvelope>(
            "channel = 0\nsource = \"computer_keyboard\"\n[message.NoteOn]\nchannel = 0\npitch = 60\nvelocity = 0"
        )
        .is_err()
    );
    assert!(
        toml::from_str::<MidiTomlEnvelope>(
            "channel = 0\nsource = \"computer_keyboard\"\n[message.NoteOn]\nchannel = 0\npitch = 60\nvelocity = 128"
        )
        .is_err()
    );
    assert!(
        toml::from_str::<MidiTomlEnvelope>(
            "channel = 0\nsource = \"computer_keyboard\"\n[message.NoteOff]\nchannel = 0\npitch = 60\nrelease_velocity = 128"
        )
        .is_err()
    );
    assert!(
        toml::from_str::<MidiTomlEnvelope>(
            "channel = 0\nsource = \"computer_keyboard\"\n[message.ControlChange]\nchannel = 0\ncontroller = 128\nvalue = 64"
        )
        .is_err()
    );
    assert!(
        toml::from_str::<MidiTomlEnvelope>(
            "channel = 0\nsource = \"computer_keyboard\"\n[message.PitchBend]\nchannel = 0\nvalue = -8193"
        )
        .is_err()
    );
    assert!(
        toml::from_str::<MidiTomlEnvelope>(
            "channel = 0\nsource = \"computer_keyboard\"\n[message.PitchBend]\nchannel = 0\nvalue = 8192"
        )
        .is_err()
    );

    Ok(())
}

#[test]
fn slice03_atomic_telemetry_bank_master_meter_view_and_ephemeral_send_live_midi()
-> Result<(), Box<dyn std::error::Error>> {
    use isor_core::Pitch;
    use isor_protocol::{
        AtomicTelemetryBank, EngineBridge, EngineTelemetrySnapshot, LiveMidiMessage,
        LiveMidiRecord, LiveMidiSource, MAX_TELEMETRY_TRACKS, MasterTelemetryMeterView,
        MidiChannel, RealtimeTelemetryReader,
    };

    // Object safety check for EngineBridge
    let _bridge_slot: Option<Arc<dyn EngineBridge>> = None;

    // Default trait methods on minimal RealtimeTelemetryReader
    let legacy = LegacyMinimalTelemetry;
    assert_eq!(legacy.master_meter(), StereoPeakRms::SILENCE);
    assert!(!legacy.is_rt_playing());
    assert!(!legacy.midi_in_active());
    assert_eq!(legacy.midi_in_event_count(), 0);
    assert_eq!(legacy.last_midi_message(), None);
    assert_eq!(legacy.xrun_count(), 0);
    assert_eq!(
        legacy.snapshot(),
        EngineTelemetrySnapshot {
            playhead_samples: 1_024,
            sample_rate: 44_100,
            is_playing: false,
            rt_cpu_load_permille: 80,
            master_meter: StereoPeakRms::SILENCE,
            midi_in_active: false,
            midi_in_event_count: 0,
            last_midi_message: None,
            xrun_count: 0,
        }
    );

    // AtomicTelemetryBank lock-free operations & MasterTelemetryMeterView
    let bank = Arc::new(AtomicTelemetryBank::new(48_000));
    bank.set_playhead_samples(24_000);
    bank.set_rt_playing(true);
    bank.set_rt_cpu_load_permille(215);
    let master_frame = StereoPeakRms {
        peak_l: 0.91,
        peak_r: 0.88,
        rms_l: 0.42,
        rms_r: 0.40,
    };
    bank.set_master_meter(master_frame);
    bank.set_track_meter(
        0,
        StereoPeakRms {
            peak_l: 0.5,
            peak_r: 0.4,
            rms_l: 0.2,
            rms_r: 0.1,
        },
    );
    bank.set_track_meter(MAX_TELEMETRY_TRACKS + 5, master_frame); // out-of-bounds is RT no-op
    bank.increment_xrun_count();
    bank.increment_xrun_count();

    let ch1 = MidiChannel::CH1;
    let c4_on = LiveMidiMessage::note_on(ch1, Pitch::MIDDLE_C, 96)?;
    let g4_on = LiveMidiMessage::note_on(ch1, Pitch::from_midi(67)?, 102)?;
    let c4_off = LiveMidiMessage::note_off(ch1, Pitch::MIDDLE_C, 0)?;
    let g4_off = LiveMidiMessage::note_off(ch1, Pitch::from_midi(67)?, 0)?;

    bank.record_midi_message(c4_on);
    assert_eq!(bank.active_live_note_count(), 1);
    assert!(bank.midi_in_active());
    assert_eq!(bank.last_midi_message(), Some(c4_on));

    bank.record_midi_message(g4_on);
    assert_eq!(bank.active_live_note_count(), 2);
    assert!(bank.midi_in_active());

    bank.record_midi_message(c4_off);
    assert_eq!(bank.active_live_note_count(), 1);
    assert!(bank.midi_in_active());

    bank.record_midi_message(g4_off);
    assert_eq!(bank.active_live_note_count(), 0);
    assert!(!bank.midi_in_active());

    // Saturating extra NoteOff does not underflow
    bank.record_midi_message(g4_off);
    assert_eq!(bank.active_live_note_count(), 0);
    assert!(!bank.midi_in_active());

    // CC / PitchBend latch activity; AllNotesOff clears active notes and activity
    let pb = LiveMidiMessage::pitch_bend(MidiChannel::new(3)?, -2_048)?;
    bank.record_midi_message(pb);
    assert!(bank.midi_in_active());
    assert_eq!(bank.last_midi_message(), Some(pb));

    bank.record_midi_message(c4_on);
    assert_eq!(bank.active_live_note_count(), 1);
    let panic_all = LiveMidiMessage::AllNotesOff { channel: None };
    bank.record_midi_message(panic_all);
    assert_eq!(bank.active_live_note_count(), 0);
    assert!(!bank.midi_in_active());
    assert_eq!(bank.last_midi_message(), Some(panic_all));
    assert_eq!(bank.midi_in_event_count(), 8);
    assert_eq!(bank.xrun_count(), 2);

    let master_view = MasterTelemetryMeterView(Arc::clone(&bank) as Arc<dyn RealtimeTelemetryReader>);
    let mut empty_buf: [StereoPeakRms; 0] = [];
    master_view.read_track_meters(&mut empty_buf);
    let mut view_buf = [StereoPeakRms {
        peak_l: 1.0,
        peak_r: 1.0,
        rms_l: 1.0,
        rms_r: 1.0,
    }; 3];
    master_view.read_track_meters(&mut view_buf);
    assert_eq!(view_buf[0], master_frame);
    assert_eq!(view_buf[1], StereoPeakRms::SILENCE);
    assert_eq!(view_buf[2], StereoPeakRms::SILENCE);
    assert_eq!(master_view.snapshot(), bank.snapshot());

    // MockStudioBackend: SetPlaying syncs telemetry, SendLiveMidi has ZERO revision/snapshot churn
    let backend = MockStudioBackend::default();
    let rx = backend.subscribe_events();
    // Drain initial snapshot event
    assert!(matches!(
        rx.try_recv(),
        Ok(BackendEvent::SnapshotUpdated(ref s)) if s.revision_id == RevisionId::INITIAL
    ));

    // Ephemeral SendLiveMidi with target_track_id: None succeeds even with 0 tracks!
    backend.send_command(ProjectCommand::SendLiveMidi {
        target_track_id: None,
        message: c4_on,
        source: LiveMidiSource::ComputerKeyboard,
    })?;
    assert_eq!(backend.snapshot().revision_id, RevisionId::INITIAL);
    assert!(!backend.snapshot().can_undo);
    assert!(rx.try_recv().is_err());
    assert_eq!(backend.telemetry().midi_in_event_count(), 1);
    assert!(backend.telemetry().midi_in_active());

    // Add a track and verify SetPlaying + targeted SendLiveMidi + error handling
    let keys_id = TrackId::new("trk_keys")?;
    let ghost_id = TrackId::new("trk_missing")?;
    backend.send_command(ProjectCommand::AddTrack {
        track_id: keys_id.clone(),
        name: "Keys".to_owned(),
        kind: TrackKind::Midi,
        register_hint: None,
    })?;
    backend.send_command(ProjectCommand::SetPlaying(true))?;
    assert!(backend.telemetry().is_rt_playing());
    while rx.try_recv().is_ok() {}
    let rev_before_midi = backend.snapshot().revision_id;

    backend.send_command(ProjectCommand::SendLiveMidi {
        target_track_id: Some(keys_id.clone()),
        message: c4_off,
        source: LiveMidiSource::HardwarePort,
    })?;
    assert_eq!(backend.snapshot().revision_id, rev_before_midi);
    assert!(rx.try_recv().is_err());
    assert_eq!(backend.telemetry().midi_in_event_count(), 2);
    assert!(!backend.telemetry().midi_in_active());

    // Unknown target_track_id returns NotFound { kind: "track", .. } without recording or bumping telemetry
    let missing_err = backend.send_command(ProjectCommand::SendLiveMidi {
        target_track_id: Some(ghost_id.clone()),
        message: c4_on,
        source: LiveMidiSource::ComputerKeyboard,
    });
    assert_eq!(
        missing_err,
        Err(ProtocolError::NotFound {
            kind: "track",
            id: ghost_id.as_str().to_owned(),
        })
    );

    // Invalid manually-constructed LiveMidiMessage is rejected before recording
    let invalid_msg = LiveMidiMessage::NoteOn {
        channel: MidiChannel::CH1,
        pitch: Pitch::MIDDLE_C,
        velocity: 0,
    };
    assert!(
        backend
            .send_command(ProjectCommand::SendLiveMidi {
                target_track_id: None,
                message: invalid_msg,
                source: LiveMidiSource::ComputerKeyboard,
            })
            .is_err()
    );

    assert_eq!(backend.telemetry().midi_in_event_count(), 2);
    assert_eq!(
        backend.recorded_live_midi(),
        vec![
            LiveMidiRecord {
                target_track_id: None,
                message: c4_on,
                source: LiveMidiSource::ComputerKeyboard,
            },
            LiveMidiRecord {
                target_track_id: Some(keys_id),
                message: c4_off,
                source: LiveMidiSource::HardwarePort,
            },
        ]
    );
    assert_eq!(backend.recorded_commands().len(), 4);

    Ok(())
}

#[test]
fn slice04_core_rack_toml_zero_byte_drift_descriptors_and_serde_guards()
-> Result<(), Box<dyn std::error::Error>> {
    use std::collections::BTreeMap;
    use isor_core::{ClipId, DeviceId, NoteId, Pitch, Tick};
    use isor_protocol::{
        CompiledMidiClip, CompiledMidiNote, CoreFxKind, CoreInstrumentKind, CoreRackSpec,
        DEFAULT_CORE_MACRO_LABELS, DelaySyncDivision, FormatError, GridResolution, HumanizeSpec,
        MacroBinding, MacroTargetDevice, MacroTargetRef, RackFxKind, RackFxSpec,
        RackInstrumentKind, RackInstrumentSpec, ScoreClipMode, ScoreDiagnostic,
        ScoreDiagnosticKind, ScoreDiagnosticSeverity, ScoreSpan, TrackSnapshot,
    };

    assert_eq!(
        DEFAULT_CORE_MACRO_LABELS,
        [
            "Warmth",
            "Brightness",
            "Punch",
            "Space",
            "Drive",
            "Movement",
            "Width",
            "Air",
        ]
    );

    // 1. Validate all 4 CoreInstrumentKinds & 5 CoreFxKinds canonical parameter tables.
    for inst in CoreInstrumentKind::ALL {
        assert_eq!(CoreInstrumentKind::from_wire_id(inst.wire_id()), Some(inst));
        assert!(!inst.display_name().is_empty());
        let params = inst.canonical_params();
        assert!(!params.is_empty());
        for desc in params {
            assert!(desc.min.is_finite() && desc.max.is_finite() && desc.default.is_finite());
            assert!(desc.min <= desc.default && desc.default <= desc.max);
            assert_eq!(inst.param_descriptor(desc.key), Some(desc));
            let norm = desc.normalize(desc.default);
            assert!((0.0..=1.0).contains(&norm));
            let round = desc.denormalize(norm);
            assert!((round - desc.default).abs() < 1e-6);
            assert_eq!(desc.clamp_value(f64::NAN), desc.default);
            assert_eq!(desc.denormalize(f64::INFINITY), desc.default);
        }
    }

    for fx in CoreFxKind::ALL {
        assert_eq!(CoreFxKind::from_wire_id(fx.wire_id()), Some(fx));
        assert!(!fx.display_name().is_empty());
        let params = fx.canonical_params();
        assert!(!params.is_empty());
        for desc in params {
            assert!(desc.min.is_finite() && desc.max.is_finite() && desc.default.is_finite());
            assert!(desc.min <= desc.default && desc.default <= desc.max);
            assert_eq!(fx.param_descriptor(desc.key), Some(desc));
        }
    }
    assert!(CoreFxKind::SidechainComp.param_descriptor("use_sidechain").is_some());
    assert!(CoreFxKind::ChorusDelay.param_descriptor("note_div").is_some());
    assert!(CoreFxKind::ChorusDelay.param_descriptor("feedback_cut_hz").is_some());

    // DelaySyncDivision round-trips & bounds.
    assert_eq!(
        DelaySyncDivision::ALL,
        [
            DelaySyncDivision::Quarter,
            DelaySyncDivision::DottedEighth,
            DelaySyncDivision::Sixteenth,
        ]
    );
    assert_eq!(DelaySyncDivision::Quarter.beats(), 1.0);
    assert_eq!(DelaySyncDivision::Quarter.label(), "1/4");
    assert_eq!(DelaySyncDivision::DottedEighth.beats(), 0.75);
    assert_eq!(DelaySyncDivision::DottedEighth.label(), "1/8D");
    assert_eq!(DelaySyncDivision::Sixteenth.beats(), 0.25);
    assert_eq!(DelaySyncDivision::Sixteenth.label(), "1/16");
    for div in DelaySyncDivision::ALL {
        assert_eq!(DelaySyncDivision::from_param_value(div.to_param_value()), div);
    }
    assert_eq!(
        DelaySyncDivision::from_param_value(f64::NAN),
        DelaySyncDivision::DottedEighth
    );

    // 2. 0-byte-drift TOML round-trips across default racks, inline sfz, external plugins, and inverted macros.
    let rhodes_id = TrackId::new("trk_rhodes")?;
    for (kind, is_perc) in [
        (TrackKind::Midi, true),
        (TrackKind::Midi, false),
        (TrackKind::Audio, false),
    ] {
        let default_spec = CoreRackSpec::default_for_track(kind, is_perc);
        default_spec.validate()?;
        assert_eq!(default_spec.macros.len(), 8);
        let dto = RackTomlDto::from_core_rack_spec(rhodes_id.clone(), &default_spec)?;
        let toml_1 = toml::to_string_pretty(&dto)?;
        let dto_2: RackTomlDto = toml::from_str(&toml_1)?;
        let spec_2 = dto_2.to_core_rack_spec()?;
        assert_eq!(spec_2, default_spec);
        let dto_3 = RackTomlDto::from_core_rack_spec(rhodes_id.clone(), &spec_2)?;
        let toml_2 = toml::to_string_pretty(&dto_3)?;
        assert_eq!(toml_1.as_bytes(), toml_2.as_bytes());
    }

    // Inline .sfz before params + inverted macro min > max + external CLAP/VST3 FX.
    let sfz_rack_toml = r#"
schema_version = 1
track_id = "trk_rhodes"

[instrument]
kind = "core.inst.keys"
preset = "vintage-mk1-warm"
sfz = "<group> ampeg_release=0.42\n<region> sample=*rhodes lokey=36 hikey=96 pitch_keycenter=60"
params = { release_ms = 420.0, tine_bell = 0.2800, tremolo_depth = 0.3500 }

[[fx_chain]]
id = "fx_sat"
kind = "core.fx.sat"
enabled = true
params = { drive = 0.2200, mix = 0.6000, tone = -0.1500 }

[[fx_chain]]
id = "fx_ext_eq"
kind = "clap:com.fabfilter.pro-q3"
enabled = false
params = { band1_gain = 1.2500 }

[[macros]]
slot = 4
label = "Space"
value = 0.5000

[[macros]]
slot = 1
label = "Warmth"
value = 0.4500
targets = [
  { device = "fx_sat", param = "drive", min = 0.0500, max = 0.6500 },
  { device = "instrument", param = "tine_bell", min = 0.5000, max = 0.1500 },
]
"#;
    let parsed_dto: RackTomlDto = toml::from_str(sfz_rack_toml)?;
    assert_eq!(parsed_dto.macros[0].slot, 1);
    assert_eq!(parsed_dto.macros[1].slot, 4);
    let core_spec = parsed_dto.to_core_rack_spec()?;
    assert!(core_spec.instrument.sfz.is_some());
    assert_eq!(core_spec.fx_chain[1].kind, RackFxKind::parse("clap:com.fabfilter.pro-q3")?);

    let dto_ser_1 = toml::to_string_pretty(&parsed_dto)?;
    let reparsed_dto: RackTomlDto = toml::from_str(&dto_ser_1)?;
    let round_dto = RackTomlDto::from_core_rack_spec(rhodes_id.clone(), &reparsed_dto.to_core_rack_spec()?)?;
    let dto_ser_2 = toml::to_string_pretty(&round_dto)?;
    assert_eq!(dto_ser_1.as_bytes(), dto_ser_2.as_bytes());

    let spec_ser_1 = toml::to_string_pretty(&core_spec)?;
    let reparsed_spec: CoreRackSpec = toml::from_str(&spec_ser_1)?;
    assert_eq!(reparsed_spec, core_spec);
    let spec_ser_2 = toml::to_string_pretty(&reparsed_spec)?;
    assert_eq!(spec_ser_1.as_bytes(), spec_ser_2.as_bytes());

    // Backward-compatible InstrumentTomlDto::new omits sfz cleanly.
    let legacy_inst = InstrumentTomlDto::new("core.inst.poly", Some("warm-pad".to_owned()), BTreeMap::new())?;
    assert!(legacy_inst.sfz.is_none());
    assert!(!toml::to_string_pretty(&legacy_inst)?.contains("sfz"));

    // TrackSnapshot with sidechain + register_hint + rack + clips + score_diagnostics serializes without ValueAfterTable.
    let mut full_trk = TrackSnapshot::new(rhodes_id.clone(), "Rhodes", TrackKind::Midi)?;
    full_trk.register_hint = Some(Arc::from("C3..C5"));
    full_trk.hpf_hz = Some(90.0);
    full_trk.sidechain = Some(SidechainRoute::new(TrackId::new("trk_drums")?, -4.5, 140.0)?);
    full_trk.rack = Some(Arc::new(core_spec.clone()));
    full_trk.clips = Arc::from([Arc::new(CompiledMidiClip::new(
        ClipId::new("clip_1")?,
        "Intro",
        1,
        4,
        None,
        ScoreClipMode::Voicing,
        GridResolution::Sixteenth,
        None,
        960,
        HumanizeSpec::default(),
        vec![CompiledMidiNote::new_authored(
            NoteId::new(1),
            Pitch::MIDDLE_C,
            Tick::ZERO,
            960,
            96,
        )?],
    )?)]);
    full_trk.score_diagnostics = Arc::from([ScoreDiagnostic::new(
        ScoreDiagnosticSeverity::Warning,
        ScoreDiagnosticKind::ScaleLockOutOfKey,
        ScoreSpan::point(2, 1)?,
        None,
        "test warning",
        None,
    )?]);
    let trk_toml_1 = toml::to_string_pretty(&full_trk)?;
    let full_trk_2: TrackSnapshot = toml::from_str(&trk_toml_1)?;
    assert_eq!(full_trk_2, full_trk);
    assert_eq!(toml::to_string_pretty(&full_trk_2)?.as_bytes(), trk_toml_1.as_bytes());

    // 3. #[serde(try_from)] invariant rejections on device kinds, reserved IDs, duplicates, NaN/Inf, and dangling targets.
    assert!(RackInstrumentKind::parse("clap:com.u-he.diva").is_ok());
    assert!(RackInstrumentKind::parse("vst3:com.xfer.serum").is_ok());
    assert!(matches!(
        RackInstrumentKind::parse("core.inst.fake"),
        Err(FormatError::UnknownCoreDeviceKind(_))
    ));
    assert!(matches!(
        RackInstrumentKind::parse("core.fx.eq4"),
        Err(FormatError::UnknownCoreDeviceKind(_))
    ));
    assert!(matches!(
        RackFxKind::parse("core.fx.fake"),
        Err(FormatError::UnknownCoreDeviceKind(_))
    ));
    assert!(matches!(
        RackFxKind::parse("core.inst.drum"),
        Err(FormatError::UnknownCoreDeviceKind(_))
    ));
    for bad_plugin in ["au:apple.synth", "clap:", "vst3:   ", "clap:bad id", " clap:trimmed"] {
        assert!(matches!(
            RackInstrumentKind::parse(bad_plugin),
            Err(FormatError::UnknownCoreDeviceKind(_))
        ));
        assert!(matches!(
            RackFxKind::parse(bad_plugin),
            Err(FormatError::UnknownCoreDeviceKind(_))
        ));
    }

    // Reserved "instrument" DeviceId in RackFxSpec & FxDeviceTomlDto.
    assert!(matches!(
        RackFxSpec::core(DeviceId::new("instrument")?, CoreFxKind::LushReverb, true),
        Err(FormatError::ReservedDeviceId(_))
    ));
    assert!(
        toml::from_str::<CoreRackSpec>(
            r#"
[instrument]
kind = "core.inst.keys"
[[fx_chain]]
id = "instrument"
kind = "core.fx.eq4"
enabled = true
"#
        )
        .is_err()
    );
    assert!(
        toml::from_str::<CoreRackSpec>(
            r#"
[instrument]
kind = "core.inst.fake"
"#
        )
        .is_err()
    );
    // Duplicate FX DeviceIds.
    assert!(
        toml::from_str::<CoreRackSpec>(
            r#"
[instrument]
kind = "core.inst.poly"
[[fx_chain]]
id = "fx_1"
kind = "core.fx.eq4"
enabled = true
[[fx_chain]]
id = "fx_1"
kind = "core.fx.sat"
enabled = true
"#
        )
        .is_err()
    );
    // Dangling macro FX target (tested on both CoreRackSpec and RackTomlDto).
    let dangling_macro_body = r#"
[instrument]
kind = "core.inst.keys"
[[fx_chain]]
id = "fx_sat"
kind = "core.fx.sat"
enabled = true
[[macros]]
slot = 1
label = "Warmth"
value = 0.5
targets = [{ device = "fx_missing", param = "drive", min = 0.0, max = 1.0 }]
"#;
    assert!(toml::from_str::<CoreRackSpec>(dangling_macro_body).is_err());
    assert!(
        toml::from_str::<RackTomlDto>(&format!(
            "schema_version = 1\ntrack_id = \"trk_1\"\n{dangling_macro_body}"
        ))
        .is_err()
    );

    // Out-of-range macro slots, duplicate macro slots, and NaN / Inf rejections.
    assert!(MacroBinding::new(0, "Bad", 0.5, vec![]).is_err());
    assert!(MacroBinding::new(9, "Bad", 0.5, vec![]).is_err());
    assert!(MacroBinding::new(1, "Bad", f64::NAN, vec![]).is_err());
    assert!(MacroBinding::new(1, "Bad", f64::INFINITY, vec![]).is_err());
    assert!(MacroTargetRef::new(MacroTargetDevice::Instrument, "cutoff_hz", f64::NAN, 1.0).is_err());
    assert!(
        MacroTargetRef::new(
            MacroTargetDevice::Instrument,
            "cutoff_hz",
            0.0,
            f64::NEG_INFINITY,
        )
        .is_err()
    );

    let mut nan_params = BTreeMap::new();
    nan_params.insert("drive".to_owned(), f64::NAN);
    assert!(
        RackInstrumentSpec::new(
            RackInstrumentKind::Core(CoreInstrumentKind::Keys),
            None,
            None,
            nan_params,
        )
        .is_err()
    );

    let m1 = MacroBinding::new(2, "Two", 0.5, vec![])?;
    let m2 = MacroBinding::new(2, "DupTwo", 0.7, vec![])?;
    assert!(matches!(
        CoreRackSpec::new(RackInstrumentSpec::core(CoreInstrumentKind::Drum), vec![], vec![m1, m2]),
        Err(FormatError::InvalidMacroSlot(2))
    ));

    Ok(())
}

#[test]
fn slice04_effective_params_macro_evaluation_and_sidechain_dag_topology()
-> Result<(), Box<dyn std::error::Error>> {
    use std::collections::BTreeMap;
    use isor_core::DeviceId;
    use isor_protocol::{
        CoreFxKind, CoreInstrumentKind, CoreRackSpec, FormatError, MacroBinding, MacroTargetDevice,
        MacroTargetRef, RackFxKind, RackFxSpec, RackInstrumentKind, RackInstrumentSpec,
        TrackSnapshot, topological_sidechain_order, valid_sidechain_sources,
    };

    // 1. Effective instrument & FX parameter evaluation order:
    // canonical defaults -> explicit params -> macro bindings in ascending slot 1..=8 order.
    let fx_sat_id = DeviceId::new("fx_sat")?;
    let fx_ghost_id = DeviceId::new("fx_ghost")?;

    let mut inst_overrides = BTreeMap::new();
    inst_overrides.insert("release_ms".to_owned(), 610.0);
    inst_overrides.insert("tine_bell".to_owned(), 0.9); // will be overridden by Macro 1 & Macro 5!

    let mut sat_overrides = BTreeMap::new();
    sat_overrides.insert("mix".to_owned(), 0.8);

    let inst = RackInstrumentSpec::new(
        RackInstrumentKind::Core(CoreInstrumentKind::Keys),
        Some(Arc::from("vintage-mk1-warm")),
        None,
        inst_overrides,
    )?;
    let sat = RackFxSpec::new(
        fx_sat_id.clone(),
        RackFxKind::Core(CoreFxKind::TapeSaturator),
        true,
        sat_overrides,
    )?;

    // Intentionally pass slot 5 before slot 1 into CoreRackSpec::new to verify deterministic slot sorting.
    let slot_5 = MacroBinding::new(
        5,
        "Drive",
        0.5,
        vec![
            MacroTargetRef::new(MacroTargetDevice::Fx(fx_sat_id.clone()), "drive", 0.2, 0.8)?,
            // Inverted target on tine_bell (0.6 -> 0.2 at 0.5 => 0.4), overriding slot 1!
            MacroTargetRef::new(MacroTargetDevice::Instrument, "tine_bell", 0.6, 0.2)?,
        ],
    )?;
    let slot_1 = MacroBinding::new(
        1,
        "Warmth",
        1.0,
        vec![
            MacroTargetRef::new(MacroTargetDevice::Instrument, "tine_bell", 0.1, 0.2)?,
            // Inverted target on tone (0.3 -> -0.5 at 1.0 => -0.5)
            MacroTargetRef::new(MacroTargetDevice::Fx(fx_sat_id.clone()), "tone", 0.3, -0.5)?,
        ],
    )?;

    let rack = CoreRackSpec::new(inst, vec![sat], vec![slot_5, slot_1])?;
    assert_eq!(rack.macros[0].slot, 1);
    assert_eq!(rack.macros[1].slot, 5);

    let eff_inst = rack.effective_instrument_params();
    assert_eq!(eff_inst.get("release_ms"), Some(&610.0)); // explicit override
    assert_eq!(eff_inst.get("tremolo_rate_hz"), Some(&4.2)); // canonical Core default
    assert_eq!(eff_inst.get("tine_bell"), Some(&0.4)); // slot 5 overrides slot 1

    let eff_sat = rack
        .effective_fx_params(&fx_sat_id)
        .ok_or("expected fx_sat effective params")?;
    assert_eq!(eff_sat.get("mix"), Some(&0.8)); // explicit override
    assert_eq!(eff_sat.get("asymmetry"), Some(&0.15)); // canonical Core default
    assert_eq!(eff_sat.get("drive"), Some(&0.5)); // slot 5
    assert_eq!(eff_sat.get("tone"), Some(&-0.5)); // slot 1 inverted

    assert!(rack.effective_fx_params(&fx_ghost_id).is_none());
    assert_eq!(rack.macro_value_or_default(1), (Arc::from("Warmth"), 1.0));
    assert_eq!(rack.macro_value_or_default(2), (Arc::from("Brightness"), 0.5));
    assert_eq!(rack.macro_value_or_default(0), (Arc::from("Macro"), 0.5));
    assert_eq!(rack.macro_value_or_default(99), (Arc::from("Macro"), 0.5));

    // 2. Topological sidechain ordering & valid_sidechain_sources.
    let id_0 = TrackId::new("trk_0")?;
    let id_1 = TrackId::new("trk_1")?;
    let id_2 = TrackId::new("trk_2")?;
    let id_3 = TrackId::new("trk_3")?;

    let t0 = Arc::new(TrackSnapshot::new(id_0.clone(), "Bass", TrackKind::Midi)?);
    let t1 = Arc::new(TrackSnapshot::new(id_1.clone(), "Keys", TrackKind::Midi)?);
    let t2 = Arc::new(TrackSnapshot::new(id_2.clone(), "Drums", TrackKind::Midi)?);
    let t3 = Arc::new(TrackSnapshot::new(id_3.clone(), "Pad", TrackKind::Midi)?);

    // Unconstrained: preserves exact [0, 1, 2, 3] order.
    let indep = vec![Arc::clone(&t0), Arc::clone(&t1), Arc::clone(&t2), Arc::clone(&t3)];
    assert_eq!(topological_sidechain_order(&indep)?, vec![0, 1, 2, 3]);
    assert_eq!(
        valid_sidechain_sources(&indep, &id_0),
        vec![id_1.clone(), id_2.clone(), id_3.clone()]
    );

    // Already ordered (trk_2 taps trk_0): preserves [0, 1, 2].
    let mut t2_from_0 = (*t2).clone();
    t2_from_0.sidechain = Some(SidechainRoute::new(id_0.clone(), -4.0, 120.0)?);
    assert_eq!(
        topological_sidechain_order(&[Arc::clone(&t0), Arc::clone(&t1), Arc::new(t2_from_0)])?,
        vec![0, 1, 2]
    );

    // Reordering when trk_0 taps trk_2: index 2 MUST precede index 0!
    let mut t0_from_2 = (*t0).clone();
    t0_from_2.sidechain = Some(SidechainRoute::new(id_2.clone(), -4.5, 140.0)?);
    let reordered_tracks = vec![Arc::new(t0_from_2.clone()), Arc::clone(&t1), Arc::clone(&t2)];
    let order = topological_sidechain_order(&reordered_tracks)?;
    assert_eq!(order, vec![2, 0, 1]);
    let pos_2 = order.iter().position(|&i| i == 2).unwrap_or(usize::MAX);
    let pos_0 = order.iter().position(|&i| i == 0).unwrap_or(0);
    assert!(pos_2 < pos_0);

    // Because trk_0 taps trk_2, trk_2 CANNOT tap trk_0 (would create 2-hop cycle 0 -> 2 -> 0),
    // while trk_2 CAN still tap trk_1!
    assert_eq!(valid_sidechain_sources(&reordered_tracks, &id_2), vec![id_1.clone()]);

    // Dangling source rejection.
    let ghost_tracks = vec![Arc::new(t0_from_2.clone()), Arc::clone(&t1)];
    assert!(matches!(
        topological_sidechain_order(&ghost_tracks),
        Err(FormatError::DanglingSidechain { .. })
    ));

    // 2-hop cycle rejection (trk_0 -> trk_2 -> trk_0).
    let mut t2_cycle = (*t2).clone();
    t2_cycle.sidechain = Some(SidechainRoute::new(id_0.clone(), -3.0, 100.0)?);
    assert!(matches!(
        topological_sidechain_order(&[Arc::new(t0_from_2), Arc::new(t2_cycle)]),
        Err(FormatError::CyclicSidechain { .. })
    ));

    // 3-hop cycle rejection (trk_0 -> trk_1 -> trk_2 -> trk_0) & valid_sidechain_sources exclusion.
    let mut c0 = (*t0).clone();
    c0.sidechain = Some(SidechainRoute::new(id_1.clone(), -3.0, 100.0)?);
    let mut c1 = (*t1).clone();
    c1.sidechain = Some(SidechainRoute::new(id_2.clone(), -3.0, 100.0)?);

    // Before closing the 3-hop cycle: trk_2 cannot choose trk_0 or trk_1, only trk_3!
    let open_chain = vec![
        Arc::new(c0.clone()),
        Arc::new(c1.clone()),
        Arc::clone(&t2),
        Arc::clone(&t3),
    ];
    assert_eq!(topological_sidechain_order(&open_chain)?, vec![2, 1, 0, 3]);
    assert_eq!(valid_sidechain_sources(&open_chain, &id_2), vec![id_3]);

    let mut c2 = (*t2).clone();
    c2.sidechain = Some(SidechainRoute::new(id_0, -3.0, 100.0)?);
    assert!(matches!(
        topological_sidechain_order(&[Arc::new(c0), Arc::new(c1), Arc::new(c2)]),
        Err(FormatError::CyclicSidechain { .. })
    ));

    Ok(())
}

#[test]
fn slice04_mock_backend_all_11_rack_macro_commands_sidechain_cycles_undo_and_ab_preview()
-> Result<(), Box<dyn std::error::Error>> {
    use isor_core::DeviceId;
    use isor_protocol::{
        CoreFxKind, CoreInstrumentKind, CoreRackSpec, FormatError, MacroBinding, MacroTargetDevice,
        MacroTargetRef, RackFxSpec, RackInstrumentSpec,
    };

    let backend = MockStudioBackend::default();
    let drums_id = TrackId::new("trk_drums")?;
    let keys_id = TrackId::new("trk_keys")?;
    let bass_id = TrackId::new("trk_bass")?;

    backend.send_command(ProjectCommand::AddTrack {
        track_id: drums_id.clone(),
        name: "Drums".to_owned(),
        kind: TrackKind::Midi,
        register_hint: Some("percussion".to_owned()),
    })?;
    backend.send_command(ProjectCommand::AddTrack {
        track_id: keys_id.clone(),
        name: "Keys".to_owned(),
        kind: TrackKind::Midi,
        register_hint: Some("C3..C5".to_owned()),
    })?;
    backend.send_command(ProjectCommand::AddTrack {
        track_id: bass_id.clone(),
        name: "Bass".to_owned(),
        kind: TrackKind::Midi,
        register_hint: Some("C1..C3".to_owned()),
    })?;

    // Initially rack is None, while resolved_rack() synthesizes Drum & Keys defaults.
    let init_snap = backend.snapshot();
    assert!(init_snap.tracks[0].rack.is_none());
    assert_eq!(
        init_snap.tracks[0].resolved_rack().instrument.kind,
        CoreInstrumentKind::Drum.into()
    );
    assert_eq!(
        init_snap.tracks[1].resolved_rack().instrument.kind,
        CoreInstrumentKind::Keys.into()
    );

    // Structural sharing check: mutating Keys rack keeps Drums Arc<TrackSnapshot> untouched!
    let drums_arc_before = Arc::clone(&init_snap.tracks[0]);

    // 1. SetMacroValue on unmaterialized track materializes resolved_rack() and updates slot 1.
    backend.send_command(ProjectCommand::SetMacroValue {
        track_id: keys_id.clone(),
        slot: 1,
        value: 0.72,
    })?;
    let after_m1 = backend.snapshot();
    assert!(Arc::ptr_eq(&drums_arc_before, &after_m1.tracks[0]));
    assert!(after_m1.tracks[1].rack.is_some());
    assert_eq!(
        after_m1.tracks[1].resolved_rack().macro_value_or_default(1).1,
        0.72
    );

    // 2. RemoveMacroBinding & re-inserting via SetMacroValue with canonical label.
    backend.send_command(ProjectCommand::RemoveMacroBinding {
        track_id: keys_id.clone(),
        slot: 8,
    })?;
    assert!(
        backend.snapshot().tracks[1]
            .resolved_rack()
            .macro_for_slot(8)
            .is_none()
    );
    // Removing absent slot 8 again returns NotFound without bumping revision_id.
    let rev_before_err = backend.snapshot().revision_id;
    assert!(matches!(
        backend.send_command(ProjectCommand::RemoveMacroBinding {
            track_id: keys_id.clone(),
            slot: 8,
        }),
        Err(ProtocolError::NotFound { kind: "MacroSlot", .. })
    ));
    assert_eq!(backend.snapshot().revision_id, rev_before_err);

    backend.send_command(ProjectCommand::SetMacroValue {
        track_id: keys_id.clone(),
        slot: 8,
        value: 0.64,
    })?;
    assert_eq!(
        backend.snapshot().tracks[1]
            .resolved_rack()
            .macro_value_or_default(8),
        (Arc::from("Air"), 0.64)
    );

    // 3. SetRackInstrument switches Keys -> Poly, preserving fx_chain & Fx macro targets while pruning Keys-only tine_bell Instrument target!
    backend.send_command(ProjectCommand::SetRackInstrument {
        track_id: keys_id.clone(),
        instrument: RackInstrumentSpec::core(CoreInstrumentKind::Poly),
    })?;
    let poly_rack = backend.snapshot().tracks[1].resolved_rack();
    assert_eq!(poly_rack.instrument.kind, CoreInstrumentKind::Poly.into());
    assert_eq!(poly_rack.fx_chain.len(), 4);
    // Slot 1 had fx_sat.tone and instrument.tine_bell -> fx_sat.tone kept, tine_bell pruned!
    let slot1_targets = &poly_rack
        .macro_for_slot(1)
        .ok_or("missing slot 1")?
        .targets;
    assert_eq!(slot1_targets.len(), 1);
    assert_eq!(slot1_targets[0].param.as_ref(), "tone");

    // 4. SetRackInstrumentParam
    backend.send_command(ProjectCommand::SetRackInstrumentParam {
        track_id: keys_id.clone(),
        param: "cutoff_hz".to_owned(),
        value: 3_200.0,
    })?;
    assert_eq!(
        backend.snapshot().tracks[1]
            .resolved_rack()
            .effective_instrument_params()
            .get("cutoff_hz"),
        Some(&3_200.0)
    );

    // 5. AddRackFx (indexed insert at 0), ReorderRackFx, SetRackFxEnabled, SetRackFxParam, SetMacroBinding, RemoveRackFx
    let comp_id = DeviceId::new("fx_sc_comp")?;
    backend.send_command(ProjectCommand::AddRackFx {
        track_id: keys_id.clone(),
        fx: RackFxSpec::core(comp_id.clone(), CoreFxKind::SidechainComp, true)?,
        index: Some(0),
    })?;
    assert_eq!(
        backend.snapshot().tracks[1].resolved_rack().fx_chain[0].id,
        comp_id
    );

    // Duplicate FX ID is rejected cleanly.
    assert!(matches!(
        backend.send_command(ProjectCommand::AddRackFx {
            track_id: keys_id.clone(),
            fx: RackFxSpec::core(comp_id.clone(), CoreFxKind::LushReverb, true)?,
            index: None,
        }),
        Err(ProtocolError::Format(FormatError::DuplicateId { kind: "DeviceId", .. }))
    ));

    backend.send_command(ProjectCommand::ReorderRackFx {
        track_id: keys_id.clone(),
        device_id: comp_id.clone(),
        target_index: 2,
    })?;
    assert_eq!(
        backend.snapshot().tracks[1].resolved_rack().fx_chain[2].id,
        comp_id
    );

    backend.send_command(ProjectCommand::SetRackFxEnabled {
        track_id: keys_id.clone(),
        device_id: comp_id.clone(),
        enabled: false,
    })?;
    assert!(!backend.snapshot().tracks[1].resolved_rack().fx_chain[2].enabled);

    backend.send_command(ProjectCommand::SetRackFxParam {
        track_id: keys_id.clone(),
        device_id: comp_id.clone(),
        param: "threshold_db".to_owned(),
        value: -24.5,
    })?;
    assert_eq!(
        backend.snapshot().tracks[1]
            .resolved_rack()
            .effective_fx_params(&comp_id)
            .and_then(|m| m.get("threshold_db").copied()),
        Some(-24.5)
    );

    // SetMacroBinding targeting comp_id succeeds; targeting unknown FX fails without mutating revision.
    backend.send_command(ProjectCommand::SetMacroBinding {
        track_id: keys_id.clone(),
        binding: MacroBinding::new(
            3,
            "Glue",
            0.5,
            vec![MacroTargetRef::new(
                MacroTargetDevice::Fx(comp_id.clone()),
                "ratio",
                2.0,
                10.0,
            )?],
        )?,
    })?;
    assert_eq!(
        backend.snapshot().tracks[1]
            .resolved_rack()
            .effective_fx_params(&comp_id)
            .and_then(|m| m.get("ratio").copied()),
        Some(6.0)
    );

    let rev_before_dangling = backend.snapshot().revision_id;
    assert!(matches!(
        backend.send_command(ProjectCommand::SetMacroBinding {
            track_id: keys_id.clone(),
            binding: MacroBinding::new(
                3,
                "Bad",
                0.5,
                vec![MacroTargetRef::new(
                    MacroTargetDevice::Fx(DeviceId::new("fx_unknown")?),
                    "ratio",
                    2.0,
                    10.0,
                )?],
            )?,
        }),
        Err(ProtocolError::Format(FormatError::UnknownMacroTargetDevice { slot: 3, .. }))
    ));
    assert_eq!(backend.snapshot().revision_id, rev_before_dangling);

    // RemoveRackFx removes comp_id AND prunes its target from Macro slot 3!
    backend.send_command(ProjectCommand::RemoveRackFx {
        track_id: keys_id.clone(),
        device_id: comp_id.clone(),
    })?;
    let after_rm_fx = backend.snapshot().tracks[1].resolved_rack();
    assert!(after_rm_fx.fx_chain.iter().all(|f| f.id != comp_id));
    assert!(
        after_rm_fx
            .macro_for_slot(3)
            .ok_or("missing slot 3")?
            .targets
            .is_empty()
    );

    // 6. SetTrackRack explicit Some & reset to None + Undo/Redo!
    let custom_drum_rack = CoreRackSpec::default_for_track(TrackKind::Midi, true);
    backend.send_command(ProjectCommand::SetTrackRack {
        track_id: drums_id.clone(),
        rack: Some(custom_drum_rack.clone()),
    })?;
    assert_eq!(
        backend.snapshot().tracks[0].rack.as_deref(),
        Some(&custom_drum_rack)
    );
    backend.send_command(ProjectCommand::SetTrackRack {
        track_id: drums_id.clone(),
        rack: None,
    })?;
    assert!(backend.snapshot().tracks[0].rack.is_none());
    backend.send_command(ProjectCommand::Undo)?;
    assert_eq!(
        backend.snapshot().tracks[0].rack.as_deref(),
        Some(&custom_drum_rack)
    );
    backend.send_command(ProjectCommand::Redo)?;
    assert!(backend.snapshot().tracks[0].rack.is_none());

    // 7. A/B Preview isolation on Rack mutations (BeginPreview -> SetMacroValue -> ToggleAbSlot -> Revert / Accept).
    let base_cutoff = 3_200.0;
    backend.send_command(ProjectCommand::BeginPreview {
        summary: "Brighter synth filter".to_owned(),
    })?;
    backend.send_command(ProjectCommand::SetRackInstrumentParam {
        track_id: keys_id.clone(),
        param: "cutoff_hz".to_owned(),
        value: 9_600.0,
    })?;
    assert_eq!(
        backend.snapshot().tracks[1]
            .resolved_rack()
            .effective_instrument_params()
            .get("cutoff_hz"),
        Some(&9_600.0)
    );
    backend.send_command(ProjectCommand::ToggleAbSlot)?;
    assert_eq!(
        backend.snapshot().tracks[1]
            .resolved_rack()
            .effective_instrument_params()
            .get("cutoff_hz"),
        Some(&base_cutoff)
    );
    backend.send_command(ProjectCommand::AcceptPreview)?;
    assert_eq!(
        backend.snapshot().tracks[1]
            .resolved_rack()
            .effective_instrument_params()
            .get("cutoff_hz"),
        Some(&9_600.0)
    );
    backend.send_command(ProjectCommand::Undo)?;
    assert_eq!(
        backend.snapshot().tracks[1]
            .resolved_rack()
            .effective_instrument_params()
            .get("cutoff_hz"),
        Some(&base_cutoff)
    );

    // 8. Multi-hop sidechain cycle rejection in MockStudioBackend (Bass -> Keys -> Drums -> Bass).
    backend.send_command(ProjectCommand::SetTrackSidechain {
        track_id: bass_id.clone(),
        sidechain: Some(SidechainRoute::new(keys_id.clone(), -4.0, 120.0)?),
    })?;
    backend.send_command(ProjectCommand::SetTrackSidechain {
        track_id: keys_id.clone(),
        sidechain: Some(SidechainRoute::new(drums_id.clone(), -3.0, 100.0)?),
    })?;

    let rev_pre_cycle = backend.snapshot().revision_id;
    let cycle_res = backend.send_command(ProjectCommand::SetTrackSidechain {
        track_id: drums_id.clone(),
        sidechain: Some(SidechainRoute::new(bass_id, -5.0, 150.0)?),
    });
    assert!(matches!(
        cycle_res,
        Err(ProtocolError::Format(FormatError::CyclicSidechain { .. }))
    ));
    assert_eq!(backend.snapshot().revision_id, rev_pre_cycle);
    assert!(backend.snapshot().tracks[0].sidechain.is_none());

    Ok(())
}
