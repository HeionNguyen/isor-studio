use std::sync::Arc;

use isor_core::{
    BarBeat, ClipId, DEFAULT_PPQ, NoteId, Pitch, PitchClass, Scale, ScaleMode, Tick, TimeSignature,
};
use isor_protocol::{
    ChordEvent, CompiledMidiClip, CompiledMidiNote, GridResolution, HumanizeSpec, ScoreClipMode,
    ScoreDiagnosticKind, ScoreDiagnosticSeverity, ScoreSpan,
};
use isor_score::{
    ScoreCompileContext, compile_score, format_score, rehumanize_clip, validate_clip_scale_lock,
};

const TRK_DRUMS_SCORE: &str = r#"@isor-score v1
groove = "boombap-swing-58"
humanize = { timing_ms = 6.0, velocity_pct = 12.0, seed = 42 }

[clip "verse_groove" bars=5..13 loop_bars=2]
grid res=1/16 {
  kick  (C1):  X... .... ..x. X... | X... .... .x.. X..g
  snare (D1):  .... X... .... X... | .... X..g .... X...
  chh   (F#1): x.g. x.g. x.g. x.g. | x.g. x.g. x.g. x.o.
}
"#;

const TRK_RHODES_SCORE: &str = r#"@isor-score v1
groove = "neo-soul-laidback"
humanize = { timing_ms = 9.0, velocity_pct = 15.0, strum_ms = 18.0, seed = 108 }

[clip "verse_chords" bars=5..13]
# Cú pháp: bar.beat : [nốt hoặc thế bấm] * độ_dài_beats @lực_gõ_cơ_sở
5.1  : [F3 Ab3 C4 Eb4 G4] * 3.5 @78
6.4+ : [E3 Ab3 C4 D4]     * 0.5 @64
7.1  : [C3 G3 Bb3 Eb4]    * 4.0 @74
9.1  : [Db3 F3 Ab3 C4 Eb4]* 4.0 @80
11.1 : [C3 E3 Bb3 Db4]    * 4.0 @76
"#;

fn default_ctx(chords: &[ChordEvent]) -> ScoreCompileContext<'_> {
    ScoreCompileContext {
        bpm: 92.0,
        time_signature: TimeSignature::COMMON_4_4,
        ppq: DEFAULT_PPQ,
        scale: Scale::new(PitchClass::F, ScaleMode::Aeolian, false),
        chords,
        is_percussion: false,
    }
}

#[test]
fn trk_drums_determinism_loop_expansion_and_seed_sensitivity() {
    let mut ctx = default_ctx(&[]);
    ctx.is_percussion = true;

    let run_a = compile_score(TRK_DRUMS_SCORE, &ctx);
    let run_b = compile_score(TRK_DRUMS_SCORE, &ctx);

    assert!(!run_a.has_errors(), "unexpected diagnostics: {:?}", run_a.diagnostics);
    assert!(run_a.diagnostics.is_empty());
    assert_eq!(run_a, run_b, "identical seed must produce 100% identical output");
    assert_eq!(run_a.clips.len(), 1);

    let clip = &run_a.clips[0];
    assert_eq!(clip.id.as_str(), "verse_groove");
    assert_eq!(clip.bar_start, 5);
    assert_eq!(clip.length_bars, 8);
    assert_eq!(clip.loop_bars, Some(2));
    assert_eq!(clip.mode, ScoreClipMode::Grid);
    assert_eq!(clip.grid_resolution, GridResolution::Sixteenth);
    assert_eq!(clip.groove.as_deref(), Some("boombap-swing-58"));
    assert_eq!(clip.humanize.seed, 42);

    // 2-bar pattern: kick=7, snare=5, chh=16 -> 28 hits per 2 bars -> 112 hits across 8 bars.
    assert_eq!(clip.notes.len(), 112);

    // Check open hi-hat ('o') gate (~180% of 240 = 432 ticks, base velocity 98).
    let f_sharp_1 = Pitch::parse("F#1").expect("valid pitch");
    let open_hats: Vec<&CompiledMidiNote> = clip
        .notes
        .iter()
        .filter(|n| n.pitch == f_sharp_1 && n.authored_velocity == 98)
        .collect();
    assert_eq!(open_hats.len(), 4, "one open hat per 2-bar loop across 8 bars");
    for oh in open_hats {
        assert_eq!(oh.duration_ticks, 432);
    }

    // Changing seed alters humanized ticks/velocities while preserving authored coordinates.
    let diff_seed_src = TRK_DRUMS_SCORE.replace("seed = 42", "seed = 9999");
    let run_c = compile_score(&diff_seed_src, &ctx);
    assert!(!run_c.has_errors());
    let clip_c = &run_c.clips[0];
    assert_ne!(
        clip.notes, clip_c.notes,
        "different seed must alter humanized playback stream"
    );

    let mut authored_a: Vec<(NoteId, Pitch, Tick, u64, u8)> = clip
        .notes
        .iter()
        .map(|n| (n.id, n.pitch, n.authored_start_tick, n.duration_ticks, n.authored_velocity))
        .collect();
    authored_a.sort_by_key(|x| x.0);
    let mut authored_c: Vec<(NoteId, Pitch, Tick, u64, u8)> = clip_c
        .notes
        .iter()
        .map(|n| (n.id, n.pitch, n.authored_start_tick, n.duration_ticks, n.authored_velocity))
        .collect();
    authored_c.sort_by_key(|x| x.0);
    assert_eq!(authored_a, authored_c);
}

