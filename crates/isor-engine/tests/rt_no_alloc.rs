//! Mandatory `assert_no_alloc` real-time audio verification suite (`AGENTS.md` §2.3).

#[cfg(debug_assertions)]
#[global_allocator]
static A: assert_no_alloc::AllocDisabler = assert_no_alloc::AllocDisabler;

use isor_core::{ClipId, DEFAULT_PPQ, NoteId, Pitch, SamplePos, Tick, TrackId};
use isor_engine::{
    CROSSFADE_SAMPLES, GraphCompiler, GraphUpdate, MAX_BLOCK_FRAMES, OfflineBounce, RtCommand,
};
use isor_protocol::{
    AbSlot, CompiledMidiClip, CompiledMidiNote, GridResolution, HumanizeSpec, LiveMidiMessage,
    LiveMidiSource, LoopRange, MidiChannel, RealtimeTelemetryReader, RtMidiEvent, ScoreClipMode,
    SessionViewSnapshot, StereoPeakRms, TrackKind, TrackSnapshot,
};
use std::sync::Arc;

#[allow(clippy::too_many_arguments)]
fn build_single_track_snapshot(
    pitch_midi: u8,
    pan: f32,
    clip_bar_start: u32,
    clip_length_bars: u32,
    note_start_tick: u64,
    note_duration_ticks: u64,
    bpm: f64,
    loop_range: Option<LoopRange>,
    is_playing: bool,
) -> SessionViewSnapshot {
    let track_id = TrackId::new("trk_synth").expect("valid track id");
    let clip_id = ClipId::new("clip_main").expect("valid clip id");
    let pitch = Pitch::from_midi(pitch_midi).expect("valid midi pitch");
    let note = CompiledMidiNote::new_authored(
        NoteId::FIRST,
        pitch,
        Tick::new(note_start_tick),
        note_duration_ticks,
        110,
    )
    .expect("valid note");
    let clip = CompiledMidiClip::new(
        clip_id,
        "Main Clip",
        clip_bar_start,
        clip_length_bars,
        None,
        ScoreClipMode::Notes,
        GridResolution::Sixteenth,
        None,
        DEFAULT_PPQ,
        HumanizeSpec::default(),
        vec![note],
    )
    .expect("valid clip");

    let mut track = TrackSnapshot::new(track_id, "Synth", TrackKind::Midi).expect("valid track");
    track.pan = pan;
    track.clips = Arc::from([Arc::new(clip)]);

    let mut snap = SessionViewSnapshot::default();
    snap.transport.bpm = bpm;
    snap.transport.is_playing = is_playing;
    snap.transport.loop_range = loop_range;
    snap.tracks = Arc::from([Arc::new(track)]);
    snap
}

#[test]
fn offline_bounce_timeline_midi_clip_zero_alloc() {
    let sr = 48_000;
    let snap = build_single_track_snapshot(
        60,
        0.0,
        1,
        2,
        0,
        u64::from(DEFAULT_PPQ) * 4,
        120.0,
        None,
        true,
    );
    let mut bounce = OfflineBounce::from_snapshots(&snap, None, AbSlot::OriginalA, sr)
        .expect("compile offline bounce");
    let telemetry = bounce.telemetry_reader();

    // Oversized callback buffer (`5000 > MAX_BLOCK_FRAMES`) exercises multi-chunk RT sub-blocking.
    let frames = MAX_BLOCK_FRAMES + 904;
    let mut interleaved = vec![0.0_f32; frames * 2];
    let mut track_meters = [StereoPeakRms::SILENCE; 4];

    let (playhead, master_meter, all_finite) = assert_no_alloc::assert_no_alloc(|| {
        bounce.process_interleaved(&mut interleaved, 2);
        telemetry.read_track_meters(&mut track_meters);
        let finite = interleaved.iter().all(|s| s.is_finite());
        (
            telemetry.playhead_samples(),
            telemetry.master_meter(),
            finite,
        )
    });

    assert!(all_finite, "all rendered samples must be finite");
    assert_eq!(playhead, frames as u64);
    assert!(
        master_meter.peak_l > 0.01 && master_meter.peak_r > 0.01,
        "expected non-zero master peak meter, got {master_meter:?}"
    );
    assert!(
        master_meter.rms_l > 0.001 && master_meter.rms_r > 0.001,
        "expected non-zero master RMS meter, got {master_meter:?}"
    );
    assert!(
        track_meters[0].peak_l > 0.01 && track_meters[0].peak_r > 0.01,
        "expected non-zero track[0] meter, got {:?}",
        track_meters[0]
    );
}

