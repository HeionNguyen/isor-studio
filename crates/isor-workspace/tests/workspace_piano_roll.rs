use std::sync::Arc;

use gpui::{Entity, Modifiers, MouseButton, TestAppContext, VisualTestContext, point, px};
use isor_core::{
    BarBeat, ClipId, DEFAULT_PPQ, NoteId, Pitch, PitchClass, Scale, ScaleMode, SectionId, Tick,
    TimeSignature, TrackId,
};
use isor_protocol::{
    ChordEvent, CompiledMidiClip, CompiledMidiNote, GridResolution, HumanizeSpec, LoopRange,
    MockStudioBackend, ProjectCommand, ScoreClipMode, SessionViewSnapshot, SongSection,
    StudioBackendHandle, TrackKind, TrackSnapshot,
};
use isor_workspace::{InspectorTab, IsorWorkspace};

fn build_workspace_score_fixture() -> SessionViewSnapshot {
    let mut snap = SessionViewSnapshot::default();
    snap.transport.title = Arc::from("Velvet Pocket");
    snap.transport.bpm = 98.0;
    snap.transport.time_signature = TimeSignature::COMMON_4_4;
    snap.transport.ppq = DEFAULT_PPQ;
    snap.transport.scale = Scale::new(PitchClass::A, ScaleMode::Aeolian, true);
    snap.transport.loop_range = None;

    let intro = SongSection::new(
        SectionId::new("sec_intro").unwrap_or_else(|e| panic!("{e}")),
        "Intro",
        1,
        4,
        "#4ea1ff",
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let verse = SongSection::new(
        SectionId::new("sec_verse").unwrap_or_else(|e| panic!("{e}")),
        "Verse",
        5,
        8,
        "#34d399",
    )
    .unwrap_or_else(|e| panic!("{e}"));
    snap.sections = Arc::from([intro, verse]);

    let c1 = ChordEvent::new(BarBeat::new(1, 1, 0), "Am9").unwrap_or_else(|e| panic!("{e}"));
    let c2 = ChordEvent::new(BarBeat::new(5, 1, 0), "Fmaj7").unwrap_or_else(|e| panic!("{e}"));
    snap.chords = Arc::from([c1, c2]);

    // Track 1: Audio stem
    let drums_audio = TrackSnapshot::new(
        TrackId::new("trk_Break").unwrap_or_else(|e| panic!("{e}")),
        "Break Stem",
        TrackKind::Audio,
    )
    .unwrap_or_else(|e| panic!("{e}"));

    // Track 2: Keys MIDI track with 2 clips (`clip_intro` 1..5, `clip_verse` 5..13)
    let mut keys = TrackSnapshot::new(
        TrackId::new("trk_keys").unwrap_or_else(|e| panic!("{e}")),
        "Electric Piano",
        TrackKind::Midi,
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let seed_note = CompiledMidiNote::new_authored(
        NoteId::new(1),
        Pitch::from_midi(69).unwrap_or_else(|e| panic!("{e}")), // A4
        Tick::new(0),
        480,
        92,
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let clip_intro = CompiledMidiClip::new(
        ClipId::new("clip_intro").unwrap_or_else(|e| panic!("{e}")),
        "Intro Rhodes",
        1,
        4,
        None,
        ScoreClipMode::Voicing,
        GridResolution::Sixteenth,
        Some(Arc::from("neo-soul-laidback")),
        DEFAULT_PPQ,
        HumanizeSpec::new(10.0, 12.0, 14.0, 0.4, 108).unwrap_or_else(|e| panic!("{e}")),
        vec![seed_note],
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let clip_verse = CompiledMidiClip::new(
        ClipId::new("clip_verse").unwrap_or_else(|e| panic!("{e}")),
        "Verse Voicings",
        5,
        8,
        Some(2),
        ScoreClipMode::Voicing,
        GridResolution::Sixteenth,
        None,
        DEFAULT_PPQ,
        HumanizeSpec::new(8.0, 10.0, 0.0, 0.2, 42).unwrap_or_else(|e| panic!("{e}")),
        Vec::new(),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    keys.clips = Arc::from([Arc::new(clip_intro), Arc::new(clip_verse)]);

    // Track 3: Empty Bass MIDI track (0 clips initially)
    let bass = TrackSnapshot::new(
        TrackId::new("trk_bass").unwrap_or_else(|e| panic!("{e}")),
        "Sub Bass",
        TrackKind::Midi,
    )
    .unwrap_or_else(|e| panic!("{e}"));

    snap.tracks = Arc::from([Arc::new(drums_audio), Arc::new(keys), Arc::new(bass)]);
    snap
}

#[gpui::test]
fn workspace_song_block_ruler_clip_selection_opens_piano_roll_and_tracks_revisions(
    cx: &mut TestAppContext,
) {
    let snap = build_workspace_score_fixture();
    let backend = Arc::new(MockStudioBackend::new(snap.clone()));

    let (view, vcx): (Entity<IsorWorkspace>, &mut VisualTestContext) =
        cx.add_window_view(|window, cx| {
            IsorWorkspace::from_arc(Arc::clone(&backend), snap, window, cx)
        });
    vcx.run_until_parked();

    // 1. Click Verse SongSection in Zone 2 Song-Block Ruler -> toggles LoopRange `[5..13)`.
    let verse_sec = vcx
        .debug_bounds("section-block-sec_verse")
        .unwrap_or_else(|| panic!("missing section-block-sec_verse"));
    vcx.simulate_click(verse_sec.center(), Modifiers::none());
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.loop_range),
        LoopRange::new(5, 13, true).ok()
    );

    // Verify Global Chord Track pills are mounted with expected bar offsets.
    let chord_1 = vcx
        .debug_bounds("chord-pill-1.1")
        .unwrap_or_else(|| panic!("missing chord-pill-1.1"));
    let chord_5 = vcx
        .debug_bounds("chord-pill-5.1")
        .unwrap_or_else(|| panic!("missing chord-pill-5.1"));
    assert!(f32::from(chord_5.origin.x) > f32::from(chord_1.origin.x) + 150.0);

    // 2. Collapse Zone 3 via `Cmd+E`, then click `clip_verse` on Zone 2's MidiClipLane ->
    //    auto-opens Zone 3 on `InspectorTab::PianoRoll` and selects `(trk_keys, clip_verse)`.
    vcx.simulate_keystrokes("cmd-e");
    vcx.run_until_parked();
    assert!(!view.read_with(vcx, |ws, _| ws.is_bottom_drawer_open()));

    let verse_clip_card = vcx
        .debug_bounds("timeline-clip-trk_keys-clip_verse")
        .unwrap_or_else(|| panic!("missing timeline-clip-trk_keys-clip_verse"));
    vcx.simulate_click(verse_clip_card.center(), Modifiers::none());
    vcx.run_until_parked();

    let trk_keys = TrackId::new("trk_keys").unwrap_or_else(|e| panic!("{e}"));
    let clip_intro_id = ClipId::new("clip_intro").unwrap_or_else(|e| panic!("{e}"));
    let clip_verse_id = ClipId::new("clip_verse").unwrap_or_else(|e| panic!("{e}"));

    assert!(view.read_with(vcx, |ws, _| ws.is_bottom_drawer_open()));
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.active_inspector_tab()),
        InspectorTab::PianoRoll
    );
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.selected_track_id().cloned()),
        Some(trk_keys.clone())
    );
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.selected_clip_id().cloned()),
        Some(clip_verse_id.clone())
    );

    // 3. Removing `clip_verse` falls `selected_clip_id` back cleanly to `clip_intro` on SnapshotUpdated,
    //    and `Cmd+Z` Undo restores `clip_verse`!
    backend
        .send_command(ProjectCommand::RemoveMidiClip {
            track_id: trk_keys.clone(),
            clip_id: clip_verse_id.clone(),
        })
        .unwrap_or_else(|e| panic!("{e}"));
    vcx.run_until_parked();

    assert_eq!(
        view.read_with(vcx, |ws, _| ws.selected_clip_id().cloned()),
        Some(clip_intro_id)
    );

    vcx.simulate_keystrokes("cmd-z");
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().tracks[1].clips.len()),
        2
    );
    assert!(
        vcx.debug_bounds("piano-roll-clip-pill-clip_verse")
            .is_some()
    );
}

