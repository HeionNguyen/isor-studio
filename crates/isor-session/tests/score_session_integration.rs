use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use isor_core::{
    ClipId, DEFAULT_PPQ, DEFAULT_SAMPLE_RATE, NoteId, Pitch, PitchClass, Scale, ScaleMode, Tick,
    TimeSignature, TrackId,
};
use isor_protocol::{
    AbSlot, BackendEvent, ChordEvent, CompiledMidiClip, FormatError, GridResolution, HumanizeSpec,
    MIXER_TOML_FILE, MidiNotePatch, MidiNoteSpec, ProjectCommand, ProtocolError, SESSION_TOML_FILE,
    ScoreClipMode, StudioBackendHandle, TrackKind,
};
use isor_session::{SessionBackend, SessionState, load_isor_folder, save_isor_folder};

static SCORE_TEST_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDirGuard {
    root: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> Result<Self, std::io::Error> {
        let pid = std::process::id();
        let seq = SCORE_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("isor_score_session_test_{label}_{pid}_{seq}"));
        if root.exists() {
            fs::remove_dir_all(&root)?;
        }
        fs::create_dir_all(&root)?;
        Ok(Self { root })
    }

    fn bundle(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

const DRUMS_SCORE: &str = r#"@isor-score v1
groove = "boombap-swing-58"
humanize = { timing_ms = 6.0, velocity_pct = 12.0, seed = 42 }

[clip "verse_groove" bars=5..13 loop_bars=2]
grid res=1/16 {
  kick  (C1):  X... .... ..x. X... | X... .... .x.. X..g
  snare (D1):  .... X... .... X... | .... X..g .... X...
  chh   (F#1): x.g. x.g. x.g. x.g. | x.g. x.g. x.g. x.o.
}
"#;

const RHODES_SCORE: &str = r#"@isor-score v1
groove = "neo-soul-laidback"
humanize = { timing_ms = 9.0, velocity_pct = 15.0, strum_ms = 18.0, seed = 108 }

[clip "verse_chords" bars=5..13]
5.1  : [F3 Ab3 C4 Eb4 G4] * 3.5 @78
6.4+ : [E3 Ab3 C4 D4]     * 0.5 @64
7.1  : [C3 G3 Bb3 Eb4]    * 4.0 @74
9.1  : [Db3 F3 Ab3 C4 Eb4]* 4.0 @80
11.1 : [C3 E3 Bb3 Db4]    * 4.0 @76
"#;

#[test]
fn set_track_score_dsl_compiles_validates_errors_and_updates_scale_lock_with_chord_track()
-> Result<(), Box<dyn std::error::Error>> {
    let drums_id = TrackId::new("trk_drums")?;
    let rhodes_id = TrackId::new("trk_rhodes")?;
    let vox_id = TrackId::new("trk_vox")?;

    let state = SessionState::default()
        .with_bpm(90.0)?
        .with_scale(Scale::new(PitchClass::F, ScaleMode::Aeolian, true))
        .with_added_track(
            drums_id.clone(),
            "Drums",
            TrackKind::Midi,
            Some("percussion"),
        )?
        .with_added_track(rhodes_id.clone(), "Rhodes", TrackKind::Midi, None)?
        .with_added_track(vox_id.clone(), "Vocal Stem", TrackKind::Audio, None)?;

    let backend = SessionBackend::new(state);

    // Non-MIDI tracks reject score DSL compilation.
    let audio_err = backend.send_command(ProjectCommand::SetTrackScoreDsl {
        track_id: vox_id,
        score_dsl: "@isor-score v1\n".to_owned(),
    });
    assert!(matches!(
        audio_err,
        Err(ProtocolError::Format(FormatError::NonMidiTrackClips { .. }))
    ));

    // Malformed score DSL returns structured ScoreCompilation diagnostics and leaves track untouched.
    let bad_err = backend.send_command(ProjectCommand::SetTrackScoreDsl {
        track_id: rhodes_id.clone(),
        score_dsl: "@isor-score v1\n[clip \"bad\" bars=1..3]\nnotes {\n  bar 1: Z9:1.0:1.0@90\n}\n"
            .to_owned(),
    });
    match bad_err {
        Err(ProtocolError::ScoreCompilation { diagnostics }) => {
            assert_eq!(diagnostics.len(), 1);
            assert_eq!(diagnostics[0].span.line, 4);
            assert_eq!(diagnostics[0].span.column, 10);
        }
        other => panic!("expected ScoreCompilation error, got {other:?}"),
    }
    assert!(backend.snapshot().tracks[1].clips.is_empty());

    // Compile valid Drums and Rhodes scores.
    backend.send_command(ProjectCommand::SetTrackScoreDsl {
        track_id: drums_id,
        score_dsl: DRUMS_SCORE.to_owned(),
    })?;
    backend.send_command(ProjectCommand::SetTrackScoreDsl {
        track_id: rhodes_id,
        score_dsl: RHODES_SCORE.to_owned(),
    })?;

    let snap = backend.snapshot();
    assert_eq!(snap.tracks[0].clips.len(), 1);
    assert_eq!(snap.tracks[0].clips[0].notes.len(), 112);
    assert!(snap.tracks[0].score_diagnostics.is_empty());

    // In RHODES_SCORE: `6.4+` E3/D4 is 0.5 beat (exempt passing chord!), whereas `11.1 : [C3 E3 Bb3 Db4] * 4.0`
    // has sustained `E3` (4.0 beats) outside F Aeolian -> 1 ScaleLockOutOfKey warning!
    assert_eq!(snap.tracks[1].clips.len(), 1);
    assert_eq!(snap.tracks[1].score_diagnostics.len(), 1);

    // Adding `11.1: C7b9` on Global Chord Track justifies `E3` and clears the Scale-Lock warning!
    backend.send_command(ProjectCommand::SetChordEvent(ChordEvent::parse_wire(
        "11.1: C7b9",
    )?))?;
    let snap_justified = backend.snapshot();
    assert!(
        snap_justified.tracks[1].score_diagnostics.is_empty(),
        "expected active C7b9 chord to clear Scale-Lock warning on E3"
    );

    Ok(())
}

#[test]
fn piano_roll_commands_preserve_sibling_clip_arc_sharing_scale_snap_and_drift_free_humanize()
-> Result<(), Box<dyn std::error::Error>> {
    let drums_id = TrackId::new("trk_drums")?;
    let keys_id = TrackId::new("trk_keys")?;

    let state = SessionState::default()
        .with_bpm(96.0)?
        .with_scale(Scale::new(PitchClass::C, ScaleMode::Ionian, true))
        .with_added_track(
            drums_id.clone(),
            "Drums",
            TrackKind::Midi,
            Some("percussion"),
        )?
        .with_added_track(keys_id.clone(), "Keys", TrackKind::Midi, None)?;

    let backend = SessionBackend::new(state);

    let clip_a_id = ClipId::new("clip_intro")?;
    let clip_b_id = ClipId::new("clip_verse")?;
    let clip_a = CompiledMidiClip::new(
        clip_a_id.clone(),
        "Intro Keys",
        1,
        4,
        None,
        ScoreClipMode::Notes,
        GridResolution::Sixteenth,
        Some(Arc::from("neo-soul-laidback")),
        DEFAULT_PPQ,
        HumanizeSpec::new(8.0, 14.0, 12.0, 1.0, 777)?,
        Vec::new(),
    )?;
    let clip_b = CompiledMidiClip::empty_notes_clip(clip_b_id.clone(), "Verse Keys", 5, 4)?;

    backend.send_command(ProjectCommand::UpsertMidiClip {
        track_id: keys_id.clone(),
        clip: clip_a,
    })?;
    backend.send_command(ProjectCommand::UpsertMidiClip {
        track_id: keys_id.clone(),
        clip: clip_b,
    })?;

    // Overlapping clip bar span is rejected cleanly.
    let overlap_clip =
        CompiledMidiClip::empty_notes_clip(ClipId::new("clip_overlap")?, "Overlap", 4, 2)?;
    let overlap_res = backend.send_command(ProjectCommand::UpsertMidiClip {
        track_id: keys_id.clone(),
        clip: overlap_clip,
    });
    assert!(matches!(
        overlap_res,
        Err(ProtocolError::Format(FormatError::OverlappingClips { .. }))
    ));

    let snap_0 = backend.snapshot();
    let drums_arc_0 = Arc::clone(&snap_0.tracks[0]);
    let clip_b_arc_0 = Arc::clone(&snap_0.tracks[1].clips[1]);

    // Draw out-of-scale C#4 on C Ionian (`scale_lock = true`) -> snapped to C4 or D4!
    let c_sharp_4 = Pitch::parse("C#4")?;
    backend.send_command(ProjectCommand::AddMidiNote {
        track_id: keys_id.clone(),
        clip_id: clip_a_id.clone(),
        note: MidiNoteSpec::new(None, c_sharp_4, Tick::ZERO, 960, 100)?,
    })?;

    let snap_1 = backend.snapshot();
    // Untouched track AND untouched sibling clip (`clip_verse`) preserve `Arc::ptr_eq`!
    assert!(Arc::ptr_eq(&drums_arc_0, &snap_1.tracks[0]));
    assert!(Arc::ptr_eq(&clip_b_arc_0, &snap_1.tracks[1].clips[1]));

    let added_note = snap_1.tracks[1].clips[0].notes[0];
    assert_eq!(added_note.id, NoteId::FIRST);
    assert!(
        snap_1.transport.scale.contains(added_note.pitch),
        "drawn pitch {} should have snapped into C Ionian",
        added_note.pitch
    );
    assert_eq!(added_note.authored_start_tick, Tick::ZERO);
    assert_eq!(added_note.authored_velocity, 100);

    // Move & resize & velocity update via UpdateMidiNote.
    let f_sharp_4 = Pitch::parse("F#4")?;
    backend.send_command(ProjectCommand::UpdateMidiNote {
        track_id: keys_id.clone(),
        clip_id: clip_a_id.clone(),
        note_id: NoteId::FIRST,
        patch: MidiNotePatch::new(Some(f_sharp_4), Some(Tick::new(480)), Some(1440), Some(110))?,
    })?;

    let snap_2 = backend.snapshot();
    assert!(Arc::ptr_eq(&clip_b_arc_0, &snap_2.tracks[1].clips[1]));
    let moved = snap_2.tracks[1].clips[0].notes[0];
    assert!(snap_2.transport.scale.contains(moved.pitch));
    assert_eq!(moved.authored_start_tick, Tick::new(480));
    assert_eq!(moved.duration_ticks, 1440);
    assert_eq!(moved.authored_velocity, 110);

    // Groove / Humanize % slider: 100% -> 0% -> 50% -> 100% produces zero drift!
    let full_humanize_notes = snap_2.tracks[1].clips[0].notes.clone();

    backend.send_command(ProjectCommand::SetClipGrooveHumanize {
        track_id: keys_id.clone(),
        clip_id: clip_a_id.clone(),
        groove: Some("neo-soul-laidback".to_owned()),
        humanize: HumanizeSpec::new(8.0, 14.0, 12.0, 0.0, 777)?,
    })?;
    let snap_zero = backend.snapshot();
    let zero_note = snap_zero.tracks[1].clips[0].notes[0];
    assert_eq!(zero_note.start_tick, Tick::new(480));
    assert_eq!(zero_note.velocity, 110);

    backend.send_command(ProjectCommand::SetClipGrooveHumanize {
        track_id: keys_id.clone(),
        clip_id: clip_a_id.clone(),
        groove: Some("neo-soul-laidback".to_owned()),
        humanize: HumanizeSpec::new(8.0, 14.0, 12.0, 1.0, 777)?,
    })?;
    let snap_restored = backend.snapshot();
    assert_eq!(snap_restored.tracks[1].clips[0].notes, full_humanize_notes);

    // Delete note & remove clip.
    backend.send_command(ProjectCommand::DeleteMidiNote {
        track_id: keys_id.clone(),
        clip_id: clip_a_id.clone(),
        note_id: NoteId::FIRST,
    })?;
    assert!(backend.snapshot().tracks[1].clips[0].notes.is_empty());

    backend.send_command(ProjectCommand::RemoveMidiClip {
        track_id: keys_id,
        clip_id: clip_a_id,
    })?;
    let snap_final = backend.snapshot();
    assert_eq!(snap_final.tracks[1].clips.len(), 1);
    assert!(Arc::ptr_eq(&clip_b_arc_0, &snap_final.tracks[1].clips[0]));

    Ok(())
}

#[test]
fn preview_branch_isolates_note_edits_blocks_undo_redo_and_force_sends_newest_snapshot()
-> Result<(), Box<dyn std::error::Error>> {
    let lead_id = TrackId::new("trk_lead")?;
    let clip_id = ClipId::new("lead_clip")?;
    let initial_clip = CompiledMidiClip::empty_notes_clip(clip_id.clone(), "Lead", 1, 4)?;
    let state = SessionState::default()
        .with_added_track(lead_id.clone(), "Lead", TrackKind::Midi, None)?
        .with_upserted_midi_clip(&lead_id, initial_clip)?;

    let store = isor_session::SessionStore::new(state);
    // Bounded event channel capacity = 2 to verify `force_send` evicts oldest stale snapshots.
    let backend = SessionBackend::with_config(
        store,
        2,
        Arc::new(isor_session::SessionTelemetry::new(DEFAULT_SAMPLE_RATE)),
    );
    let rx = backend.subscribe_events();

    let c4 = Pitch::parse("C4")?;
    let e4 = Pitch::parse("E4")?;

    backend.send_command(ProjectCommand::AddMidiNote {
        track_id: lead_id.clone(),
        clip_id: clip_id.clone(),
        note: MidiNoteSpec::new(None, c4, Tick::ZERO, 960, 96)?,
    })?;

    // Undo / Redo before preview works cleanly.
    backend.send_command(ProjectCommand::Undo)?;
    assert!(backend.snapshot().tracks[0].clips[0].notes.is_empty());
    backend.send_command(ProjectCommand::Redo)?;
    assert_eq!(backend.snapshot().tracks[0].clips[0].notes.len(), 1);

    // Fork PreviewB and add a second note inside PreviewB.
    backend.send_command(ProjectCommand::BeginPreview {
        summary: "@composer harmony variation".to_owned(),
    })?;
    backend.send_command(ProjectCommand::AddMidiNote {
        track_id: lead_id,
        clip_id,
        note: MidiNoteSpec::new(None, e4, Tick::new(960), 960, 102)?,
    })?;

    let preview_snap = backend.snapshot();
    assert!(preview_snap.has_pending_preview);
    assert!(!preview_snap.can_undo);
    assert!(!preview_snap.can_redo);
    assert_eq!(preview_snap.tracks[0].clips[0].notes.len(), 2);

    // Undo & Redo are strictly rejected while preview is pending.
    assert!(backend.send_command(ProjectCommand::Undo).is_err());
    assert!(backend.send_command(ProjectCommand::Redo).is_err());

    // Switching to OriginalA reveals untouched 1-note base state.
    backend.send_command(ProjectCommand::SetAbSlot(AbSlot::OriginalA))?;
    assert_eq!(backend.snapshot().tracks[0].clips[0].notes.len(), 1);

    // Accepting preview commits the 2-note state as a single atomic Undo entry.
    backend.send_command(ProjectCommand::AcceptPreview)?;
    let accepted = backend.snapshot();
    assert!(!accepted.has_pending_preview);
    assert!(accepted.can_undo);
    assert_eq!(accepted.tracks[0].clips[0].notes.len(), 2);

    // Drain bounded capacity=2 subscriber channel: newest revision was never tail-dropped!
    let mut last_rev = None;
    while let Ok(ev) = rx.try_recv() {
        if let BackendEvent::SnapshotUpdated(s) = ev {
            if let Some(prev) = last_rev {
                assert!(s.revision_id > prev);
            }
            last_rev = Some(s.revision_id);
        }
    }
    assert_eq!(last_rev, Some(accepted.revision_id));

    backend.send_command(ProjectCommand::Undo)?;
    assert_eq!(backend.snapshot().tracks[0].clips[0].notes.len(), 1);

    Ok(())
}

#[test]
fn isor_folder_scores_persistence_zero_byte_drift_and_stale_score_cleanup()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDirGuard::new("scores_io")?;
    let dir_a = tmp.bundle("neo_soul.isor");
    let dir_b = tmp.bundle("neo_soul_copy.isor");

    let drums_id = TrackId::new("trk_drums")?;
    let rhodes_id = TrackId::new("trk_rhodes")?;
    let lead_id = TrackId::new("trk_lead")?;
    let empty_midi_id = TrackId::new("trk_pad_empty")?;

    let lead_clip_id = ClipId::new("lead_hook")?;
    let lead_clip = CompiledMidiClip::new(
        lead_clip_id.clone(),
        "Lead Hook",
        5,
        4,
        None,
        ScoreClipMode::Notes,
        GridResolution::ThirtySecond,
        Some(Arc::from("funk-pocket")),
        DEFAULT_PPQ,
        HumanizeSpec::new(5.0, 10.0, 0.0, 0.8, 321)?,
        Vec::new(),
    )?;

    let state = SessionState::default()
        .with_title("Neo-Soul Score Persistence")?
        .with_bpm(92.0)?
        .with_time_signature(TimeSignature::COMMON_4_4)?
        .with_scale(Scale::new(PitchClass::F, ScaleMode::Aeolian, true))
        .with_chord_event(ChordEvent::parse_wire("5.1: Fm9")?)?
        .with_chord_event(ChordEvent::parse_wire("11.1: C7b9")?)?
        .with_added_track(
            drums_id.clone(),
            "Drums",
            TrackKind::Midi,
            Some("percussion"),
        )?
        .with_added_track(rhodes_id.clone(), "Rhodes", TrackKind::Midi, None)?
        .with_added_track(lead_id.clone(), "Lead", TrackKind::Midi, None)?
        .with_added_track(empty_midi_id, "Empty Pad", TrackKind::Midi, None)?
        .with_track_score_dsl(&drums_id, DRUMS_SCORE)?
        .with_track_score_dsl(&rhodes_id, RHODES_SCORE)?
        .with_upserted_midi_clip(&lead_id, lead_clip)?
        .with_added_midi_note(
            &lead_id,
            &lead_clip_id,
            MidiNoteSpec::new(None, Pitch::parse("F4")?, Tick::new(120), 840, 104)?,
        )?;

    save_isor_folder(&dir_a, &state)?;

    let drums_score_path_a = dir_a.join("scores/trk_drums.score");
    let rhodes_score_path_a = dir_a.join("scores/trk_rhodes.score");
    let lead_score_path_a = dir_a.join("scores/trk_lead.score");
    let empty_score_path_a = dir_a.join("scores/trk_pad_empty.score");

    assert!(drums_score_path_a.is_file());
    assert!(rhodes_score_path_a.is_file());
    assert!(lead_score_path_a.is_file());
    assert!(
        !empty_score_path_a.exists(),
        "empty MIDI track must not emit an empty .score file"
    );

    let loaded_1 = load_isor_folder(&dir_a, DEFAULT_SAMPLE_RATE)?;
    save_isor_folder(&dir_b, &loaded_1)?;
    let loaded_2 = load_isor_folder(&dir_b, DEFAULT_SAMPLE_RATE)?;

    assert_eq!(loaded_1, loaded_2);

    // Verify 0-byte-drift across session.toml, mixer.toml, and every scores/*.score file!
    for rel in [
        SESSION_TOML_FILE,
        MIXER_TOML_FILE,
        "scores/trk_drums.score",
        "scores/trk_rhodes.score",
        "scores/trk_lead.score",
    ] {
        let bytes_a = fs::read(dir_a.join(rel))?;
        let bytes_b = fs::read(dir_b.join(rel))?;
        assert_eq!(bytes_a, bytes_b, "0-byte-drift violated for {rel}");
    }

    // Removing the last clip on `trk_lead` and saving removes the stale `scores/trk_lead.score` file.
    let state_without_lead = loaded_1.with_removed_midi_clip(&lead_id, &lead_clip_id)?;
    save_isor_folder(&dir_a, &state_without_lead)?;
    assert!(
        !lead_score_path_a.exists(),
        "stale scores/trk_lead.score should be removed when clips become empty"
    );

    let reloaded_clean = load_isor_folder(&dir_a, DEFAULT_SAMPLE_RATE)?;
    assert!(reloaded_clean.tracks()[2].clips.is_empty());

    Ok(())
}
