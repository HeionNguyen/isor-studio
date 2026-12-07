//! Control-plane `AudioEngine`, `EngineBridge`, `GraphCompiler`, mixer DSP, and `isor-rt-gc` tests.

use std::sync::Arc;
use std::time::{Duration, Instant};
use isor_core::{ClipId, DEFAULT_PPQ, NoteId, Pitch, SamplePos, Tick, TimeSignature, TrackId};
use isor_engine::{AudioEngine, EngineConfig, GraphCompiler, OfflineBounce};
use isor_protocol::{
    AbSlot, CompiledMidiClip, CompiledMidiNote, EngineBridge, GridResolution, HumanizeSpec,
    LiveMidiMessage, LiveMidiSource, LoopRange, MasterBusSnapshot, MidiChannel, ProtocolError,
    RealtimeTelemetryReader, ScoreClipMode, SessionViewSnapshot, TrackKind, TrackSnapshot,
};

#[allow(clippy::too_many_arguments)]
fn make_midi_track(
    id: &str,
    pitch: u8,
    gain_db: f32,
    pan: f32,
    mute: bool,
    solo: bool,
    loop_bars: Option<u32>,
    length_bars: u32,
) -> Arc<TrackSnapshot> {
    let track_id = TrackId::new(id).expect("valid track id");
    let clip_id = ClipId::new(format!("clip_{id}")).expect("valid clip id");
    let note = CompiledMidiNote::new_authored(
        NoteId::FIRST,
        Pitch::from_midi(pitch).expect("valid pitch"),
        Tick::ZERO,
        480, // eighth note inside bar 1
        100,
    )
    .expect("valid note");

    let clip = CompiledMidiClip::new(
        clip_id,
        "Pattern",
        1,
        length_bars,
        loop_bars,
        ScoreClipMode::Notes,
        GridResolution::Sixteenth,
        None,
        DEFAULT_PPQ,
        HumanizeSpec::default(),
        vec![note],
    )
    .expect("valid clip");

    let mut track = TrackSnapshot::new(track_id, id, TrackKind::Midi).expect("valid track");
    track.gain_db = gain_db;
    track.pan = pan;
    track.mute = mute;
    track.solo = solo;
    track.clips = Arc::from([Arc::new(clip)]);
    Arc::new(track)
}

#[test]
fn compiler_expands_loop_bars_without_duplicating_already_expanded_clips() {
    let sr = 48_000;
    let mut snap = SessionViewSnapshot::default();
    snap.transport.bpm = 240.0; // 1 bar = 48,000 samples
    snap.tracks = Arc::from([make_midi_track(
        "trk_drums",
        60,
        0.0,
        0.0,
        false,
        false,
        Some(1),
        4,
    )]);

    let graph = GraphCompiler::compile(&snap, sr).expect("compile looped clip");
    // 1 prototype note repeated across 4 bars -> 4 spans & 8 NoteOn/NoteOff events.
    assert_eq!(graph.tracks[0].spans.len(), 4);
    assert_eq!(graph.tracks[0].events.len(), 8);
    assert_eq!(graph.tracks[0].spans[0].start_sample, 0);
    assert_eq!(graph.tracks[0].spans[1].start_sample, 48_000);
    assert_eq!(graph.tracks[0].spans[2].start_sample, 96_000);
    assert_eq!(graph.tracks[0].spans[3].start_sample, 144_000);

    // Verify bar 3 (`96_000..96_512`) actually produces audio energy in OfflineBounce.
    let mut playing = snap;
    playing.transport.is_playing = true;
    let mut bounce = OfflineBounce::from_snapshots(&playing, None, AbSlot::OriginalA, sr)
        .expect("offline bounce");
    let _ = bounce.send_rt_command(isor_engine::RtCommand::UpdateTransport {
        is_playing: true,
        seek: Some(96_000),
        loop_samples: None,
        epoch: 1,
    });
    let mut buf = vec![0.0_f32; 512 * 2];
    bounce.process_interleaved(&mut buf, 2);
    assert!(
        bounce.telemetry().master_meter().peak_l > 0.01,
        "looped repetition in bar 3 must render non-zero audio"
    );
}