#[test]
fn trk_rhodes_determinism_offbeat_plus_strum_and_zero_amount_identity() {
    let ctx = default_ctx(&[]);

    let run_a = compile_score(TRK_RHODES_SCORE, &ctx);
    let run_b = compile_score(TRK_RHODES_SCORE, &ctx);
    assert!(!run_a.has_errors(), "unexpected diagnostics: {:?}", run_a.diagnostics);
    assert_eq!(run_a, run_b);
    assert_eq!(run_a.clips.len(), 1);

    let clip = &run_a.clips[0];
    assert_eq!(clip.id.as_str(), "verse_chords");
    assert_eq!(clip.mode, ScoreClipMode::Voicing);
    assert_eq!(clip.groove.as_deref(), Some("neo-soul-laidback"));
    assert_eq!(clip.humanize.strum_ms, 18.0);
    assert_eq!(clip.humanize.seed, 108);
    // 5 + 4 + 4 + 5 + 4 = 22 notes
    assert_eq!(clip.notes.len(), 22);

    // Verify `6.4+` offbeat: bar 6 relative to bar 5 = 1 bar (3840) + 3 beats (2880) + half-beat (480) = 7200 ticks.
    let offbeat_notes: Vec<&CompiledMidiNote> = clip
        .notes
        .iter()
        .filter(|n| n.authored_start_tick == Tick::new(7200))
        .collect();
    assert_eq!(offbeat_notes.len(), 4);
    for n in &offbeat_notes {
        assert_eq!(n.duration_ticks, 480);
        assert_eq!(n.authored_velocity, 64);
    }

    // Verify Strum Roll with zero random timing jitter staggers chord tones monotonically low-to-high.
    let mut pure_strum_clip = clip.clone();
    pure_strum_clip.humanize =
        HumanizeSpec::new(0.0, 0.0, 18.0, 1.0, 108).expect("valid humanize spec");
    let restruck = rehumanize_clip(&pure_strum_clip, ctx.bpm, ctx.time_signature)
        .expect("rehumanize succeeds");
    let mut bar5_chord: Vec<&CompiledMidiNote> = restruck
        .notes
        .iter()
        .filter(|n| n.authored_start_tick == Tick::ZERO)
        .collect();
    bar5_chord.sort_by_key(|n| n.pitch);
    assert_eq!(bar5_chord.len(), 5);
    for pair in bar5_chord.windows(2) {
        assert!(
            pair[1].start_tick > pair[0].start_tick,
            "higher chord tone {:?} should strum strictly after lower chord tone {:?}",
            pair[1],
            pair[0]
        );
    }

    // Verify `humanize.amount == 0.0` yields exact `start_tick == authored_start_tick` and `velocity == authored_velocity`.
    let mut zero_amount_clip = clip.clone();
    zero_amount_clip.humanize =
        HumanizeSpec::new(9.0, 15.0, 18.0, 0.0, 108).expect("valid humanize spec");
    let unhumanized = rehumanize_clip(&zero_amount_clip, ctx.bpm, ctx.time_signature)
        .expect("rehumanize succeeds");
    for n in unhumanized.notes.iter() {
        assert_eq!(n.start_tick, n.authored_start_tick);
        assert_eq!(n.velocity, n.authored_velocity);
    }
}