#[test]
fn live_midi_stopped_and_playing_and_decay_zero_alloc() {
    let sr = 48_000;
    let snap = build_single_track_snapshot(60, 0.0, 1, 1, 0, 960, 120.0, None, false);
    // Empty notes on timeline while stopped; use a dry fast-release `IsorPoly` rack (`8ms` release)
    // so the 1024-frame decay block tests exact ADSR release-to-silence without a 1.8s reverb tail.
    let mut stopped_snap = snap;
    let mut empty_track = (*stopped_snap.tracks[0]).clone();
    empty_track.clips = Arc::from([]);
    let mut fast_poly =
        isor_protocol::RackInstrumentSpec::core(isor_protocol::CoreInstrumentKind::Poly);
    fast_poly.params.insert("amp_release_ms".to_owned(), 8.0);
    empty_track.rack = Some(Arc::new(
        isor_protocol::CoreRackSpec::new(fast_poly, Vec::new(), Vec::new())
            .expect("valid fast poly rack"),
    ));
    stopped_snap.tracks = Arc::from([Arc::new(empty_track)]);

    let mut bounce = OfflineBounce::from_snapshots(&stopped_snap, None, AbSlot::OriginalA, sr)
        .expect("compile bounce");
    let telemetry = bounce.telemetry_reader();

    let mut block = vec![0.0_f32; 512 * 2];
    let mut decay_block = vec![0.0_f32; 1_024 * 2];

    let note_on_c4 =
        LiveMidiMessage::note_on(MidiChannel::CH1, Pitch::MIDDLE_C, 108).expect("valid NoteOn");
    let pitch_bend_up =
        LiveMidiMessage::pitch_bend(MidiChannel::CH1, 4_096).expect("valid PitchBend");
    let note_off_c4 =
        LiveMidiMessage::note_off(MidiChannel::CH1, Pitch::MIDDLE_C, 0).expect("valid NoteOff");
    let note_on_a4 = LiveMidiMessage::note_on(MidiChannel::CH1, Pitch::CONCERT_A4, 112)
        .expect("valid NoteOn A4");
    let all_notes_off = LiveMidiMessage::AllNotesOff { channel: None };

    let (
        stopped_peak,
        stopped_playhead,
        bent_peak,
        after_note_off_peak,
        playing_peak,
        playing_playhead,
        after_panic_peak,
    ) = assert_no_alloc::assert_no_alloc(|| {
        let _ = bounce.send_live_midi_rt(RtMidiEvent {
            message: note_on_c4,
            target_track_index: Some(0),
            source: LiveMidiSource::ComputerKeyboard,
            sample_offset: 0,
        });
        bounce.process_interleaved(&mut block, 2);
        let s_peak = telemetry.master_meter().peak_l;
        let s_pos = telemetry.playhead_samples();

        let _ = bounce.send_live_midi_rt(RtMidiEvent {
            message: pitch_bend_up,
            target_track_index: Some(0),
            source: LiveMidiSource::HardwarePort,
            sample_offset: 0,
        });
        bounce.process_interleaved(&mut block, 2);
        let b_peak = telemetry.master_meter().peak_l;

        let _ = bounce.send_live_midi_rt(RtMidiEvent {
            message: note_off_c4,
            target_track_index: Some(0),
            source: LiveMidiSource::ComputerKeyboard,
            sample_offset: 0,
        });
        // First 1024 frames complete the 8ms release ramp; next 512 frames must be pure silence.
        bounce.process_interleaved(&mut decay_block, 2);
        bounce.process_interleaved(&mut block, 2);
        let off_peak = telemetry.master_meter().peak_l;

        // Now start playback and trigger hardware MIDI live note.
        let _ = bounce.send_rt_command(RtCommand::UpdateTransport {
            is_playing: true,
            seek: Some(SamplePos::ZERO.as_u64()),
            loop_samples: None,
            epoch: 1,
        });
        let _ = bounce.send_live_midi_rt(RtMidiEvent {
            message: note_on_a4,
            target_track_index: None,
            source: LiveMidiSource::HardwarePort,
            sample_offset: 0,
        });
        bounce.process_interleaved(&mut block, 2);
        let p_peak = telemetry.master_meter().peak_l;
        let p_pos = telemetry.playhead_samples();

        let _ = bounce.send_live_midi_rt(RtMidiEvent {
            message: all_notes_off,
            target_track_index: None,
            source: LiveMidiSource::ComputerKeyboard,
            sample_offset: 0,
        });
        bounce.process_interleaved(&mut decay_block, 2);
        bounce.process_interleaved(&mut block, 2);
        let panic_peak = telemetry.master_meter().peak_l;

        (s_peak, s_pos, b_peak, off_peak, p_peak, p_pos, panic_peak)
    });

    assert!(
        stopped_peak > 0.01,
        "live MIDI must be audible while stopped"
    );
    assert_eq!(stopped_playhead, 0, "playhead must stay at 0 while stopped");
    assert!(bent_peak > 0.01, "pitch-bent live MIDI must remain audible");
    assert_eq!(
        after_note_off_peak, 0.0,
        "NoteOff must decay cleanly to silence"
    );
    assert!(
        playing_peak > 0.01,
        "live MIDI must be audible while playing"
    );
    assert!(playing_playhead > 0, "playhead must advance while playing");
    assert_eq!(
        after_panic_peak, 0.0,
        "AllNotesOff must decay cleanly to silence"
    );
}

#[test]
fn loop_range_wrap_around_zero_alloc() {
    let sr = 48_000;
    // At 240 BPM in 4/4, 1 beat = 0.25s = 12,000 samples, so 1 bar (bars 1..2) = 48,000 samples.
    // Place a short quarter-note at bar 1 beat 1 (`0..12_000` samples), and loop `[1, 3)` (`0..96_000`),
    // plus a note starting near the end of bar 2 (`90_000..96_000`) to test clean release on wrap into
    // a silent bar 2 or retrigger at bar 1.
    let loop_range = LoopRange::new(1, 2, true).expect("valid loop range 1..2");
    let snap = build_single_track_snapshot(
        64,
        0.0,
        1,
        1,
        0,
        u64::from(DEFAULT_PPQ), // 1 beat = 12,000 samples; silent from 12,000..48,000!
        240.0,
        Some(loop_range),
        true,
    );

    let mut bounce = OfflineBounce::from_snapshots(&snap, None, AbSlot::OriginalA, sr)
        .expect("compile loop bounce");
    let mut block = vec![0.0_f32; 1_024 * 2];

    let (wrapped_playhead, wrapped_peak, silent_tail_peak) =
        assert_no_alloc::assert_no_alloc(|| {
            // Seek to sample 24,000 (middle of bar 1 after the 1-beat note has finished) -> must be silent.
            let _ = bounce.send_rt_command(RtCommand::UpdateTransport {
                is_playing: true,
                seek: Some(24_000),
                loop_samples: Some((0, 48_000)),
                epoch: 1,
            });
            bounce.process_interleaved(&mut block, 2);
            let mid_bar_peak = bounce.telemetry().master_meter().peak_l;

            // Seek to 47,500 and render 1,024 frames -> crosses 48,000, wraps to 0..524, retriggering bar 1 note!
            let _ = bounce.send_rt_command(RtCommand::UpdateTransport {
                is_playing: true,
                seek: Some(47_500),
                loop_samples: Some((0, 48_000)),
                epoch: 2,
            });
            bounce.process_interleaved(&mut block, 2);
            let pos_after_wrap = bounce.playhead_samples();
            let peak_after_wrap = bounce.telemetry().master_meter().peak_l;

            (pos_after_wrap, peak_after_wrap, mid_bar_peak)
        });

    assert_eq!(silent_tail_peak, 0.0);
    assert_eq!(
        wrapped_playhead, 524,
        "47_500 + 1_024 must wrap modulo 48_000 to 524"
    );
    assert!(
        wrapped_peak > 0.01,
        "bar 1 note must retrigger cleanly upon loop wrap-around"
    );
}

