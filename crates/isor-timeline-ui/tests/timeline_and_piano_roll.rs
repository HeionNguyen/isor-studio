use std::sync::Arc;

use gpui::prelude::*;
use gpui::{
    Context, Entity, Modifiers, MouseButton, Render, SharedString, Subscription, Task,
    TestAppContext, VisualTestContext, Window, div, point, px,
};
use isor_core::{
    BarBeat, ClipId, DEFAULT_PPQ, NoteId, Pitch, PitchClass, Scale, ScaleMode, SectionId, Tick,
    TimeSignature, TrackId,
};
use isor_protocol::{
    BackendEvent, ChordEvent, CompiledMidiClip, CompiledMidiNote, GridResolution, HumanizeSpec,
    LoopRange, MockStudioBackend, ProjectCommand, ScoreClipMode, ScoreDiagnostic,
    ScoreDiagnosticKind, ScoreDiagnosticSeverity, ScoreSpan, SessionViewSnapshot, SongSection,
    StudioBackendHandle, TrackKind, TrackSnapshot,
};
use isor_timeline_ui::{
    ChordTrackStrip, MidiClipLane, PERCUSSION_LOWEST_VISIBLE_MIDI, PianoRoll, PianoRollConfig,
    PianoRollState, SongBlockRuler, TimelineUiError, build_next_empty_clip,
    chord_horizontal_offset_px, chord_pill_selector, clip_horizontal_bounds_px,
    is_pitch_row_in_scale, midi_clip_selector, piano_roll_clip_pill_selector,
    piano_roll_pitch_row_selector, resolve_note_draw_pitch, section_block_selector,
    section_horizontal_bounds_px, toggle_section_loop_range,
};

struct TimelineHarnessView {
    backend: Arc<MockStudioBackend>,
    snapshot: SessionViewSnapshot,
    selected_track_id: Option<TrackId>,
    selected_clip_id: Option<ClipId>,
    pixels_per_bar: f32,
    piano_roll: Entity<PianoRollState>,
    _piano_roll_sub: Subscription,
    _event_task: Task<()>,
}

impl TimelineHarnessView {
    fn new(
        backend: Arc<MockStudioBackend>,
        initial_snapshot: SessionViewSnapshot,
        cx: &mut Context<Self>,
    ) -> Self {
        let piano_roll = cx.new(|_| PianoRollState::default());
        let piano_roll_sub = cx.observe(&piano_roll, |_, _, cx| cx.notify());

        let selected_track_id = initial_snapshot.tracks.first().map(|t| t.id.clone());
        let selected_clip_id = initial_snapshot
            .tracks
            .first()
            .and_then(|t| t.clips.first())
            .map(|c| c.id.clone());

        let rx = backend.subscribe_events();
        let event_task = cx.spawn(async move |weak_this, cx| {
            while let Ok(evt) = rx.recv().await {
                let ok = weak_this.update(cx, |this, cx| {
                    if let BackendEvent::SnapshotUpdated(next) = evt
                        && next.revision_id >= this.snapshot.revision_id
                    {
                        this.snapshot = next;
                        cx.notify();
                    }
                });
                if ok.is_err() {
                    break;
                }
            }
        });

        Self {
            backend,
            snapshot: initial_snapshot,
            selected_track_id,
            selected_clip_id,
            pixels_per_bar: 60.0,
            piano_roll,
            _piano_roll_sub: piano_roll_sub,
            _event_task: event_task,
        }
    }

    fn select_track(&mut self, track_id: TrackId, cx: &mut Context<Self>) {
        self.selected_track_id = Some(track_id.clone());
        let trk = self
            .snapshot
            .tracks
            .iter()
            .find(|t| t.id == track_id)
            .map(Arc::as_ref);
        self.piano_roll.update(cx, |st, cx| {
            st.select_clip(None);
            st.sync_with_track(trk);
            cx.notify();
        });
        self.selected_clip_id = self.piano_roll.read(cx).selected_clip_id().cloned();
        cx.notify();
    }
}