#[test]
fn chord_symbol_shorthand_and_notes_mode_compile_cleanly() {
    let src = r#"@isor-score v1
groove = "funk-pocket"

[clip "comp_symbols" bars=1..5]
voicing res=1/8 {
  1.1 : Fm9 * 2.0 @84
  1.3 : DbMaj7 * 2.0 @80
  2.1 : Cm7 * 2.0 @78
  2.3 : C7alt * 2.0 @82
  3.1 : Am9 * 4.0 @76
  4.1 : C7b9 * 4.0 @85
}

[clip "lead_line" name="Lead Synth" bars=5..7]
notes res=1/32 {
  bar 5: F4:1.0:1.5@100 G4:2.5:0.5@92 Ab4:3.0:2.0@104
  bar 6: Bb4:1.0:1.0@96 C5:2.0:3.0
}
"#;

    let ctx = default_ctx(&[]);
    let out = compile_score(src, &ctx);
    assert!(!out.has_errors(), "unexpected errors: {:?}", out.diagnostics);
    assert_eq!(out.clips.len(), 2);

    let comp = &out.clips[0];
    assert_eq!(comp.mode, ScoreClipMode::Voicing);
    assert_eq!(comp.grid_resolution, GridResolution::Eighth);
    assert!(!comp.notes.is_empty());
    // Every voiced chord symbol note must sit smoothly within C3..=C5 (MIDI 48..=72).
    for n in comp.notes.iter() {
        assert!(
            (48..=72).contains(&n.pitch.midi()),
            "voiced pitch {} (MIDI {}) outside C3..=C5",
            n.pitch,
            n.pitch.midi()
        );
    }

    let lead = &out.clips[1];
    assert_eq!(lead.id.as_str(), "lead_line");
    assert_eq!(lead.name.as_ref(), "Lead Synth");
    assert_eq!(lead.mode, ScoreClipMode::Notes);
    assert_eq!(lead.grid_resolution, GridResolution::ThirtySecond);
    assert_eq!(lead.notes.len(), 5);
    assert_eq!(lead.notes[4].authored_velocity, 96);
}

#[test]
fn exact_one_indexed_line_column_diagnostics_for_malformed_inputs() {
    let ctx = default_ctx(&[]);

    // 1. Bad header at line 2, column 3.
    let bad_hdr = "# comment\n  @isor-score v2\n";
    let out_hdr = compile_score(bad_hdr, &ctx);
    assert_eq!(out_hdr.diagnostics.len(), 1);
    assert_eq!(out_hdr.diagnostics[0].kind, ScoreDiagnosticKind::UnsupportedHeader);
    assert_eq!(
        out_hdr.diagnostics[0].span,
        ScoreSpan {
            line: 2,
            column: 3,
            length: 14,
        }
    );

    // 2. Invalid pitch, velocity, and step count with exact 1-indexed columns.
    let bad_body = concat!(
        "@isor-score v1\n",
        "groove = \"unknown-swing\"\n",
        "[clip \"c1\" bars=1..3]\n",
        "notes {\n",
        "  bar 1: F4:1.0:1.0@90 H4:2.0:1.0@90 C4:3.0:1.0@200\n",
        "}\n",
        "[clip \"c2\" bars=2..4]\n",
        "grid res=1/8 {\n",
        "  kick (C1): X.. .\n",
        "}\n",
    );
    let out_body = compile_score(bad_body, &ctx);
    assert!(out_body.has_errors());

    // Line 2: `"unknown-swing"` starts at column 10, length 15.
    let groove_err = out_body
        .diagnostics
        .iter()
        .find(|d| d.kind == ScoreDiagnosticKind::InvalidGrooveOrHumanize)
        .expect("expected groove diagnostic");
    assert_eq!(
        groove_err.span,
        ScoreSpan {
            line: 2,
            column: 10,
            length: 15,
        }
    );

    // Line 5: `H4` starts at column 24, length 2.
    let pitch_err = out_body
        .diagnostics
        .iter()
        .find(|d| d.kind == ScoreDiagnosticKind::InvalidPitch)
        .expect("expected invalid pitch diagnostic");
    assert_eq!(
        pitch_err.span,
        ScoreSpan {
            line: 5,
            column: 24,
            length: 2,
        }
    );

    // Line 5: `@200` starts at column 48, length 4.
    let vel_err = out_body
        .diagnostics
        .iter()
        .find(|d| d.kind == ScoreDiagnosticKind::InvalidVelocity)
        .expect("expected invalid velocity diagnostic");
    assert_eq!(
        vel_err.span,
        ScoreSpan {
            line: 5,
            column: 48,
            length: 4,
        }
    );

    // Line 7: `[clip "c2" bars=2..4]` overlaps `c1` (`1..3`) at `2..4` (column 17, length 4).
    let overlap_err = out_body
        .diagnostics
        .iter()
        .find(|d| d.kind == ScoreDiagnosticKind::InvalidSpan && d.message.contains("overlaps"))
        .expect("expected overlapping clip diagnostic");
    assert_eq!(
        overlap_err.span,
        ScoreSpan {
            line: 7,
            column: 17,
            length: 4,
        }
    );
}