#[test]
fn hot_swap_compiled_graph_retires_to_gc_zero_alloc_zero_dealloc() {
    let sr = 48_000;
    let snap_1 = build_single_track_snapshot(60, -0.5, 1, 2, 0, 3_840, 120.0, None, true);
    let snap_2 = build_single_track_snapshot(67, 0.5, 1, 2, 0, 3_840, 120.0, None, true);
    let snap_3 = build_single_track_snapshot(72, 0.0, 1, 2, 0, 3_840, 120.0, None, true);

    let mut bounce = OfflineBounce::new(sr);
    let g1 = GraphCompiler::compile(&snap_1, sr).expect("compile g1");
    let g2 = GraphCompiler::compile(&snap_2, sr).expect("compile g2");
    let g3 = GraphCompiler::compile(&snap_3, sr).expect("compile g3");
    let g4 = GraphCompiler::compile(&snap_1, sr).expect("compile g4");

    let mut block = vec![0.0_f32; 256 * 2];

    let (retired_after_first, retired_after_second, retired_after_third, peak_r) =
        assert_no_alloc::assert_no_alloc(|| {
            let _ = bounce.send_rt_command(RtCommand::UpdateTransport {
                is_playing: true,
                seek: Some(0),
                loop_samples: None,
                epoch: 1,
            });
            let _ = bounce.push_graph_update(GraphUpdate {
                slot_a: g1,
                slot_b: None,
                active_slot: AbSlot::OriginalA,
            });
            bounce.process_interleaved(&mut block, 2);
            let r1 = bounce.pending_retired_graphs();

            // Swap `g2` + `g3` -> retires `g1` into `garbage_tx` (`0` deallocations on RT!).
            let _ = bounce.push_graph_update(GraphUpdate {
                slot_a: g2,
                slot_b: Some(g3),
                active_slot: AbSlot::OriginalA,
            });
            bounce.process_interleaved(&mut block, 2);
            let r2 = bounce.pending_retired_graphs();
            let p_r = bounce.telemetry().master_meter().peak_r;

            // Swap `g4` with `slot_b: None` -> retires BOTH `g2` and `g3` into `garbage_tx`!
            let _ = bounce.push_graph_update(GraphUpdate {
                slot_a: g4,
                slot_b: None,
                active_slot: AbSlot::OriginalA,
            });
            bounce.process_interleaved(&mut block, 2);
            let r3 = bounce.pending_retired_graphs();

            (r1, r2, r3, p_r)
        });

    assert_eq!(retired_after_first, 0);
    assert_eq!(
        retired_after_second, 1,
        "g1 must be queued in garbage_rx without RT drop"
    );
    assert_eq!(
        retired_after_third, 3,
        "g1 + g2 + g3 must all reside in garbage_rx"
    );
    assert!(peak_r > 0.01);

    let drained = bounce.drain_retired_graphs();
    assert_eq!(drained, 3);
}

#[test]
fn ab_crossfade_64_samples_and_mid_reversal_zero_alloc() {
    let sr = 48_000;
    // OriginalA panned hard-left (`-1.0`), PreviewB panned hard-right (`+1.0`) so channel energy
    // directly proves which slot is sounding as well as equal-power continuity!
    let snap_a = build_single_track_snapshot(55, -1.0, 1, 4, 0, 960 * 8, 120.0, None, true);
    let snap_b = build_single_track_snapshot(67, 1.0, 1, 4, 0, 960 * 8, 120.0, None, true);

    let mut bounce = OfflineBounce::from_snapshots(&snap_a, Some(&snap_b), AbSlot::OriginalA, sr)
        .expect("compile A/B bounce");

    let mut warmup = vec![0.0_f32; 512 * 2];
    let mut half_xfade = vec![0.0_f32; (CROSSFADE_SAMPLES / 2) * 2];
    let mut reverse_step = vec![0.0_f32; 16 * 2];
    let mut finish_to_b = vec![0.0_f32; CROSSFADE_SAMPLES * 2];
    let mut steady_b = vec![0.0_f32; 256 * 2];

    let (
        phase_initial,
        phase_mid,
        phase_reversed,
        phase_final_b,
        max_step_delta,
        steady_b_meter,
        final_playhead,
    ) = assert_no_alloc::assert_no_alloc(|| {
        bounce.process_interleaved(&mut warmup, 2);
        let p0 = bounce.crossfade_phase();
        let mut prev_l = warmup[warmup.len() - 2];
        let mut prev_r = warmup[warmup.len() - 1];
        let mut max_delta = 0.0_f32;

        // Start A -> B crossfade and render 32 samples (`phase` -> 0.5).
        let _ = bounce.send_rt_command(RtCommand::SetAbSlot(AbSlot::PreviewB));
        bounce.process_interleaved(&mut half_xfade, 2);
        let p_mid = bounce.crossfade_phase();
        for &[l, r] in half_xfade.as_chunks::<2>().0 {
            max_delta = max_delta.max((l - prev_l).abs()).max((r - prev_r).abs());
            prev_l = l;
            prev_r = r;
        }

        // Reverse mid-crossfade (`B -> A`) at sample 32 and render 16 samples (`phase` -> 0.25).
        let _ = bounce.send_rt_command(RtCommand::SetAbSlot(AbSlot::OriginalA));
        bounce.process_interleaved(&mut reverse_step, 2);
        let p_rev = bounce.crossfade_phase();
        for &[l, r] in reverse_step.as_chunks::<2>().0 {
            max_delta = max_delta.max((l - prev_l).abs()).max((r - prev_r).abs());
            prev_l = l;
            prev_r = r;
        }

        // Reverse again (`A -> B`) and complete full 64-sample window to reach `phase == 1.0`.
        let _ = bounce.send_rt_command(RtCommand::SetAbSlot(AbSlot::PreviewB));
        bounce.process_interleaved(&mut finish_to_b, 2);
        let p_end = bounce.crossfade_phase();
        for &[l, r] in finish_to_b.as_chunks::<2>().0 {
            max_delta = max_delta.max((l - prev_l).abs()).max((r - prev_r).abs());
            prev_l = l;
            prev_r = r;
        }

        bounce.process_interleaved(&mut steady_b, 2);
        let b_meter = bounce.telemetry().master_meter();
        let pos = bounce.playhead_samples();

        (p0, p_mid, p_rev, p_end, max_delta, b_meter, pos)
    });

    assert_eq!(phase_initial, 0.0);
    assert!(
        (phase_mid - 0.5).abs() < 1e-6,
        "expected 0.5 at 32/64 samples, got {phase_mid}"
    );
    assert!(
        (phase_reversed - 0.25).abs() < 1e-6,
        "expected 0.25 after 16-sample mid-crossfade reversal, got {phase_reversed}"
    );
    assert_eq!(phase_final_b, 1.0);
    assert!(
        max_step_delta < 0.08,
        "crossfade and mid-reversal must be smooth without impulse spikes (max_delta={max_step_delta})"
    );
    assert!(
        steady_b_meter.peak_l < 1e-6 && steady_b_meter.peak_r > 0.01,
        "steady PreviewB (hard-right panned) must output exclusively on right channel, got {steady_b_meter:?}"
    );
    let expected_frames = 512 + (CROSSFADE_SAMPLES / 2) + 16 + CROSSFADE_SAMPLES + 256;
    assert_eq!(final_playhead, expected_frames as u64);
}