impl Render for TimelineHarnessView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ppb = self.pixels_per_bar;
        let ts = self.snapshot.transport.time_signature;
        let ppq = self.snapshot.transport.ppq;
        let scale = self.snapshot.transport.scale;
        let selected_track = self
            .selected_track_id
            .as_ref()
            .and_then(|tid| self.snapshot.tracks.iter().find(|t| &t.id == tid).cloned());

        let ruler = SongBlockRuler::new("test-ruler", Arc::clone(&self.snapshot.sections), 32, ppb)
            .loop_range(self.snapshot.transport.loop_range)
            .on_loop_change(cx.listener(|this, next_loop: &Option<LoopRange>, _, _| {
                let _ = this
                    .backend
                    .send_command(ProjectCommand::SetLoopRange(*next_loop));
            }));

        let chords = ChordTrackStrip::new(
            "test-chords",
            Arc::clone(&self.snapshot.chords),
            ts,
            ppq,
            32,
            ppb,
        );

        let lanes: Vec<_> = self
            .snapshot
            .tracks
            .iter()
            .map(|trk| {
                let is_trk_sel = self.selected_track_id.as_ref() == Some(&trk.id);
                div()
                    .h(px(52.0))
                    .w_full()
                    .flex()
                    .flex_row()
                    .child(div().w(px(200.0)).h_full())
                    .child(
                        MidiClipLane::new(
                            SharedString::from(format!("lane-{}", trk.id)),
                            Arc::clone(trk),
                            ts,
                            ppq,
                            32,
                            ppb,
                        )
                        .bpm(self.snapshot.transport.bpm)
                        .track_selected(is_trk_sel)
                        .selected_clip_id(self.selected_clip_id.clone())
                        .telemetry(self.backend.telemetry())
                        .on_select_clip(cx.listener(
                            |this, (tid, cid): &(TrackId, ClipId), _, cx| {
                                this.selected_track_id = Some(tid.clone());
                                this.selected_clip_id = Some(cid.clone());
                                this.piano_roll.update(cx, |st, cx| {
                                    st.select_clip(Some(cid.clone()));
                                    cx.notify();
                                });
                                cx.notify();
                            },
                        ))
                        .on_select_track(cx.listener(
                            |this, tid: &TrackId, _, cx| {
                                this.select_track(tid.clone(), cx);
                            },
                        )),
                    )
                    .into_any_element()
            })
            .collect();

        let piano_roll_el = PianoRoll::new(
            "test-piano-roll",
            self.piano_roll.clone(),
            selected_track,
            scale,
            ts,
            ppq,
        )
        .on_select_clip(cx.listener(|this, cid: &ClipId, _, cx| {
            this.selected_clip_id = Some(cid.clone());
            cx.notify();
        }))
        .on_command(cx.listener(|this, cmd: &ProjectCommand, _, _| {
            let _ = this.backend.send_command(cmd.clone());
        }));

        div()
            .w(px(1100.0))
            .h(px(640.0))
            .flex()
            .flex_col()
            .child(ruler)
            .child(chords)
            .children(lanes)
            .child(div().h(px(280.0)).w_full().p(px(8.0)).child(piano_roll_el))
    }
}