#[test]
fn scale_lock_warnings_exempt_passing_notes_active_chords_and_percussion() {
    // Key: F Aeolian (F, G, Ab, Bb, C, Db, Eb) with scale_lock = true.
    // E natural is out-of-scale unless justified by active C7b9 chord or <= 0.5 beat passing duration.
    let chords = vec![
        ChordEvent::new(BarBeat::new(1, 1, 0), "Fm9").expect("valid chord"),
        ChordEvent::new(BarBeat::new(3, 1, 0), "C7b9").expect("valid chord"),
    ];
    let mut ctx = default_ctx(&chords);
    ctx.scale = Scale::new(PitchClass::F, ScaleMode::Aeolian, true);

    let src = concat!(
        "@isor-score v1\n",
        "[clip \"melody\" bars=1..5]\n",
        "notes {\n",
        "  bar 1: F4:1.0:1.0@96 E4:2.0:0.5@88\n", // E4 is 0.5 beat passing note -> EXEMPT
        "  bar 2: E4:1.0:1.5@96\n",               // E4 is 1.5 beats under Fm9 -> WARNING!
        "  bar 3: E4:1.0:2.0@96\n",               // E4 is 2.0 beats under C7b9 -> EXEMPT by Chord Track!
        "}\n",
        "[clip \"perc_grid\" bars=5..7]\n",
        "grid res=1/8 {\n",
        "  bell (E5): o... .... | o... ....\n", // Grid mode (> 0.5 beat 'o' hit) -> EXEMPT!
        "}\n",
    );

    let out = compile_score(src, &ctx);
    assert!(!out.has_errors());
    assert_eq!(out.diagnostics.len(), 1, "expected exactly 1 Scale-Lock warning: {:?}", out.diagnostics);

    let warn = &out.diagnostics[0];
    assert_eq!(warn.severity, ScoreDiagnosticSeverity::Warning);
    assert_eq!(warn.kind, ScoreDiagnosticKind::ScaleLockOutOfKey);
    assert_eq!(warn.clip_id.as_ref().map(ClipId::as_str), Some("melody"));
    assert_eq!(
        warn.span,
        ScoreSpan {
            line: 5,
            column: 10,
            length: 2,
        }
    );
    let e4 = Pitch::parse("E4").expect("valid pitch");
    assert_eq!(warn.suggested_pitch, Some(ctx.scale.snap_nearest(e4)));

    // Percussion tracks are completely exempt even on `Notes` clips.
    let mut perc_ctx = ctx.clone();
    perc_ctx.is_percussion = true;
    let perc_out = compile_score(src, &perc_ctx);
    assert!(perc_out.diagnostics.is_empty());

    // Direct `validate_clip_scale_lock` helper matches compiled clip behavior.
    let clip_warns = validate_clip_scale_lock(
        &out.clips[0],
        ctx.scale,
        &chords,
        ctx.time_signature,
        false,
    );
    assert_eq!(clip_warns.len(), 1);
}