#[test]
fn core_rack_all_4_instruments_5_fx_8_macros_sidechain_and_sr_change_zero_alloc() {
    use isor_core::DeviceId;
    use isor_protocol::{
        CoreFxKind, CoreInstrumentKind, CoreRackSpec, DEFAULT_CORE_MACRO_LABELS, MacroBinding,
        MacroTargetDevice, MacroTargetRef, RackFxSpec, RackInstrumentSpec, SidechainRoute,
    };

    let sr = 48_000;
    let make_clip = |id: &str, pitches: &[u8]| -> Arc<CompiledMidiClip> {
        let mut notes = Vec::new();
        for (idx, &p) in pitches.iter().enumerate() {
            notes.push(
                CompiledMidiNote::new_authored(
                    NoteId::new((idx as u64) + 1),
                    Pitch::from_midi(p).expect("pitch"),
                    Tick::new((idx as u64) * 120),
                    480,
                    108,
                )
                .expect("note"),
            );
        }
        Arc::new(
            CompiledMidiClip::new(
                ClipId::new(id).expect("clip id"),
                id,
                1,
                2,
                None,
                ScoreClipMode::Notes,
                GridResolution::Sixteenth,
                None,
                DEFAULT_PPQ,
                HumanizeSpec::default(),
                notes,
            )
            .expect("clip"),
        )
    };

    // Track 0: `IsorPoly` bass sidechained from Track 2 (`trk_drums`) -> tests topological out-of-order render!
    let fx_comp_id = DeviceId::new("fx_sc_comp").expect("device id");
    let fx_eq_id = DeviceId::new("fx_bass_eq").expect("device id");
    let mut comp_fx =
        RackFxSpec::core(fx_comp_id.clone(), CoreFxKind::SidechainComp, true).expect("comp fx");
    comp_fx.params.insert("use_sidechain".to_owned(), 1.0);
    comp_fx.params.insert("threshold_db".to_owned(), -24.0);
    comp_fx.params.insert("ratio".to_owned(), 6.0);
    let eq_fx = RackFxSpec::core(fx_eq_id.clone(), CoreFxKind::ParametricEq4, true).expect("eq fx");

    // 8 Smart Macro bindings (including inverted `min > max` range on slot 1!).
    let poly_macros: Vec<MacroBinding> = (1..=8_u8)
        .map(|slot| {
            let targets = match slot {
                1 => vec![
                    MacroTargetRef::new(MacroTargetDevice::Instrument, "cutoff_hz", 4_200.0, 420.0)
                        .expect("inverted target"),
                ],
                2 => vec![
                    MacroTargetRef::new(
                        MacroTargetDevice::Fx(fx_eq_id.clone()),
                        "low_gain_db",
                        -3.0,
                        6.0,
                    )
                    .expect("eq target"),
                ],
                3 => vec![
                    MacroTargetRef::new(
                        MacroTargetDevice::Fx(fx_comp_id.clone()),
                        "ratio",
                        2.0,
                        10.0,
                    )
                    .expect("comp target"),
                ],
                _ => Vec::new(),
            };
            MacroBinding::new(
                slot,
                DEFAULT_CORE_MACRO_LABELS[(slot - 1) as usize],
                0.6,
                targets,
            )
            .expect("macro binding")
        })
        .collect();

    let poly_rack = CoreRackSpec::new(
        RackInstrumentSpec::core(CoreInstrumentKind::Poly),
        vec![comp_fx, eq_fx],
        poly_macros,
    )
    .expect("poly rack");
    let mut trk_bass = TrackSnapshot::new(
        TrackId::new("trk_bass").expect("id"),
        "Bass",
        TrackKind::Midi,
    )
    .expect("track");
    trk_bass.hpf_hz = Some(32.0);
    trk_bass.sidechain = Some(
        SidechainRoute::new(TrackId::new("trk_drums").expect("id"), -8.0, 120.0)
            .expect("sidechain"),
    );
    trk_bass.rack = Some(Arc::new(poly_rack));
    trk_bass.clips = Arc::from([make_clip("clip_bass", &[36, 43])]);

    // Track 1: `IsorKeys` with inline `.sfz` + `ChorusDelay` + `LushReverb`.
    let mut keys_inst = RackInstrumentSpec::core(CoreInstrumentKind::Keys);
    keys_inst.sfz = Some(Arc::from(
        "<group> sample=*rhodes loop_mode=loop_continuous\n<region> lokey=0 hikey=127 pitch_keycenter=60 pan=5",
    ));
    let keys_rack = CoreRackSpec::new(
        keys_inst,
        vec![
            RackFxSpec::core(
                DeviceId::new("fx_chorus_delay").expect("id"),
                CoreFxKind::ChorusDelay,
                true,
            )
            .expect("mod delay"),
            RackFxSpec::core(
                DeviceId::new("fx_lush_rev").expect("id"),
                CoreFxKind::LushReverb,
                true,
            )
            .expect("reverb"),
        ],
        Vec::new(),
    )
    .expect("keys rack");
    let mut trk_keys = TrackSnapshot::new(
        TrackId::new("trk_keys").expect("id"),
        "Keys",
        TrackKind::Midi,
    )
    .expect("track");
    trk_keys.rack = Some(Arc::new(keys_rack));
    trk_keys.clips = Arc::from([make_clip("clip_keys", &[60, 63, 67])]);

    // Track 2: `IsorDrum` (source of sidechain!) + `TapeSaturator` (2x oversampled).
    let drum_rack = CoreRackSpec::new(
        RackInstrumentSpec::core(CoreInstrumentKind::Drum),
        vec![
            RackFxSpec::core(
                DeviceId::new("fx_drum_sat").expect("id"),
                CoreFxKind::TapeSaturator,
                true,
            )
            .expect("sat"),
        ],
        Vec::new(),
    )
    .expect("drum rack");
    let mut trk_drums = TrackSnapshot::new(
        TrackId::new("trk_drums").expect("id"),
        "Drums",
        TrackKind::Midi,
    )
    .expect("track");
    trk_drums.register_hint = Some(Arc::from("percussion"));
    trk_drums.rack = Some(Arc::new(drum_rack));
    trk_drums.clips = Arc::from([make_clip("clip_drums", &[36, 46, 42, 38])]);

    // Track 3: `IsorLoop` + Strip Sidechain Ducker (no `SidechainComp`, so strip ducker runs!).
    let loop_rack = CoreRackSpec::new(
        RackInstrumentSpec::core(CoreInstrumentKind::Loop),
        vec![
            RackFxSpec::core(
                DeviceId::new("fx_loop_eq").expect("id"),
                CoreFxKind::ParametricEq4,
                true,
            )
            .expect("eq"),
        ],
        Vec::new(),
    )
    .expect("loop rack");
    let mut trk_loop = TrackSnapshot::new(
        TrackId::new("trk_loop").expect("id"),
        "Atmos",
        TrackKind::Midi,
    )
    .expect("track");
    trk_loop.sidechain = Some(
        SidechainRoute::new(TrackId::new("trk_drums").expect("id"), -6.0, 140.0)
            .expect("sidechain"),
    );
    trk_loop.rack = Some(Arc::new(loop_rack));
    trk_loop.clips = Arc::from([make_clip("clip_loop", &[60])]);

    let mut snap = SessionViewSnapshot::default();
    snap.transport.bpm = 88.0;
    snap.transport.is_playing = true;
    snap.tracks = Arc::from([
        Arc::new(trk_bass),
        Arc::new(trk_keys),
        Arc::new(trk_drums),
        Arc::new(trk_loop),
    ]);

    let mut bounce =
        OfflineBounce::from_snapshots(&snap, None, AbSlot::OriginalA, sr).expect("compile bounce");
    let mut standalone_graph = GraphCompiler::compile(&snap, sr).expect("compile standalone graph");
    let telemetry = bounce.telemetry_reader();

    let mut out_48k = vec![0.0_f32; 2_048 * 2];
    let mut track_meters = [StereoPeakRms::SILENCE; 4];

    let (all_finite_48k, all_finite_96k, master_meter) = assert_no_alloc::assert_no_alloc(|| {
        bounce.process_interleaved(&mut out_48k, 2);
        telemetry.read_track_meters(&mut track_meters);
        let finite_48 = out_48k.iter().all(|s| s.is_finite());

        // Exercise RT `CompiledGraph::set_sample_rate` -> 96 kHz + render_subblock with zero allocations!
        standalone_graph.set_sample_rate(96_000);
        standalone_graph.render_subblock(0, 1_024, true);
        let finite_96 = standalone_graph.arena.mix_left[..1_024]
            .iter()
            .all(|s| s.is_finite())
            && standalone_graph.arena.mix_right[..1_024]
                .iter()
                .all(|s| s.is_finite());

        (finite_48, finite_96, telemetry.master_meter())
    });

    assert!(
        all_finite_48k,
        "48kHz Core Rack bounce must produce finite samples"
    );
    assert!(
        all_finite_96k,
        "96kHz set_sample_rate RT render must produce finite samples"
    );
    assert!(master_meter.peak_l > 0.01 && master_meter.peak_r > 0.01);
    for (idx, m) in track_meters.iter().enumerate() {
        assert!(
            m.peak_l > 0.002 || m.peak_r > 0.002,
            "track[{idx}] must render audible Core Rack output, got {m:?}"
        );
    }
}