#[test]
fn mixer_mute_solo_pan_and_master_ceiling_invariants() {
    let sr = 48_000;

    // 1. Soloing track 2 must silence unmuted track 1 (hard-left) so output is hard-right only.
    let snap = SessionViewSnapshot {
        master: MasterBusSnapshot::new(6.0, -6.0).expect("valid master"),
        tracks: Arc::from([
            make_midi_track("trk_left", 60, 0.0, -1.0, false, false, None, 1),
            make_midi_track("trk_right", 67, 6.0, 1.0, false, true, None, 1),
        ]),
        ..SessionViewSnapshot::default()
    };

    let rendered = OfflineBounce::render_snapshot_stereo(&snap, sr, 512).expect("render stereo");
    let mut max_l = 0.0_f32;
    let mut max_r = 0.0_f32;
    for &[l, r] in rendered.as_chunks::<2>().0 {
        max_l = max_l.max(l.abs());
        max_r = max_r.max(r.abs());
    }
    assert_eq!(max_l, 0.0, "non-soloed track must be silenced when another track has solo=true");
    assert!(max_r > 0.01, "soloed track must sound on right channel");

    let ceiling_linear = 10.0_f32.powf(-6.0 / 20.0);
    assert!(
        max_r <= ceiling_linear + 1e-5,
        "master limiter ceiling (-6 dBTP = {ceiling_linear}) must clamp peaks, got {max_r}"
    );

    // 2. Center pan (`0.0`) on a mono-centered source produces identical L/R amplitude.
    let mut mono_inst = isor_protocol::RackInstrumentSpec::core(isor_protocol::CoreInstrumentKind::Keys);
    mono_inst.params.insert("stereo_width".to_owned(), 0.0);
    let mono_rack = isor_protocol::CoreRackSpec::new(mono_inst, Vec::new(), Vec::new())
        .expect("valid mono rack");
    let mut center_track =
        (*make_midi_track("trk_center", 60, 0.0, 0.0, false, false, None, 1)).clone();
    center_track.rack = Some(Arc::new(mono_rack));
    let center_snap = SessionViewSnapshot {
        tracks: Arc::from([Arc::new(center_track)]),
        ..SessionViewSnapshot::default()
    };
    let center_out =
        OfflineBounce::render_snapshot_stereo(&center_snap, sr, 256).expect("render center");
    for &[l, r] in center_out.as_chunks::<2>().0 {
        assert!((l - r).abs() < 1e-6);
    }

    // 3. Muted track produces silence.
    let muted_snap = SessionViewSnapshot {
        tracks: Arc::from([make_midi_track(
            "trk_muted",
            60,
            0.0,
            0.0,
            true,
            false,
            None,
            1,
        )]),
        ..SessionViewSnapshot::default()
    };
    let muted_out =
        OfflineBounce::render_snapshot_stereo(&muted_snap, sr, 256).expect("render muted");
    assert!(muted_out.iter().all(|&s| s == 0.0));
}

#[test]
fn audio_engine_headless_bridge_midi_telemetry_and_gc_reclamation() {
    let engine = AudioEngine::start_headless(48_000).expect("start headless AudioEngine");
    assert!(engine.host_mode().is_headless());
    assert_eq!(engine.sample_rate(), 48_000);

    let telemetry = engine.telemetry();
    assert_eq!(telemetry.sample_rate(), 48_000);
    assert_eq!(telemetry.midi_in_event_count(), 0);
    assert!(!telemetry.midi_in_active());

    let base_snap = SessionViewSnapshot {
        tracks: Arc::from([make_midi_track(
            "trk_keys",
            60,
            0.0,
            0.0,
            false,
            false,
            None,
            2,
        )]),
        ..SessionViewSnapshot::default()
    };
    let mut preview_snap = base_snap.clone();
    preview_snap.tracks = Arc::from([make_midi_track(
        "trk_keys",
        72,
        0.0,
        0.0,
        false,
        false,
        None,
        2,
    )]);

    // Push multiple graph swaps and verify `isor-rt-gc` reclaims retired graphs off-RT.
    engine
        .sync_session_graphs(&base_snap, Some(&preview_snap), AbSlot::OriginalA)
        .expect("initial sync");
    for _ in 0..4 {
        std::thread::sleep(Duration::from_millis(8));
        engine
            .sync_session_graphs(&base_snap, Some(&preview_snap), AbSlot::PreviewB)
            .expect("swap sync");
    }

    let deadline = Instant::now() + Duration::from_millis(500);
    while engine.reclaimed_graph_count() < 2 && Instant::now() < deadline {
        engine.wake_gc();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        engine.reclaimed_graph_count() >= 2,
        "isor-rt-gc must reclaim retired CompiledGraphs off-RT, got {}",
        engine.reclaimed_graph_count()
    );

    // Transport & A/B slot bridge methods.
    let mut transport = base_snap.transport.clone();
    transport.bpm = 132.0;
    transport.time_signature = TimeSignature::new(3, 4).expect("3/4");
    transport.loop_range = Some(LoopRange::new(1, 3, true).expect("loop 1..3"));
    transport.is_playing = false;
    engine
        .apply_transport(&transport, Some(SamplePos::new(12_345)))
        .expect("apply transport");
    assert_eq!(telemetry.playhead_samples(), 12_345);
    assert!(!telemetry.is_rt_playing());

    engine
        .set_active_ab_slot(AbSlot::OriginalA)
        .expect("set ab slot");

    // Live MIDI single-count telemetry & unknown track validation.
    let note_on =
        LiveMidiMessage::note_on(MidiChannel::CH1, Pitch::MIDDLE_C, 100).expect("NoteOn");
    let keys_id = TrackId::new("trk_keys").expect("track id");
    engine
        .send_live_midi(
            Some(&keys_id),
            Some(0),
            note_on,
            LiveMidiSource::ComputerKeyboard,
        )
        .expect("send live midi");
    assert_eq!(telemetry.midi_in_event_count(), 1);
    assert!(telemetry.midi_in_active());
    assert_eq!(telemetry.last_midi_message(), Some(note_on));

    let missing_id = TrackId::new("trk_missing").expect("missing id");
    let err = engine
        .send_live_midi(
            Some(&missing_id),
            None,
            note_on,
            LiveMidiSource::ComputerKeyboard,
        )
        .expect_err("unknown track id without resolved index must error");
    assert_eq!(
        err,
        ProtocolError::NotFound {
            kind: "track",
            id: "trk_missing".to_owned(),
        }
    );
    assert_eq!(
        telemetry.midi_in_event_count(),
        1,
        "rejected MIDI command must not increment midi_in_event_count"
    );

    engine
        .send_live_midi(
            None,
            None,
            LiveMidiMessage::AllNotesOff { channel: None },
            LiveMidiSource::ComputerKeyboard,
        )
        .expect("all notes off");
    assert_eq!(telemetry.midi_in_event_count(), 2);
    assert!(!telemetry.midi_in_active());

    drop(engine);
}