fn build_fixture_snapshot() -> SessionViewSnapshot {
    let mut snap = SessionViewSnapshot::default();
    snap.transport.title = Arc::from("Soul Pocket");
    snap.transport.bpm = 96.0;
    snap.transport.time_signature = TimeSignature::COMMON_4_4;
    snap.transport.ppq = DEFAULT_PPQ;
    snap.transport.scale = Scale::new(PitchClass::C, ScaleMode::Ionian, true);
    snap.transport.loop_range = None;

    let sec_intro = SongSection::new(
        SectionId::new("sec_intro").unwrap_or_else(|e| panic!("{e}")),
        "Intro",
        1,
        4,
        "#4ea1ff",
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let sec_verse = SongSection::new(
        SectionId::new("sec_verse").unwrap_or_else(|e| panic!("{e}")),
        "Verse",
        5,
        8,
        "#34d399",
    )
    .unwrap_or_else(|e| panic!("{e}"));
    snap.sections = Arc::from([sec_intro, sec_verse]);

    let c1 = ChordEvent::new(BarBeat::new(1, 1, 0), "Fm9").unwrap_or_else(|e| panic!("{e}"));
    let c2 = ChordEvent::new(BarBeat::new(3, 1, 0), "DbMaj7").unwrap_or_else(|e| panic!("{e}"));
    let c3 = ChordEvent::new(BarBeat::new(5, 3, 0), "Cm7").unwrap_or_else(|e| panic!("{e}"));
    snap.chords = Arc::from([c1, c2, c3]);

    // Track 1: Rhodes with 2 clips (1..5 and 5..13 with loop_bars = 2) + 1 ScaleLock warning diagnostic
    let mut keys = TrackSnapshot::new(
        TrackId::new("trk_keys").unwrap_or_else(|e| panic!("{e}")),
        "Rhodes",
        TrackKind::Midi,
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let note1 = CompiledMidiNote::new_authored(
        NoteId::new(1),
        Pitch::from_midi(60).unwrap_or_else(|e| panic!("{e}")),
        Tick::new(0),
        480,
        96,
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let clip_intro = CompiledMidiClip::new(
        ClipId::new("clip_intro").unwrap_or_else(|e| panic!("{e}")),
        "Intro Chords",
        1,
        4,
        None,
        ScoreClipMode::Voicing,
        GridResolution::Sixteenth,
        Some(Arc::from("neo-soul-laidback")),
        DEFAULT_PPQ,
        HumanizeSpec::new(12.0, 15.0, 10.0, 0.5, 108).unwrap_or_else(|e| panic!("{e}")),
        vec![note1],
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let clip_verse = CompiledMidiClip::new(
        ClipId::new("clip_verse").unwrap_or_else(|e| panic!("{e}")),
        "Verse Loop",
        5,
        8,
        Some(2),
        ScoreClipMode::Notes,
        GridResolution::Sixteenth,
        Some(Arc::from("boombap-swing-58")),
        DEFAULT_PPQ,
        HumanizeSpec::new(10.0, 10.0, 0.0, 0.0, 42).unwrap_or_else(|e| panic!("{e}")),
        Vec::new(),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    keys.clips = Arc::from([Arc::new(clip_intro), Arc::new(clip_verse)]);
    let warn_diag = ScoreDiagnostic::new(
        ScoreDiagnosticSeverity::Warning,
        ScoreDiagnosticKind::ScaleLockOutOfKey,
        ScoreSpan::new(4, 5, 3).unwrap_or_else(|e| panic!("{e}")),
        Some(ClipId::new("clip_intro").unwrap_or_else(|e| panic!("{e}"))),
        "Pitch F#4 is outside C Ionian",
        Some(Pitch::from_midi(65).unwrap_or_else(|e| panic!("{e}"))),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    keys.score_diagnostics = Arc::from([warn_diag]);

    // Track 2: Empty MIDI lead track (0 clips initially)
    let lead = TrackSnapshot::new(
        TrackId::new("trk_lead").unwrap_or_else(|e| panic!("{e}")),
        "Synth Lead",
        TrackKind::Midi,
    )
    .unwrap_or_else(|e| panic!("{e}"));

    // Track 3: Percussion drum track (register_hint = "percussion", Grid clip)
    let mut drums = TrackSnapshot::new(
        TrackId::new("trk_drums").unwrap_or_else(|e| panic!("{e}")),
        "Drums",
        TrackKind::Midi,
    )
    .unwrap_or_else(|e| panic!("{e}"));
    drums.register_hint = Some(Arc::from("percussion"));
    let drum_clip = CompiledMidiClip::new(
        ClipId::new("clip_drums").unwrap_or_else(|e| panic!("{e}")),
        "Main Beat",
        1,
        2,
        Some(1),
        ScoreClipMode::Grid,
        GridResolution::Sixteenth,
        None,
        DEFAULT_PPQ,
        HumanizeSpec::new(0.0, 0.0, 0.0, 0.0, 7).unwrap_or_else(|e| panic!("{e}")),
        Vec::new(),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    drums.clips = Arc::from([Arc::new(drum_clip)]);

    snap.tracks = Arc::from([Arc::new(keys), Arc::new(lead), Arc::new(drums)]);
    snap
}

#[test]
fn timeline_math_and_piano_roll_config_invariants() {
    assert!(PianoRollConfig::new(GridResolution::Sixteenth, 60, 12, 120.0).is_ok());
    assert!(matches!(
        PianoRollConfig::new(GridResolution::Sixteenth, 60, 4, 120.0),
        Err(TimelineUiError::OutOfRange {
            field: "visible_pitch_rows",
            ..
        })
    ));
    assert!(matches!(
        PianoRollConfig::new(GridResolution::Sixteenth, 120, 12, 120.0),
        Err(TimelineUiError::OutOfRange {
            field: "lowest_visible_midi",
            ..
        })
    ));
    assert!(matches!(
        PianoRollConfig::new(GridResolution::Sixteenth, 60, 12, f32::NAN),
        Err(TimelineUiError::NonFinite {
            field: "pixels_per_bar",
            ..
        })
    ));

    let snap = build_fixture_snapshot();
    let ppb = 60.0_f32;

    // Song-Block Ruler bounds & loop toggle
    let (intro_x, intro_w) = section_horizontal_bounds_px(&snap.sections[0], ppb);
    let (verse_x, verse_w) = section_horizontal_bounds_px(&snap.sections[1], ppb);
    assert_eq!((intro_x, intro_w), (0.0, 240.0));
    assert_eq!((verse_x, verse_w), (240.0, 480.0));

    let loop_on = toggle_section_loop_range(None, &snap.sections[1]);
    assert_eq!(loop_on, LoopRange::new(5, 13, true).ok());
    let loop_off = toggle_section_loop_range(loop_on, &snap.sections[1]);
    assert_eq!(loop_off, LoopRange::new(5, 13, false).ok());
    let loop_re_on = toggle_section_loop_range(loop_off, &snap.sections[1]);
    assert_eq!(loop_re_on, LoopRange::new(5, 13, true).ok());

    // Global Chord Track horizontal math: (bar - 1 + (beat - 1) / numerator) * pixels_per_bar
    let ts = TimeSignature::COMMON_4_4;
    assert_eq!(
        chord_horizontal_offset_px(&snap.chords[0], ts, DEFAULT_PPQ, ppb),
        0.0
    );
    assert_eq!(
        chord_horizontal_offset_px(&snap.chords[1], ts, DEFAULT_PPQ, ppb),
        120.0
    );
    assert_eq!(
        chord_horizontal_offset_px(&snap.chords[2], ts, DEFAULT_PPQ, ppb),
        270.0
    );

    // MIDI clip bounds & next empty clip builder
    let (c0_x, c0_w) = clip_horizontal_bounds_px(&snap.tracks[0].clips[0], ppb);
    let (c1_x, c1_w) = clip_horizontal_bounds_px(&snap.tracks[0].clips[1], ppb);
    assert_eq!((c0_x, c0_w), (0.0, 240.0));
    assert_eq!((c1_x, c1_w), (240.0, 480.0));

    let next_on_keys = build_next_empty_clip(&snap.tracks[0], DEFAULT_PPQ, GridResolution::Eighth)
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(next_on_keys.bar_start, 13);
    assert_eq!(next_on_keys.length_bars, 4);
    assert_eq!(next_on_keys.mode, ScoreClipMode::Notes);

    let next_on_empty =
        build_next_empty_clip(&snap.tracks[1], DEFAULT_PPQ, GridResolution::Sixteenth)
            .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(next_on_empty.bar_start, 1);
    assert_eq!(next_on_empty.length_bars, 4);

    // Scale-Lock pitch snapping vs percussion / Grid exemption
    let c_maj = Scale::new(PitchClass::C, ScaleMode::Ionian, true);
    let fs4 = Pitch::from_midi(66).unwrap_or_else(|e| panic!("{e}"));
    let snapped = resolve_note_draw_pitch(fs4, c_maj, false, ScoreClipMode::Notes);
    assert!(c_maj.contains(snapped));
    assert_ne!(snapped, fs4);

    assert_eq!(
        resolve_note_draw_pitch(fs4, c_maj, true, ScoreClipMode::Notes),
        fs4
    );
    assert_eq!(
        resolve_note_draw_pitch(fs4, c_maj, false, ScoreClipMode::Grid),
        fs4
    );
    assert!(!is_pitch_row_in_scale(
        fs4,
        c_maj,
        true,
        ScoreClipMode::Notes
    ));
    assert!(!is_pitch_row_in_scale(
        fs4,
        c_maj,
        false,
        ScoreClipMode::Grid
    ));
}

#[gpui::test]
fn song_block_ruler_chord_track_and_midi_clip_selection(cx: &mut TestAppContext) {
    let snap = build_fixture_snapshot();
    let backend = Arc::new(MockStudioBackend::new(snap.clone()));

    let (view, vcx): (Entity<TimelineHarnessView>, &mut VisualTestContext) =
        cx.add_window_view(|_window, cx| TimelineHarnessView::new(Arc::clone(&backend), snap, cx));
    vcx.run_until_parked();

    // 1. Verify Song-Block Ruler proportional layout and LoopRange toggle on click.
    assert_eq!(
        section_block_selector(&SectionId::new("sec_intro").unwrap()),
        "section-block-sec_intro"
    );
    assert_eq!(
        section_block_selector(&SectionId::new("sec_verse").unwrap()),
        "section-block-sec_verse"
    );
    let intro_bounds = vcx
        .debug_bounds("section-block-sec_intro")
        .unwrap_or_else(|| panic!("missing section-block-sec_intro"));
    let verse_bounds = vcx
        .debug_bounds("section-block-sec_verse")
        .unwrap_or_else(|| panic!("missing section-block-sec_verse"));
    assert!(
        (f32::from(verse_bounds.origin.x) - f32::from(intro_bounds.origin.x) - 240.0).abs() < 1.0
    );

    vcx.simulate_click(verse_bounds.center(), Modifiers::none());
    vcx.run_until_parked();
    assert_eq!(
        backend.snapshot().transport.loop_range,
        LoopRange::new(5, 13, true).ok()
    );

    vcx.simulate_click(verse_bounds.center(), Modifiers::none());
    vcx.run_until_parked();
    assert_eq!(
        backend.snapshot().transport.loop_range,
        LoopRange::new(5, 13, false).ok()
    );

    // 2. Verify Global Chord Track horizontal offsets match `(bar - 1 + (beat - 1) / 4) * 60.0`.
    assert_eq!(chord_pill_selector(BarBeat::new(1, 1, 0)), "chord-pill-1.1");
    assert_eq!(chord_pill_selector(BarBeat::new(3, 1, 0)), "chord-pill-3.1");
    assert_eq!(chord_pill_selector(BarBeat::new(5, 3, 0)), "chord-pill-5.3");
    let c1_bounds = vcx
        .debug_bounds("chord-pill-1.1")
        .unwrap_or_else(|| panic!("missing chord 1.1"));
    let c2_bounds = vcx
        .debug_bounds("chord-pill-3.1")
        .unwrap_or_else(|| panic!("missing chord 3.1"));
    let c3_bounds = vcx
        .debug_bounds("chord-pill-5.3")
        .unwrap_or_else(|| panic!("missing chord 5.3"));
    assert!((f32::from(c2_bounds.origin.x) - f32::from(c1_bounds.origin.x) - 120.0).abs() < 1.0);
    assert!((f32::from(c3_bounds.origin.x) - f32::from(c1_bounds.origin.x) - 270.0).abs() < 1.0);

    // 3. Verify MIDI Clip Arrangement Lane layout & click-to-select clip into Piano Roll.
    let trk_keys = TrackId::new("trk_keys").unwrap();
    let clip_verse_id = ClipId::new("clip_verse").unwrap();
    assert_eq!(
        midi_clip_selector(&trk_keys, &clip_verse_id),
        "timeline-clip-trk_keys-clip_verse"
    );
    let verse_clip_bounds = vcx
        .debug_bounds("timeline-clip-trk_keys-clip_verse")
        .unwrap_or_else(|| panic!("missing timeline-clip-trk_keys-clip_verse"));

    vcx.simulate_click(verse_clip_bounds.center(), Modifiers::none());
    vcx.run_until_parked();

    let active_clip = view.read_with(vcx, |v, app| {
        v.piano_roll.read(app).selected_clip_id().cloned()
    });
    assert_eq!(active_clip, Some(clip_verse_id));
    assert!(vcx.debug_bounds("piano-roll-diagnostics-badge").is_some());
}

#[gpui::test]
fn piano_roll_add_clip_scale_lock_draw_and_percussion_exemption(cx: &mut TestAppContext) {
    let snap = build_fixture_snapshot();
    let backend = Arc::new(MockStudioBackend::new(snap.clone()));

    let (view, vcx): (Entity<TimelineHarnessView>, &mut VisualTestContext) =
        cx.add_window_view(|_window, cx| TimelineHarnessView::new(Arc::clone(&backend), snap, cx));
    vcx.run_until_parked();

    // 1. Switch to empty MIDI track (`trk_lead` has 0 clips) and click `[+ Clip]`.
    let trk_lead = TrackId::new("trk_lead").unwrap();
    view.update(vcx, |v, cx| v.select_track(trk_lead.clone(), cx));
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("piano-roll-no-clips").is_some());

    let add_clip_bounds = vcx
        .debug_bounds("piano-roll-add-clip-btn")
        .unwrap_or_else(|| panic!("missing [+ Clip] button"));
    vcx.simulate_click(add_clip_bounds.center(), Modifiers::none());
    vcx.run_until_parked();

    let created_clip_id = ClipId::new("clip_1").unwrap();
    let lead_track = backend
        .snapshot()
        .tracks
        .iter()
        .find(|t| t.id == trk_lead)
        .cloned()
        .unwrap();
    assert_eq!(lead_track.clips.len(), 1);
    assert_eq!(lead_track.clips[0].id, created_clip_id);
    assert_eq!(lead_track.clips[0].bar_start, 1);
    assert_eq!(lead_track.clips[0].length_bars, 4);
    assert_eq!(
        piano_roll_clip_pill_selector(&created_clip_id),
        "piano-roll-clip-pill-clip_1"
    );
    assert!(vcx.debug_bounds("piano-roll-clip-pill-clip_1").is_some());

    // 2. Select `1/8` grid resolution (`480` ticks at `960 PPQ`), then click out-of-scale `F#4` (`66`).
    let grid_eighth = vcx
        .debug_bounds("piano-roll-grid-1-8")
        .unwrap_or_else(|| panic!("missing 1/8 grid button"));
    vcx.simulate_click(grid_eighth.center(), Modifiers::none());
    vcx.run_until_parked();

    let clip_ticks = lead_track.clips[0].clip_duration_ticks(TimeSignature::COMMON_4_4);
    let fs4 = Pitch::from_midi(66).unwrap();
    let draw_pt = view
        .read_with(vcx, |v, app| {
            v.piano_roll
                .read(app)
                .grid_cell_point(fs4, Tick::new(0), 480, clip_ticks)
        })
        .unwrap_or_else(|| panic!("expected valid grid_cell_point for F#4"));
    assert_eq!(piano_roll_pitch_row_selector(66), "piano-roll-pitch-row-66");
    assert!(vcx.debug_bounds("piano-roll-pitch-row-66").is_some());

    vcx.simulate_click(draw_pt, Modifiers::none());
    vcx.run_until_parked();

    let updated_lead = backend
        .snapshot()
        .tracks
        .iter()
        .find(|t| t.id == trk_lead)
        .cloned()
        .unwrap();
    assert_eq!(updated_lead.clips[0].notes.len(), 1);
    let drawn = updated_lead.clips[0].notes[0];
    assert_eq!(drawn.authored_start_tick, Tick::new(0));
    assert_eq!(drawn.duration_ticks, 480);
    assert!(
        backend.snapshot().transport.scale.contains(drawn.pitch),
        "drawn note on F#4 must snap into C Ionian under Scale-Lock, got {}",
        drawn.pitch
    );
    assert_ne!(drawn.pitch, fs4);

    // 3. Switch to percussion track (`trk_drums`, `Grid` mode) -> `F#2` (`42`, Closed Hat) must NOT snap!
    let trk_drums = TrackId::new("trk_drums").unwrap();
    view.update(vcx, |v, cx| v.select_track(trk_drums.clone(), cx));
    vcx.run_until_parked();

    assert_eq!(
        view.read_with(vcx, |v, app| v.piano_roll.read(app).lowest_visible_midi()),
        PERCUSSION_LOWEST_VISIBLE_MIDI
    );

    let drum_ticks = backend
        .snapshot()
        .tracks
        .iter()
        .find(|t| t.id == trk_drums)
        .unwrap()
        .clips[0]
        .clip_duration_ticks(TimeSignature::COMMON_4_4);
    let closed_hat = Pitch::from_midi(42).unwrap();
    let drum_pt = view
        .read_with(vcx, |v, app| {
            v.piano_roll
                .read(app)
                .grid_cell_point(closed_hat, Tick::new(480), 480, drum_ticks)
        })
        .unwrap_or_else(|| panic!("expected Closed Hat (42) grid point"));

    vcx.simulate_click(drum_pt, Modifiers::none());
    vcx.run_until_parked();

    let updated_drums = backend
        .snapshot()
        .tracks
        .iter()
        .find(|t| t.id == trk_drums)
        .cloned()
        .unwrap();
    assert_eq!(updated_drums.clips[0].notes.len(), 1);
    assert_eq!(
        updated_drums.clips[0].notes[0].pitch, closed_hat,
        "percussion/Grid clip must preserve chromatic pad pitch 42 without Scale-Lock snapping"
    );
}

#[gpui::test]
fn piano_roll_move_resize_velocity_humanize_delete_and_undo_redo(cx: &mut TestAppContext) {
    let snap = build_fixture_snapshot();
    let backend = Arc::new(MockStudioBackend::new(snap.clone()));

    let (view, vcx): (Entity<TimelineHarnessView>, &mut VisualTestContext) =
        cx.add_window_view(|_window, cx| TimelineHarnessView::new(Arc::clone(&backend), snap, cx));
    vcx.run_until_parked();

    let trk_keys = TrackId::new("trk_keys").unwrap();
    let clip_intro_id = ClipId::new("clip_intro").unwrap();
    let clip_ticks = 4 * TimeSignature::COMMON_4_4.ticks_per_bar(DEFAULT_PPQ);

    // Initial note 1 is at C4 (60), authored_start_tick = 0, duration = 480, authored_velocity = 96.
    let initial_note = backend.snapshot().tracks[0].clips[0].notes[0];
    assert_eq!(initial_note.pitch, Pitch::from_midi(60).unwrap());
    assert_eq!(initial_note.authored_start_tick, Tick::new(0));
    assert_eq!(initial_note.duration_ticks, 480);

    // 1. Move note by dragging body from (C4, Tick 0) -> (E4 = 64, Tick 960).
    let note_rect = view
        .read_with(vcx, |v, app| {
            v.piano_roll
                .read(app)
                .rendered_note_bounds(&initial_note, clip_ticks)
        })
        .unwrap_or_else(|| panic!("expected rendered note bounds"));
    let grab_pt = point(
        px(f32::from(note_rect.origin.x) + 2.0),
        note_rect.center().y,
    );
    let e4 = Pitch::from_midi(64).unwrap();
    let dest_pt = view
        .read_with(vcx, |v, app| {
            v.piano_roll
                .read(app)
                .grid_cell_point(e4, Tick::new(960), 240, clip_ticks)
        })
        .unwrap_or_else(|| panic!("expected destination point"));

    vcx.simulate_mouse_down(grab_pt, MouseButton::Left, Modifiers::none());
    vcx.simulate_mouse_move(dest_pt, MouseButton::Left, Modifiers::none());
    vcx.simulate_mouse_up(dest_pt, MouseButton::Left, Modifiers::none());
    vcx.run_until_parked();

    let moved_note = backend.snapshot().tracks[0].clips[0].notes[0];
    assert_eq!(moved_note.pitch, e4);
    assert_eq!(moved_note.authored_start_tick, Tick::new(960));

    // 2. Resize note by dragging right handle to extend duration to 960 ticks (1 full beat).
    let resize_grab = view
        .read_with(vcx, |v, app| {
            v.piano_roll
                .read(app)
                .rendered_note_resize_point(&moved_note, clip_ticks)
        })
        .unwrap_or_else(|| panic!("expected resize handle point"));
    let resize_end_cell = view
        .read_with(vcx, |v, app| {
            v.piano_roll
                .read(app)
                .grid_cell_point(e4, Tick::new(960 + 960), 240, clip_ticks)
        })
        .unwrap_or_else(|| panic!("expected resize destination"));
    let resize_release = point(px(f32::from(resize_end_cell.x) - 4.0), resize_grab.y);

    vcx.simulate_mouse_down(resize_grab, MouseButton::Left, Modifiers::none());
    vcx.simulate_mouse_move(resize_release, MouseButton::Left, Modifiers::none());
    vcx.simulate_mouse_up(resize_release, MouseButton::Left, Modifiers::none());
    vcx.run_until_parked();

    let resized_note = backend.snapshot().tracks[0].clips[0].notes[0];
    assert!(
        resized_note.duration_ticks > 480,
        "expected resized duration_ticks > 480, got {}",
        resized_note.duration_ticks
    );

    // 3. Edit Velocity stalk via click/drag in Velocity Lane (`1..=127`).
    let target_vel_pt = view
        .read_with(vcx, |v, app| {
            v.piano_roll
                .read(app)
                .velocity_stalk_point(&resized_note, 118, clip_ticks)
        })
        .unwrap_or_else(|| panic!("expected velocity stalk point"));
    vcx.simulate_click(target_vel_pt, Modifiers::none());
    vcx.run_until_parked();

    let vel_updated_note = backend.snapshot().tracks[0].clips[0].notes[0];
    assert!(
        (i16::from(vel_updated_note.authored_velocity) - 118).abs() <= 3,
        "expected authored_velocity near 118, got {}",
        vel_updated_note.authored_velocity
    );

    // 4. Groove / Humanize % slider & step button updates `SetClipGrooveHumanize`.
    let slider_bounds = vcx
        .debug_bounds("piano-roll-humanize-slider")
        .unwrap_or_else(|| panic!("missing humanize slider"));
    let zero_hum_pt = point(
        px(f32::from(slider_bounds.origin.x) + 1.0),
        slider_bounds.center().y,
    );
    vcx.simulate_click(zero_hum_pt, Modifiers::none());
    vcx.run_until_parked();

    let zero_hum_clip = &backend.snapshot().tracks[0].clips[0];
    assert_eq!(zero_hum_clip.id, clip_intro_id);
    assert!(zero_hum_clip.humanize.amount.abs() < 1e-4);
    assert_eq!(
        zero_hum_clip.notes[0].start_tick, zero_hum_clip.notes[0].authored_start_tick,
        "0% humanize must align compiled start_tick with authored_start_tick"
    );

    let inc_bounds = vcx
        .debug_bounds("piano-roll-humanize-inc")
        .unwrap_or_else(|| panic!("missing humanize + button"));
    vcx.simulate_click(inc_bounds.center(), Modifiers::none());
    vcx.run_until_parked();
    assert!((backend.snapshot().tracks[0].clips[0].humanize.amount - 0.1).abs() < 1e-3);

    // 5. Delete note via secondary (right) mouse click on note rect, then Undo & Redo!
    let note_before_del = backend.snapshot().tracks[0].clips[0].notes[0];
    let del_pt = view
        .read_with(vcx, |v, app| {
            v.piano_roll
                .read(app)
                .rendered_note_bounds(&note_before_del, clip_ticks)
                .map(|b| b.center())
        })
        .unwrap_or_else(|| panic!("expected note center for right-click delete"));

    vcx.simulate_mouse_down(del_pt, MouseButton::Right, Modifiers::none());
    vcx.simulate_mouse_up(del_pt, MouseButton::Right, Modifiers::none());
    vcx.run_until_parked();
    assert!(
        backend.snapshot().tracks[0].clips[0].notes.is_empty(),
        "right-clicking note must dispatch DeleteMidiNote"
    );

    // Undo restores the deleted note; Redo deletes it again!
    backend
        .send_command(ProjectCommand::Undo)
        .unwrap_or_else(|e| panic!("{e}"));
    vcx.run_until_parked();
    assert_eq!(backend.snapshot().tracks[0].clips[0].notes.len(), 1);
    assert_eq!(
        backend
            .snapshot()
            .tracks
            .iter()
            .find(|t| t.id == trk_keys)
            .unwrap()
            .clips[0]
            .notes[0]
            .id,
        NoteId::new(1)
    );

    backend
        .send_command(ProjectCommand::Redo)
        .unwrap_or_else(|e| panic!("{e}"));
    vcx.run_until_parked();
    assert!(backend.snapshot().tracks[0].clips[0].notes.is_empty());
}