#[test]
fn ab_slot_tempo_isolation_and_loop_override_update_zero_alloc() {
    use isor_engine::AudioEngine;
    use isor_protocol::EngineBridge;

    let sr = 48_000;
    let loop_two_bars = LoopRange::new(1, 3, true).expect("valid 2-bar loop");
    let base_88 = build_single_track_snapshot(
        69,
        0.0,
        1,
        4,
        u64::from(DEFAULT_PPQ) * 4,
        u64::from(DEFAULT_PPQ),
        88.0,
        Some(loop_two_bars),
        true,
    );
    let preview_96 = build_single_track_snapshot(
        69,
        0.0,
        1,
        4,
        u64::from(DEFAULT_PPQ) * 4,
        u64::from(DEFAULT_PPQ),
        96.0,
        Some(loop_two_bars),
        true,
    );

    let (engine, mut processor) =
        AudioEngine::start_offline_pair(sr).expect("start offline engine pair");

    // 1. Enter `PreviewB` at 96 BPM and step inside `assert_no_alloc`.
    engine
        .sync_session_graphs(&base_88, Some(&preview_96), AbSlot::PreviewB)
        .expect("sync 88/96");
    engine.set_active_ab_slot(AbSlot::PreviewB).expect("slot B");
    engine
        .apply_transport(&preview_96.transport, Some(SamplePos::new(239_500)))
        .expect("PreviewB transport");

    let mut stereo_buf = [0.0_f32; MAX_BLOCK_FRAMES * 2];
    let wrapped_b = assert_no_alloc::assert_no_alloc(|| {
        processor.process_interleaved_f32(&mut stereo_buf[..1000 * 2], 2);
        processor.playhead_samples()
    });
    assert_eq!(wrapped_b, 500, "PreviewB 96 BPM must wrap at 240_000");

    // 2. Park near 240_000, switch `PreviewB -> OriginalA (88 BPM)` (`set_active_ab_slot` before `apply_transport`),
    // and verify zero-alloc RT drain advances past 240_000 and wraps at 261_818.
    engine
        .apply_transport(&preview_96.transport, Some(SamplePos::new(239_500)))
        .expect("park PreviewB at 239_500");
    assert_no_alloc::assert_no_alloc(|| {
        processor.process_interleaved_f32(&mut stereo_buf[..100 * 2], 2);
    });

    engine
        .set_active_ab_slot(AbSlot::OriginalA)
        .expect("slot A");
    engine
        .apply_transport(&base_88.transport, None)
        .expect("OriginalA transport");

    let (past_240k, wrapped_a) = assert_no_alloc::assert_no_alloc(|| {
        for _ in 0..3 {
            processor.process_interleaved_f32(&mut stereo_buf[..1000 * 2], 2);
        }
        let mid = processor.playhead_samples();
        for _ in 0..20 {
            processor.process_interleaved_f32(&mut stereo_buf[..1000 * 2], 2);
        }
        (mid, processor.playhead_samples())
    });
    assert_eq!(past_240k, 242_600);
    assert_eq!(wrapped_a, 782);
}