#[test]
fn canonical_formatter_zero_byte_drift_across_all_modes_and_piano_roll_edits() {
    let mut drum_ctx = default_ctx(&[]);
    drum_ctx.is_percussion = true;

    // 1. Drums (`grid` + `loop_bars=2`) round-trip with 0-byte-drift.
    let drums_1 = compile_score(TRK_DRUMS_SCORE, &drum_ctx);
    assert!(!drums_1.has_errors());
    let drums_text_1 = format_score(&drums_1.clips, drum_ctx.time_signature);
    let drums_2 = compile_score(&drums_text_1, &drum_ctx);
    assert!(!drums_2.has_errors());
    let drums_text_2 = format_score(&drums_2.clips, drum_ctx.time_signature);
    assert_eq!(drums_text_1, drums_text_2, "0-byte-drift violated on trk_drums");
    assert_eq!(drums_1.clips, drums_2.clips);

    // 2. Rhodes (`voicing` + `6.4+` + `strum_ms=18.0`) round-trip with 0-byte-drift.
    let rhodes_ctx = default_ctx(&[]);
    let rhodes_1 = compile_score(TRK_RHODES_SCORE, &rhodes_ctx);
    assert!(!rhodes_1.has_errors());
    let rhodes_text_1 = format_score(&rhodes_1.clips, rhodes_ctx.time_signature);
    let rhodes_2 = compile_score(&rhodes_text_1, &rhodes_ctx);
    assert!(!rhodes_2.has_errors());
    let rhodes_text_2 = format_score(&rhodes_2.clips, rhodes_ctx.time_signature);
    assert_eq!(rhodes_text_1, rhodes_text_2, "0-byte-drift violated on trk_rhodes");
    assert_eq!(rhodes_1.clips, rhodes_2.clips);

    // 3. Complex Piano Roll edited clips (custom off-grid ticks, custom velocities inside Grid clip,
    // custom clip names, per-clip groove=none & humanize overrides, empty clips).
    let custom_grid_notes = vec![
        CompiledMidiNote::new_authored(
            NoteId::new(1),
            Pitch::parse("C1").expect("pitch"),
            Tick::ZERO,
            216,
            112,
        )
        .expect("note"),
        CompiledMidiNote::new_authored(
            NoteId::new(2),
            Pitch::parse("D1").expect("pitch"),
            Tick::new(973), // fine off-grid Piano Roll edit!
            311,
            105,
        )
        .expect("note"),
    ];
    let edited_grid_clip = rehumanize_clip(
        &CompiledMidiClip::new(
            ClipId::new("edited_drums").expect("id"),
            Arc::<str>::from("Edited Drums \"A\""),
            1,
            2,
            None,
            ScoreClipMode::Grid,
            GridResolution::Sixteenth,
            Some(Arc::from("mpc-swing-62")),
            DEFAULT_PPQ,
            HumanizeSpec::new(4.5, 8.25, 0.0, 0.65, 77).expect("humanize"),
            custom_grid_notes,
        )
        .expect("clip"),
        rhodes_ctx.bpm,
        rhodes_ctx.time_signature,
    )
    .expect("rehumanize");

    let empty_notes = CompiledMidiClip::empty_notes_clip(
        ClipId::new("empty_sketch").expect("id"),
        "Empty Sketch",
        3,
        4,
    )
    .expect("empty clip");

    let multi = vec![edited_grid_clip, empty_notes];
    let saved_1 = format_score(&multi, rhodes_ctx.time_signature);
    let loaded = compile_score(&saved_1, &rhodes_ctx);
    assert!(!loaded.has_errors(), "errors: {:?}", loaded.diagnostics);
    let saved_2 = format_score(&loaded.clips, rhodes_ctx.time_signature);
    assert_eq!(saved_1, saved_2, "0-byte-drift violated on multi-mode edited clips");
    assert_eq!(multi, loaded.clips);
}

#[test]
fn sharp_pitches_sharp_chord_tensions_and_inline_hash_comments_coexist() {
    let src = r#"@isor-score v1 # header comment
groove = "straight" # groove comment

[clip "sharps" bars=1..3] # clip comment
voicing {
  1.1 : F#m9 * 2.0 @80 # sharp root chord
  1.3 : C7#9 * 2.0 @82 # sharp 9 tension
  2.1 : DbMaj7(#11) * 2.0 @84 # parenthesized #11
  2.3 : [C#-1 F#3 G#4] * 2.0 @90 # sharp pitches including octave -1
}
"#;
    let ctx = default_ctx(&[]);
    let out = compile_score(src, &ctx);
    assert!(!out.has_errors(), "unexpected diagnostics: {:?}", out.diagnostics);
    assert_eq!(out.clips.len(), 1);
    let cs_neg1 = Pitch::parse("C#-1").expect("valid C#-1");
    assert!(out.clips[0].notes.iter().any(|n| n.pitch == cs_neg1));
}