#[gpui::test]
fn workspace_piano_roll_clip_create_note_edits_and_cmd_z_cmd_shift_z_undo_redo(
    cx: &mut TestAppContext,
) {
    let snap = build_workspace_score_fixture();
    let backend = Arc::new(MockStudioBackend::new(snap.clone()));

    let (view, vcx): (Entity<IsorWorkspace>, &mut VisualTestContext) =
        cx.add_window_view(|window, cx| {
            IsorWorkspace::from_arc(Arc::clone(&backend), snap, window, cx)
        });
    vcx.run_until_parked();

    // 1. Select empty MIDI track (`trk_bass`) and switch Zone 3 to `tab-piano-roll`.
    let trk_bass = TrackId::new("trk_bass").unwrap_or_else(|e| panic!("{e}"));
    view.update(vcx, |ws, cx| {
        ws.select_track(Some(trk_bass.clone()), cx);
    });
    let piano_tab = vcx
        .debug_bounds("tab-piano-roll")
        .unwrap_or_else(|| panic!("missing tab-piano-roll"));
    vcx.simulate_click(piano_tab.center(), Modifiers::none());
    vcx.run_until_parked();

    assert!(vcx.debug_bounds("piano-roll-no-clips").is_some());

    // 2. Click `[+ Clip]` -> creates `clip_1` (`1..5`) via `UpsertMidiClip` and selects it.
    let add_clip_btn = vcx
        .debug_bounds("piano-roll-add-clip-btn")
        .unwrap_or_else(|| panic!("missing piano-roll-add-clip-btn"));
    vcx.simulate_click(add_clip_btn.center(), Modifiers::none());
    vcx.run_until_parked();

    let clip_1 = ClipId::new("clip_1").unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.selected_clip_id().cloned()),
        Some(clip_1.clone())
    );
    assert!(vcx.debug_bounds("timeline-clip-trk_bass-clip_1").is_some());

    // 3. Draw an out-of-scale note (`C#4 = 61`, outside `A Aeolian`) -> snaps into `A Aeolian`!
    let clip_ticks = 4 * TimeSignature::COMMON_4_4.ticks_per_bar(DEFAULT_PPQ);
    let cs4 = Pitch::from_midi(61).unwrap_or_else(|e| panic!("{e}"));
    let draw_pt = view
        .read_with(vcx, |ws, app| {
            ws.piano_roll_state()
                .read(app)
                .grid_cell_point(cs4, Tick::new(0), 240, clip_ticks)
        })
        .unwrap_or_else(|| panic!("expected grid_cell_point for C#4"));
    vcx.simulate_click(draw_pt, Modifiers::none());
    vcx.run_until_parked();

    let drawn_note = backend.snapshot().tracks[2].clips[0].notes[0];
    assert_eq!(drawn_note.id, NoteId::new(1));
    assert!(
        backend
            .snapshot()
            .transport
            .scale
            .contains(drawn_note.pitch),
        "drawn note must snap to A Aeolian under Scale-Lock, got {}",
        drawn_note.pitch
    );
    assert_ne!(drawn_note.pitch, cs4);

    // 4. Move note to `E4` (`64`, Tick `960`), resize right handle, and adjust velocity stalk.
    let note_bounds = view
        .read_with(vcx, |ws, app| {
            ws.piano_roll_state()
                .read(app)
                .rendered_note_bounds(&drawn_note, clip_ticks)
        })
        .unwrap_or_else(|| panic!("expected rendered_note_bounds"));
    let grab_pt = point(
        px(f32::from(note_bounds.origin.x) + 2.0),
        note_bounds.center().y,
    );
    let e4 = Pitch::from_midi(64).unwrap_or_else(|e| panic!("{e}"));
    let move_dest = view
        .read_with(vcx, |ws, app| {
            ws.piano_roll_state()
                .read(app)
                .grid_cell_point(e4, Tick::new(960), 240, clip_ticks)
        })
        .unwrap_or_else(|| panic!("expected destination point"));

    vcx.simulate_mouse_down(grab_pt, MouseButton::Left, Modifiers::none());
    vcx.simulate_mouse_move(move_dest, MouseButton::Left, Modifiers::none());
    vcx.simulate_mouse_up(move_dest, MouseButton::Left, Modifiers::none());
    vcx.run_until_parked();

    let moved_note = backend.snapshot().tracks[2].clips[0].notes[0];
    assert_eq!(moved_note.pitch, e4);
    assert_eq!(moved_note.authored_start_tick, Tick::new(960));

    let resize_grab = view
        .read_with(vcx, |ws, app| {
            ws.piano_roll_state()
                .read(app)
                .rendered_note_resize_point(&moved_note, clip_ticks)
        })
        .unwrap_or_else(|| panic!("expected resize handle point"));
    let resize_target_cell = view
        .read_with(vcx, |ws, app| {
            ws.piano_roll_state().read(app).grid_cell_point(
                e4,
                Tick::new(960 + 960),
                240,
                clip_ticks,
            )
        })
        .unwrap_or_else(|| panic!("expected resize target cell"));
    let resize_release = point(px(f32::from(resize_target_cell.x) - 4.0), resize_grab.y);
    vcx.simulate_mouse_down(resize_grab, MouseButton::Left, Modifiers::none());
    vcx.simulate_mouse_move(resize_release, MouseButton::Left, Modifiers::none());
    vcx.simulate_mouse_up(resize_release, MouseButton::Left, Modifiers::none());
    vcx.run_until_parked();

    let resized_note = backend.snapshot().tracks[2].clips[0].notes[0];
    assert!(resized_note.duration_ticks > 240);

    let vel_pt = view
        .read_with(vcx, |ws, app| {
            ws.piano_roll_state()
                .read(app)
                .velocity_stalk_point(&resized_note, 114, clip_ticks)
        })
        .unwrap_or_else(|| panic!("expected velocity stalk point"));
    vcx.simulate_click(vel_pt, Modifiers::none());
    vcx.run_until_parked();
    let vel_note = backend.snapshot().tracks[2].clips[0].notes[0];
    assert!((i16::from(vel_note.authored_velocity) - 114).abs() <= 4);

    let hum_dec = vcx
        .debug_bounds("piano-roll-humanize-dec")
        .unwrap_or_else(|| panic!("missing piano-roll-humanize-dec"));
    vcx.simulate_click(hum_dec.center(), Modifiers::none());
    vcx.run_until_parked();
    assert!((backend.snapshot().tracks[2].clips[0].humanize.amount - 0.9).abs() < 1e-3);

    // 5. Right-click note to delete (`DeleteMidiNote`), then verify `Cmd+Z` (Undo) & `Cmd+Shift+Z` (Redo)!
    let del_center = view
        .read_with(vcx, |ws, app| {
            ws.piano_roll_state()
                .read(app)
                .rendered_note_bounds(&vel_note, clip_ticks)
                .map(|b| b.center())
        })
        .unwrap_or_else(|| panic!("expected note center"));
    vcx.simulate_mouse_down(del_center, MouseButton::Right, Modifiers::none());
    vcx.simulate_mouse_up(del_center, MouseButton::Right, Modifiers::none());
    vcx.run_until_parked();
    assert!(backend.snapshot().tracks[2].clips[0].notes.is_empty());

    // `Cmd+Z` restores the deleted note on `trk_bass`!
    vcx.simulate_keystrokes("cmd-z");
    vcx.run_until_parked();
    assert_eq!(backend.snapshot().tracks[2].clips[0].notes.len(), 1);
    assert_eq!(backend.snapshot().tracks[2].clips[0].notes[0].pitch, e4);

    // `Cmd+Shift+Z` re-applies note deletion!
    vcx.simulate_keystrokes("cmd-shift-z");
    vcx.run_until_parked();
    assert!(backend.snapshot().tracks[2].clips[0].notes.is_empty());
}