#[test]
fn sample_audition_rtrb_channel_mixes_cleanly_and_retires_buffers_under_assert_no_alloc() {
    use isor_engine::{AUDITION_STOP_FADE_FRAMES, AudioEngine, AuditionCommand};
    use isor_protocol::{DecodedAudioBuffer, EngineBridge};
    use std::time::{Duration, Instant};

    let sr = 48_000_u32;

    // -----------------------------------------------------------------------
    // Part A: Direct `OfflineBounce` RT loop under `assert_no_alloc`:
    // trigger -> stereo gain mix -> preemption retirement -> click-free stop fade
    // -> natural completion retirement -> NaN/Inf sanitization (`0` RT allocs/drops).
    // -----------------------------------------------------------------------
    let mut bounce = OfflineBounce::new(sr);

    // Pre-allocate audition PCM buffers off-RT and move sole `Arc<[f32]>` ownership into
    // `AuditionCommand::Trigger` so any accidental RT drop would trigger `AllocDisabler` SIGABRT.
    let buf_a_l: Arc<[f32]> = Arc::from(
        (0..1_024)
            .map(|i| (core::f32::consts::TAU * 440.0 * (i as f32) / (sr as f32)).sin() * 0.8)
            .collect::<Vec<_>>(),
    );
    let buf_a_r: Arc<[f32]> = Arc::from(
        (0..1_024)
            .map(|i| (core::f32::consts::TAU * 660.0 * (i as f32) / (sr as f32)).sin() * 0.4)
            .collect::<Vec<_>>(),
    );

    // Inject `NaN` and `Inf` inside `buf_b` to verify `sanitize_rt` produces 0 non-finite samples.
    let mut raw_b_l = vec![0.6_f32; 2_048];
    let mut raw_b_r = vec![-0.5_f32; 2_048];
    raw_b_l[10] = f32::NAN;
    raw_b_r[11] = f32::INFINITY;
    raw_b_l[12] = f32::NEG_INFINITY;
    let buf_b_l: Arc<[f32]> = Arc::from(raw_b_l);
    let buf_b_r: Arc<[f32]> = Arc::from(raw_b_r);

    let buf_c_l: Arc<[f32]> = Arc::from(vec![0.35_f32; 300]);
    let buf_c_r: Arc<[f32]> = Arc::from(vec![0.35_f32; 300]);

    let cmd_a = AuditionCommand::Trigger {
        left: buf_a_l,
        right: buf_a_r,
        gain_linear: 0.5,
    };
    let cmd_b = AuditionCommand::Trigger {
        left: buf_b_l,
        right: buf_b_r,
        gain_linear: 1.0,
    };
    let cmd_c = AuditionCommand::Trigger {
        left: buf_c_l,
        right: buf_c_r,
        gain_linear: 0.8,
    };

    let mut block_256 = vec![0.0_f32; 256 * 2];
    let mut stop_fade_block = vec![0.0_f32; AUDITION_STOP_FADE_FRAMES * 2];
    let mut block_512 = vec![0.0_f32; 512 * 2];

    let (
        peak_a_l,
        peak_a_r,
        active_a,
        all_finite_b,
        retired_after_preempt,
        stop_max_step_l,
        stop_last_sample_l,
        active_after_stop,
        retired_after_stop,
        post_stop_silence_peak,
        peak_c,
        active_after_complete,
        retired_after_complete,
    ) = assert_no_alloc::assert_no_alloc(|| {
        // 1. Trigger `buf_a` while transport is stopped.
        let _ = bounce.send_audition_command(cmd_a);
        bounce.process_interleaved(&mut block_256, 2);
        let p_a_l = bounce.telemetry().master_meter().peak_l;
        let p_a_r = bounce.telemetry().master_meter().peak_r;
        let act_a = bounce.is_audition_active();

        // 2. Preempt `buf_a` with `buf_b` -> `buf_a` must retire into `audition_garbage_tx` (`0` RT drops).
        let _ = bounce.send_audition_command(cmd_b);
        bounce.process_interleaved(&mut block_256, 2);
        let fin_b = block_256.iter().all(|s| s.is_finite());
        let ret_preempt = bounce.pending_retired_auditions();
        let prev_l = block_256[block_256.len() - 2];

        // 3. Stop `buf_b` -> smooth 64-sample linear fade-out to exact 0.0 + retirement.
        let _ = bounce.send_audition_command(AuditionCommand::Stop);
        bounce.process_interleaved(&mut stop_fade_block, 2);
        let mut max_step_l = 0.0_f32;
        let mut last_l = prev_l;
        for &[l, _] in stop_fade_block.as_chunks::<2>().0 {
            max_step_l = max_step_l.max((l - last_l).abs());
            last_l = l;
        }
        let act_stop = bounce.is_audition_active();
        let ret_stop = bounce.pending_retired_auditions();

        // 4. Subsequent block must be pure silence.
        bounce.process_interleaved(&mut block_256, 2);
        let silence_peak = bounce
            .telemetry()
            .master_meter()
            .peak_l
            .max(bounce.telemetry().master_meter().peak_r);

        // 5. Trigger short `buf_c` (300 frames) and render 512 frames -> natural completion + retirement.
        let _ = bounce.send_audition_command(cmd_c);
        bounce.process_interleaved(&mut block_512, 2);
        let p_c = bounce.telemetry().master_meter().peak_l;
        let act_done = bounce.is_audition_active();
        let ret_done = bounce.pending_retired_auditions();

        (
            p_a_l,
            p_a_r,
            act_a,
            fin_b,
            ret_preempt,
            max_step_l,
            last_l,
            act_stop,
            ret_stop,
            silence_peak,
            p_c,
            act_done,
            ret_done,
        )
    });

    assert!(
        active_a,
        "audition A should remain active after 256/1024 frames"
    );
    assert!(
        peak_a_l > 0.35 && peak_a_l <= 0.41,
        "audition A left peak should reflect 0.8 * 0.5 gain, got {peak_a_l}"
    );
    assert!(
        peak_a_r > 0.15 && peak_a_r <= 0.21,
        "audition A right peak should reflect 0.4 * 0.5 gain, got {peak_a_r}"
    );
    assert!(
        all_finite_b,
        "sanitize_rt must scrub NaN/Inf from audition PCM"
    );
    assert_eq!(
        retired_after_preempt, 1,
        "preempted audition A must be queued for off-RT reclamation"
    );
    assert!(
        stop_max_step_l < 0.03,
        "stop fade-out must ramp smoothly without click discontinuity (max_step_l={stop_max_step_l})"
    );
    assert_eq!(
        stop_last_sample_l, 0.0,
        "final sample of stop fade-out must settle to exact 0.0"
    );
    assert!(
        !active_after_stop,
        "audition B must be inactive after 64-sample stop fade"
    );
    assert_eq!(
        retired_after_stop, 2,
        "stopped audition B must retire to GC"
    );
    assert_eq!(
        post_stop_silence_peak, 0.0,
        "post-stop output must be silent"
    );
    assert!(
        (peak_c - 0.28).abs() < 0.01,
        "audition C peak should match 0.35 * 0.8 = 0.28, got {peak_c}"
    );
    assert!(
        !active_after_complete,
        "short audition C (300 frames) must finish inside 512-frame block"
    );
    assert_eq!(
        retired_after_complete, 3,
        "completed audition C must retire to GC"
    );
    assert_eq!(
        bounce.drain_retired_auditions(),
        3,
        "all 3 retired audition buffers must drain cleanly off-RT"
    );

    // -----------------------------------------------------------------------
    // Part B: `AudioEngine::start_offline_pair` (`EngineBridge::trigger_sample_audition`
    // + `stop_sample_audition`) resampling 44.1 kHz -> 48 kHz and off-RT `isor-rt-gc` reclamation.
    // -----------------------------------------------------------------------
    let (engine, mut processor) =
        AudioEngine::start_offline_pair(sr).expect("start offline engine pair");

    // Non-finite gain_db is rejected cleanly on control plane.
    let mono_44k = Arc::new(
        DecodedAudioBuffer::new_mono(
            44_100,
            (0..882)
                .map(|i| (core::f32::consts::TAU * 440.0 * (i as f32) / 44_100.0).sin() * 0.7)
                .collect::<Vec<_>>(),
        )
        .expect("44.1kHz decoded buffer"),
    );
    assert!(
        engine
            .trigger_sample_audition(Arc::clone(&mono_44k), f32::NAN)
            .is_err()
    );

    // Trigger 44.1 kHz audition at -6 dB on a 48 kHz engine and drop local buffer ref before RT loop.
    engine
        .trigger_sample_audition(mono_44k, -6.0)
        .expect("trigger resampled audition");

    let mut rt_out = vec![0.0_f32; 1_200 * 2];
    let (bridge_peak, bridge_finite, bridge_active_after) =
        assert_no_alloc::assert_no_alloc(|| {
            processor.process_interleaved_f32(&mut rt_out, 2);
            let peak = rt_out.iter().fold(0.0_f32, |acc, &s| acc.max(s.abs()));
            let finite = rt_out.iter().all(|s| s.is_finite());
            (peak, finite, processor.is_audition_active())
        });

    assert!(bridge_finite);
    assert!(
        bridge_peak > 0.2 && bridge_peak < 0.45,
        "resampled -6 dB audition should sound at ~0.35 peak, got {bridge_peak}"
    );
    assert!(
        !bridge_active_after,
        "882 frames @ 44.1 kHz (~960 frames @ 48 kHz) must complete within 1200 frames"
    );

    // Verify `isor-rt-gc` background thread reclaims the retired audition buffer off-RT.
    let deadline = Instant::now() + Duration::from_millis(500);
    while engine.reclaimed_audition_count() < 1 && Instant::now() < deadline {
        engine.wake_gc();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        engine.reclaimed_audition_count() >= 1,
        "isor-rt-gc must reclaim retired audition buffers off-RT, got {}",
        engine.reclaimed_audition_count()
    );

    // Also test `EngineBridge::stop_sample_audition()` stopping an active long audition cleanly.
    let long_48k = Arc::new(
        DecodedAudioBuffer::new_mono(sr, vec![0.5_f32; 8_192]).expect("48kHz long buffer"),
    );
    engine
        .trigger_sample_audition(long_48k, 0.0)
        .expect("trigger long audition");
    let mut step_256 = vec![0.0_f32; 256 * 2];
    let active_mid = assert_no_alloc::assert_no_alloc(|| {
        processor.process_interleaved_f32(&mut step_256, 2);
        processor.is_audition_active()
    });
    assert!(active_mid);

    engine
        .stop_sample_audition()
        .expect("stop active audition via EngineBridge");
    let (active_after_bridge_stop, silent_after_bridge_stop) =
        assert_no_alloc::assert_no_alloc(|| {
            processor.process_interleaved_f32(&mut step_256, 2);
            let act = processor.is_audition_active();
            processor.process_interleaved_f32(&mut step_256, 2);
            let peak = step_256.iter().fold(0.0_f32, |acc, &s| acc.max(s.abs()));
            (act, peak)
        });
    assert!(!active_after_bridge_stop);
    assert_eq!(silent_after_bridge_stop, 0.0);

    let deadline = Instant::now() + Duration::from_millis(500);
    while engine.reclaimed_audition_count() < 2 && Instant::now() < deadline {
        engine.wake_gc();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        engine.reclaimed_audition_count() >= 2,
        "isor-rt-gc must reclaim stopped audition buffer off-RT, got {}",
        engine.reclaimed_audition_count()
    );
}