#[test]
fn default_audio_engine_start_and_drop_never_panics() {
    // Exercises real CoreAudio + CoreMIDI probing when hardware is present, or clean Headless
    // fallback on CI sandboxes without audio/MIDI devices.
    let engine = AudioEngine::start(EngineConfig::default()).expect("default AudioEngine start");
    assert!(engine.sample_rate() > 0);
    drop(engine);
}

#[test]
fn transport_seek_race_across_rt_ticks_and_graph_recompiles() {
    let engine = AudioEngine::start_headless(48_000).expect("start headless AudioEngine");
    let telemetry = engine.telemetry();

    let base_snap = SessionViewSnapshot {
        tracks: Arc::from([
            make_midi_track("trk_bass", 36, 0.0, -0.25, false, false, Some(1), 8),
            make_midi_track("trk_lead", 64, -3.0, 0.25, false, false, Some(2), 8),
        ]),
        ..SessionViewSnapshot::default()
    };
    let mut preview_snap = base_snap.clone();
    preview_snap.tracks = Arc::from([
        make_midi_track("trk_bass", 48, 0.0, -0.25, false, false, Some(1), 8),
        make_midi_track("trk_lead", 76, -3.0, 0.25, false, false, Some(2), 8),
    ]);

    engine
        .sync_session_graphs(&base_snap, Some(&preview_snap), AbSlot::OriginalA)
        .expect("initial graph sync");

    // Allow initial headless RT ticks to begin polling and publishing telemetry.
    std::thread::sleep(Duration::from_millis(8));

    // Phase 1: 128 stopped seeks interleaved with yields, 1..3 ms micro-pauses, 4 ms full-tick
    // waits, and BPM shifts that force `GraphCompiler::compile` inside `apply_transport`.
    let mut stopped_transport = base_snap.transport.clone();
    stopped_transport.is_playing = false;
    stopped_transport.loop_range = None;

    for i in 0_u64..128 {
        // Alternate high and low non-zero targets so both stale `0` AND stale previous-seek
        // clobbers are caught deterministically.
        let target = if i % 2 == 0 {
            (i + 1) * 10_000 + 37
        } else {
            (i + 1) * 131 + 19
        };
        if i % 8 == 0 {
            stopped_transport.bpm = if (i / 8) % 2 == 0 { 128.0 } else { 120.0 };
        }

        engine
            .apply_transport(&stopped_transport, Some(SamplePos::new(target)))
            .expect("apply stopped seek");
        assert_eq!(
            telemetry.playhead_samples(),
            target,
            "stopped seek #{i} clobbered immediately after apply_transport"
        );
        assert!(
            !telemetry.is_rt_playing(),
            "stopped seek #{i} must keep is_rt_playing == false"
        );

        std::thread::yield_now();
        assert_eq!(
            telemetry.playhead_samples(),
            target,
            "stopped seek #{i} clobbered across thread yield"
        );

        if i % 4 == 0 {
            std::thread::sleep(Duration::from_millis((i % 3) + 1));
            assert_eq!(
                telemetry.playhead_samples(),
                target,
                "stopped seek #{i} clobbered across 1..3ms micro-pause"
            );
        }
        if i % 16 == 15 {
            std::thread::sleep(Duration::from_millis(6));
            assert_eq!(
                telemetry.playhead_samples(),
                target,
                "stopped seek #{i} clobbered after full headless RT tick"
            );
            assert!(!telemetry.is_rt_playing());
        }
    }

    // Phase 2: 128 playing seeks (64 forward + 64 backward from a high playhead) across active
    // RT ticks and graph recompilations, verifying zero stale pre-seek regressions.
    let mut playing_transport = stopped_transport.clone();
    playing_transport.is_playing = true;
    playing_transport.loop_range = None;

    for i in 0_u64..64 {
        let target = (i + 1) * 50_000 + 11;
        if i % 8 == 0 {
            playing_transport.bpm = if (i / 8) % 2 == 0 { 132.0 } else { 124.0 };
        }

        engine
            .apply_transport(&playing_transport, Some(SamplePos::new(target)))
            .expect("apply playing forward seek");
        assert!(
            telemetry.is_rt_playing(),
            "playing seek #{i} must keep is_rt_playing == true"
        );
        let immediate_pos = telemetry.playhead_samples();
        assert!(
            immediate_pos >= target,
            "playing forward seek #{i} regressed below target {target}: got {immediate_pos}"
        );

        std::thread::yield_now();
        if i % 4 == 0 {
            std::thread::sleep(Duration::from_millis((i % 3) + 1));
        }
        let post_pos = telemetry.playhead_samples();
        assert!(
            post_pos >= immediate_pos,
            "playing forward seek #{i} regressed from {immediate_pos} to {post_pos} (target={target})"
        );
    }

    for i in 0_u64..64 {
        // Seed playhead far ahead at 50,000,000 samples, then seek backward to a low sample pos
        // so any mid-flight RT callback publishing pre-seek playhead (>= 50,000,000) is caught.
        let high_seed = 50_000_000 + i * 1_000;
        engine
            .apply_transport(&playing_transport, Some(SamplePos::new(high_seed)))
            .expect("seed high playhead");
        if i % 4 == 0 {
            std::thread::sleep(Duration::from_millis(6));
        } else {
            std::thread::yield_now();
        }

        let low_target = 10_000 + i * 500;
        if i % 8 == 0 {
            playing_transport.bpm = if (i / 8) % 2 == 0 { 126.0 } else { 118.0 };
        }
        engine
            .apply_transport(&playing_transport, Some(SamplePos::new(low_target)))
            .expect("apply playing backward seek");

        let immediate_pos = telemetry.playhead_samples();
        assert!(
            (low_target..10_000_000).contains(&immediate_pos),
            "playing backward seek #{i} to {low_target} clobbered by pre-seek playhead: got {immediate_pos}"
        );

        std::thread::yield_now();
        if i % 4 == 1 {
            std::thread::sleep(Duration::from_millis((i % 3) + 1));
        }
        let post_pos = telemetry.playhead_samples();
        assert!(
            (immediate_pos..10_000_000).contains(&post_pos),
            "playing backward seek #{i} regressed or jumped to stale high seed: {immediate_pos} -> {post_pos}"
        );
    }

    // Phase 3: Confirm `RtProcessor` drains the final `UpdateTransport`, matches `transport_epoch`,
    // and resumes live playhead advancement while playing, then halts cleanly when stopped.
    let resume_target = 25_000_u64;
    engine
        .apply_transport(&playing_transport, Some(SamplePos::new(resume_target)))
        .expect("seek before live advancement check");
    let deadline = Instant::now() + Duration::from_millis(500);
    while telemetry.playhead_samples() <= resume_target && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    let advanced = telemetry.playhead_samples();
    assert!(
        advanced > resume_target && advanced < 10_000_000,
        "RtProcessor must resume live playhead advancement from {resume_target}, got {advanced}"
    );

    stopped_transport.is_playing = false;
    engine
        .apply_transport(&stopped_transport, Some(SamplePos::new(7_777)))
        .expect("final stop and seek");
    assert_eq!(telemetry.playhead_samples(), 7_777);
    assert!(!telemetry.is_rt_playing());
    std::thread::sleep(Duration::from_millis(12));
    assert_eq!(telemetry.playhead_samples(), 7_777);
    assert!(!telemetry.is_rt_playing());
}