#[test]
fn drum_custom_pad_override_and_hot_swap_zero_alloc() {
    use isor_protocol::{CoreInstrumentKind, CoreRackSpec, DrumPadBinding, RackInstrumentSpec};
    use std::collections::BTreeMap;
    use std::time::{SystemTime, UNIX_EPOCH};

    let sr = 48_000_u32;
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let wav_path = std::env::temp_dir().join(format!(
        "isor_rt_no_alloc_pad_{}_{}.wav",
        std::process::id(),
        unique
    ));

    // Write a tiny 48 kHz mono 16-bit PCM WAV file for pad 0.
    let sample_count = 2_400usize;
    let data_bytes = (sample_count * 2) as u32;
    let riff_size = 36 + data_bytes;
    let mut wav = Vec::with_capacity((44 + data_bytes) as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&riff_size.to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16_u32.to_le_bytes());
    wav.extend_from_slice(&1_u16.to_le_bytes());
    wav.extend_from_slice(&1_u16.to_le_bytes());
    wav.extend_from_slice(&sr.to_le_bytes());
    wav.extend_from_slice(&(sr * 2).to_le_bytes());
    wav.extend_from_slice(&2_u16.to_le_bytes());
    wav.extend_from_slice(&16_u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_bytes.to_le_bytes());
    for i in 0..sample_count {
        let s = (core::f32::consts::TAU * 880.0 * (i as f32) / (sr as f32)).sin() * 0.8;
        wav.extend_from_slice(&((s * 32_767.0).round() as i16).to_le_bytes());
    }
    std::fs::write(&wav_path, &wav).expect("write wav");

    let mut custom_inst = RackInstrumentSpec::core(CoreInstrumentKind::Drum);
    let mut pads = BTreeMap::new();
    pads.insert(
        0,
        DrumPadBinding::new(
            0,
            wav_path.to_string_lossy().as_ref(),
            Some(Arc::from("880Hz")),
            None,
        )
        .expect("binding"),
    );
    custom_inst.drum_pad_samples = pads;

    let make_snap = |inst: RackInstrumentSpec| {
        let mut trk = TrackSnapshot::new(
            TrackId::new("trk_drums").expect("id"),
            "Drums",
            TrackKind::Midi,
        )
        .expect("track");
        trk.register_hint = Some(Arc::from("percussion"));
        trk.rack = Some(Arc::new(
            CoreRackSpec::new(inst, Vec::new(), Vec::new()).expect("rack"),
        ));
        let note = CompiledMidiNote::new_authored(
            NoteId::FIRST,
            Pitch::from_midi(36).expect("pitch"),
            Tick::ZERO,
            480,
            120,
        )
        .expect("note");
        let clip = CompiledMidiClip::new(
            ClipId::new("clip_d").expect("clip id"),
            "Hit",
            1,
            1,
            None,
            ScoreClipMode::Notes,
            GridResolution::Sixteenth,
            None,
            DEFAULT_PPQ,
            HumanizeSpec::default(),
            vec![note],
        )
        .expect("clip");
        trk.clips = Arc::from([Arc::new(clip)]);
        let mut snap = SessionViewSnapshot::default();
        snap.transport.is_playing = true;
        snap.tracks = Arc::from([Arc::new(trk)]);
        snap
    };

    let custom_snap = make_snap(custom_inst);
    let default_snap = make_snap(RackInstrumentSpec::core(CoreInstrumentKind::Drum));

    let g_custom = GraphCompiler::compile(&custom_snap, sr).expect("compile custom drum");
    let g_default = GraphCompiler::compile(&default_snap, sr).expect("compile default drum");
    let mut bounce = OfflineBounce::new(sr);
    let mut block = vec![0.0_f32; 512 * 2];

    let (peak, finite, retired_graphs) = assert_no_alloc::assert_no_alloc(|| {
        let _ = bounce.send_rt_command(RtCommand::UpdateTransport {
            is_playing: true,
            seek: Some(0),
            loop_samples: None,
            epoch: 1,
        });
        let _ = bounce.push_graph_update(GraphUpdate {
            slot_a: g_custom,
            slot_b: None,
            active_slot: AbSlot::OriginalA,
        });
        bounce.process_interleaved(&mut block, 2);
        let p = bounce.telemetry().master_meter().peak_l;
        let fin = block.iter().all(|s| s.is_finite());

        // Hot-swap away from `g_custom` (which owns the custom pad `Arc<[f32]>`) -> must retire
        // cleanly to `garbage_tx` without dropping on RT!
        let _ = bounce.push_graph_update(GraphUpdate {
            slot_a: g_default,
            slot_b: None,
            active_slot: AbSlot::OriginalA,
        });
        bounce.process_interleaved(&mut block, 2);
        (p, fin, bounce.pending_retired_graphs())
    });

    assert!(finite);
    assert!(peak > 0.05);
    assert_eq!(retired_graphs, 1);
    assert_eq!(bounce.drain_retired_graphs(), 1);
    let _ = std::fs::remove_file(&wav_path);
}

#[test]
#[ignore = "intentionally triggers AllocDisabler SIGABRT; invoked by subprocess canary test"]
fn canary_intentionally_allocates_inside_rt_guard() {
    assert_no_alloc::assert_no_alloc(|| {
        let allocated = Box::new(42_u8);
        std::hint::black_box(allocated);
    });
}

#[cfg(debug_assertions)]
#[test]
fn alloc_disabler_aborts_on_heap_allocation_canary() {
    let exe = std::env::current_exe().expect("locate current test executable");
    let output = std::process::Command::new(exe)
        .args([
            "--exact",
            "canary_intentionally_allocates_inside_rt_guard",
            "--ignored",
            "--nocapture",
        ])
        .output()
        .expect("spawn canary child process");

    assert!(
        !output.status.success(),
        "AllocDisabler must abort child process when Box::new executes inside assert_no_alloc"
    );
}
