//! Stage 1 verification suite for the 4-Inst/5-FX Built-in Core Rack, `.sfz` subset parser,
//! hi-hat choke groups, 2x oversampled `TapeSaturator`, extreme parameter `NaN`/`Inf` immunity,
//! and topological sidechain execution order.

use isor_core::{ClipId, DEFAULT_PPQ, DeviceId, NoteId, Pitch, Tick, TrackId};
use isor_engine::{
    EngineError, GraphCompiler, IsorLoop, IsorLoopParams, LoopAudioBuffer, OfflineBounce,
    TapeSaturator, TapeSaturatorParams, decode_audio_file_to_mono_pcm, parse_sfz_regions,
    resample_decoded_audio_buffer, resample_planar_f32,
};
use isor_protocol::{
    AbSlot, CompiledMidiClip, CompiledMidiNote, CoreFxKind, CoreInstrumentKind, CoreRackSpec,
    DecodedAudioBuffer, DelaySyncDivision, FormatError, GridResolution, HumanizeSpec,
    LiveMidiMessage, LiveMidiSource, MacroBinding, MacroTargetDevice, MacroTargetRef, MidiChannel,
    RackFxKind, RackFxSpec, RackInstrumentKind, RackInstrumentSpec, RealtimeTelemetryReader,
    RtMidiEvent, ScoreClipMode, SessionViewSnapshot, SidechainRoute, StereoPeakRms, TrackKind,
    TrackSnapshot,
};
use std::collections::BTreeMap;
use std::sync::Arc;

fn build_note_clip(
    id: &str,
    events: &[(u8, u64, u64, u8)],
    length_bars: u32,
) -> Arc<CompiledMidiClip> {
    let notes: Vec<CompiledMidiNote> = events
        .iter()
        .enumerate()
        .map(|(idx, &(pitch, start_tick, dur_ticks, vel))| {
            CompiledMidiNote::new_authored(
                NoteId::new((idx as u64) + 1),
                Pitch::from_midi(pitch).expect("valid pitch"),
                Tick::new(start_tick),
                dur_ticks,
                vel,
            )
            .expect("valid note")
        })
        .collect();

    Arc::new(
        CompiledMidiClip::new(
            ClipId::new(id).expect("valid clip id"),
            id,
            1,
            length_bars,
            None,
            ScoreClipMode::Notes,
            GridResolution::Sixteenth,
            None,
            DEFAULT_PPQ,
            HumanizeSpec::default(),
            notes,
        )
        .expect("valid clip"),
    )
}

#[test]
fn all_4_instruments_and_5_fx_extreme_min_max_sweeps_produce_zero_nan_or_inf() {
    let sample_rates = [44_100_u32, 48_000, 96_000];

    // 1. Default render of each CoreInstrumentKind must be finite AND audibly non-silent.
    for inst_kind in CoreInstrumentKind::ALL {
        let rack = CoreRackSpec::new(RackInstrumentSpec::core(inst_kind), Vec::new(), Vec::new())
            .expect("default inst rack");
        let mut track = TrackSnapshot::new(
            TrackId::new("trk_test").expect("id"),
            "Test",
            TrackKind::Midi,
        )
        .expect("track");
        track.rack = Some(Arc::new(rack));
        track.clips = Arc::from([build_note_clip(
            "clip_inst",
            &[(36, 0, 960, 110), (60, 0, 960, 110), (67, 240, 720, 100)],
            1,
        )]);

        let mut snap = SessionViewSnapshot::default();
        snap.transport.bpm = 120.0;
        snap.tracks = Arc::from([Arc::new(track)]);

        let out = OfflineBounce::render_snapshot_stereo(&snap, 48_000, 4_096)
            .expect("render default instrument");
        assert!(
            out.iter().all(|s| s.is_finite()),
            "{inst_kind:?} default render contained non-finite samples"
        );
        let peak = out.iter().fold(0.0_f32, |acc, s| acc.max(s.abs()));
        assert!(
            peak > 0.01,
            "{inst_kind:?} default render must be non-silent, got peak={peak}"
        );
    }

    // 2. Extreme ALL-MIN, ALL-MAX, and inverted-macro sweeps across every Instrument x all 5 FX x sample rates.
    for &sr in &sample_rates {
        for inst_kind in CoreInstrumentKind::ALL {
            for &use_max in &[false, true] {
                let mut inst_params = BTreeMap::new();
                for desc in inst_kind.canonical_params() {
                    inst_params.insert(
                        desc.key.to_owned(),
                        if use_max { desc.max } else { desc.min },
                    );
                }

                let mut fx_chain = Vec::new();
                for (fx_idx, fx_kind) in CoreFxKind::ALL.into_iter().enumerate() {
                    let mut fx_params = BTreeMap::new();
                    for desc in fx_kind.canonical_params() {
                        fx_params.insert(
                            desc.key.to_owned(),
                            if use_max { desc.max } else { desc.min },
                        );
                    }
                    let fx_id = DeviceId::new(format!("fx_{fx_idx}")).expect("fx id");
                    fx_chain.push(
                        RackFxSpec::new(fx_id, RackFxKind::Core(fx_kind), true, fx_params)
                            .expect("valid extreme fx"),
                    );
                }

                // Add extreme inverted (`min > max`) and forward macro bindings at `0.0` and `1.0`.
                let first_inst_param = inst_kind.canonical_params()[0];
                let macros = vec![
                    MacroBinding::new(
                        1,
                        "Inverted Extreme",
                        if use_max { 1.0 } else { 0.0 },
                        vec![
                            MacroTargetRef::new(
                                MacroTargetDevice::Instrument,
                                first_inst_param.key,
                                first_inst_param.max,
                                first_inst_param.min,
                            )
                            .expect("inverted target"),
                            MacroTargetRef::new(
                                MacroTargetDevice::Fx(DeviceId::new("fx_4").expect("rev id")),
                                "decay",
                                20.0,
                                0.1,
                            )
                            .expect("reverb inverted decay"),
                        ],
                    )
                    .expect("macro 1"),
                ];

                let rack = CoreRackSpec::new(
                    RackInstrumentSpec::new(
                        RackInstrumentKind::Core(inst_kind),
                        None,
                        None,
                        inst_params,
                    )
                    .expect("extreme inst"),
                    fx_chain,
                    macros,
                )
                .expect("extreme rack");

                let mut track = TrackSnapshot::new(
                    TrackId::new("trk_extreme").expect("id"),
                    "Extreme",
                    TrackKind::Midi,
                )
                .expect("track");
                track.hpf_hz = Some(if use_max { 19_000.0 } else { 10.0 });
                track.rack = Some(Arc::new(rack));
                track.clips = Arc::from([build_note_clip(
                    "clip_ext",
                    &[(24, 0, 480, 127), (60, 120, 480, 127), (96, 240, 480, 127)],
                    1,
                )]);

                let mut snap = SessionViewSnapshot::default();
                snap.transport.bpm = if use_max { 300.0 } else { 40.0 };
                snap.tracks = Arc::from([Arc::new(track)]);

                let rendered = OfflineBounce::render_snapshot_stereo(&snap, sr, 2_048)
                    .expect("render extreme sweep");
                assert!(
                    rendered.iter().all(|s| s.is_finite()),
                    "non-finite sample in extreme sweep (sr={sr}, inst={inst_kind:?}, max={use_max})"
                );
            }
        }
    }

    // 3. ExternalPlugin placeholders (`clap:*` / `vst3:*`) degrade cleanly without panicking.
    let ext_rack = CoreRackSpec::new(
        RackInstrumentSpec::new(
            RackInstrumentKind::parse("clap:com.example.synth").expect("clap inst"),
            None,
            None,
            BTreeMap::new(),
        )
        .expect("ext inst"),
        vec![
            RackFxSpec::new(
                DeviceId::new("fx_ext").expect("id"),
                RackFxKind::parse("vst3:com.example.fx").expect("vst3 fx"),
                true,
                BTreeMap::new(),
            )
            .expect("ext fx"),
        ],
        Vec::new(),
    )
    .expect("ext rack");
    let mut ext_track =
        TrackSnapshot::new(TrackId::new("trk_ext").expect("id"), "Ext", TrackKind::Midi)
            .expect("track");
    ext_track.rack = Some(Arc::new(ext_rack));
    ext_track.clips = Arc::from([build_note_clip("clip_e", &[(60, 0, 480, 100)], 1)]);
    let ext_snap = SessionViewSnapshot {
        tracks: Arc::from([Arc::new(ext_track)]),
        ..SessionViewSnapshot::default()
    };
    let ext_out =
        OfflineBounce::render_snapshot_stereo(&ext_snap, 48_000, 512).expect("ext bounce");
    assert!(ext_out.iter().all(|&s| s == 0.0));
}

#[test]
fn isor_drum_16_pads_and_hihat_choke_group_eliminates_open_hat_tail_without_click() {
    let sr = 48_000;
    let drum_rack = CoreRackSpec::new(
        RackInstrumentSpec::core(CoreInstrumentKind::Drum),
        Vec::new(),
        Vec::new(),
    )
    .expect("drum rack");

    // 1. Verify all 16 chromatic pads (36..=51) + GM/octave-1 notes (24, 35, 55, 64) sound cleanly.
    for note in (36_u8..=51).chain([24, 35, 55, 64]) {
        let mut trk =
            TrackSnapshot::new(TrackId::new("trk_pad").expect("id"), "Pad", TrackKind::Midi)
                .expect("track");
        trk.rack = Some(Arc::new(drum_rack.clone()));
        trk.clips = Arc::from([build_note_clip("clip_p", &[(note, 0, 240, 115)], 1)]);
        let snap = SessionViewSnapshot {
            tracks: Arc::from([Arc::new(trk)]),
            ..SessionViewSnapshot::default()
        };
        let out = OfflineBounce::render_snapshot_stereo(&snap, sr, 2_048).expect("render pad");
        let peak = out.iter().fold(0.0_f32, |a, s| a.max(s.abs()));
        assert!(
            peak > 0.02,
            "drum note {note} must trigger audible pad, got peak={peak}"
        );
    }

    // 2. Open Hi-Hat (`MIDI 46`) solo vs choked by Closed Hi-Hat (`MIDI 42`) at tick 192 (`100 ms` @ 120 BPM = frame `4,800`).
    let build_hat_snap = |events: &[(u8, u64, u64, u8)]| -> SessionViewSnapshot {
        let mut trk =
            TrackSnapshot::new(TrackId::new("trk_hat").expect("id"), "Hat", TrackKind::Midi)
                .expect("track");
        trk.rack = Some(Arc::new(drum_rack.clone()));
        trk.clips = Arc::from([build_note_clip("clip_hat", events, 1)]);
        let mut snap = SessionViewSnapshot::default();
        snap.transport.bpm = 120.0;
        snap.tracks = Arc::from([Arc::new(trk)]);
        snap
    };

    let total_frames = 14_400; // 300 ms @ 48kHz
    let open_only = OfflineBounce::render_snapshot_stereo(
        &build_hat_snap(&[(46, 0, 480, 120)]),
        sr,
        total_frames,
    )
    .expect("open hat solo");
    let open_then_closed = OfflineBounce::render_snapshot_stereo(
        &build_hat_snap(&[(46, 0, 480, 120), (42, 192, 120, 100)]),
        sr,
        total_frames,
    )
    .expect("open choked by closed");

    // Measure tail RMS in `[10,000 .. 14,400)` (`208..300 ms`), after the short 65ms Closed HH hit has decayed:
    // Open HH alone is still ringing strongly (`680 ms` buffer), whereas choked Open HH must be silent!
    let tail_rms = |interleaved: &[f32]| -> f32 {
        let slice = &interleaved[10_000 * 2..total_frames * 2];
        let sum_sq: f32 = slice.iter().map(|s| s * s).sum();
        (sum_sq / (slice.len() as f32)).sqrt()
    };
    let unchoked_tail = tail_rms(&open_only);
    let choked_tail = tail_rms(&open_then_closed);
    assert!(
        unchoked_tail > 0.01,
        "solo Open HH must still ring at 208..300ms, got rms={unchoked_tail}"
    );
    assert!(
        choked_tail < unchoked_tail * 0.05 && choked_tail < 1.0e-3,
        "Closed HH must choke Open HH tail cleanly: unchoked={unchoked_tail}, choked={choked_tail}"
    );

    // Anti-click check around the choke trigger (`frame 4,800 +- 256` frames): no full-scale impulse step!
    let mut max_choke_delta = 0.0_f32;
    for f in 4_750..5_050 {
        let dl = (open_then_closed[f * 2] - open_then_closed[(f - 1) * 2]).abs();
        let dr = (open_then_closed[f * 2 + 1] - open_then_closed[(f - 1) * 2 + 1]).abs();
        max_choke_delta = max_choke_delta.max(dl).max(dr);
    }
    assert!(
        max_choke_delta < 0.45,
        "hi-hat choke transition must ramp cleanly without a harsh discontinuity spike (max_delta={max_choke_delta})"
    );
}

#[test]
fn isor_keys_sfz_subset_parser_and_builtin_presets_render_distinct_timbres() {
    let custom_sfz = r#"
        /* Multi-zone custom SFZ test */
        <group> loop_mode=loop_sustain ampeg_attack=0.003 ampeg_decay=0.6 ampeg_sustain=70 ampeg_release=0.12
        // Soft sine bass zone
        <region> lokey=C1 hikey=B3 lovel=1 hivel=90 pitch_keycenter=C4 tune=-5 sample=*sine pan=-25 volume=1.5
        // Bright saw lead zone
        <region> lokey=60 hikey=127 lovel=1 hivel=127 pitch_keycenter=60 tune=7 sample=*saw pan=30 volume=0.0
    "#;
    let parsed = parse_sfz_regions(custom_sfz);
    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[0].lokey, 24);
    assert_eq!(parsed[0].hikey, 59);
    assert_eq!(parsed[0].hivel, 90);
    assert!((parsed[0].pan - (-0.25)).abs() < 1e-5);
    assert_eq!(parsed[1].lokey, 60);
    assert!((parsed[1].pan - 0.30).abs() < 1e-5);

    // Render all 4 built-in presets + inline SFZ and verify non-silent finite output.
    for preset in [
        Some("vintage-mk1-warm"),
        Some("studio-grand"),
        Some("upright-bass"),
        Some("chamber-strings"),
        Some("unknown-fallback-preset"),
    ] {
        let inst = RackInstrumentSpec::new(
            RackInstrumentKind::Core(CoreInstrumentKind::Keys),
            preset.map(Arc::from),
            None,
            BTreeMap::new(),
        )
        .expect("keys preset spec");
        let rack = CoreRackSpec::new(inst, Vec::new(), Vec::new()).expect("keys rack");
        let mut trk =
            TrackSnapshot::new(TrackId::new("trk_k").expect("id"), "Keys", TrackKind::Midi)
                .expect("track");
        trk.rack = Some(Arc::new(rack));
        trk.clips = Arc::from([build_note_clip("clip_k", &[(60, 0, 960, 100)], 1)]);
        let snap = SessionViewSnapshot {
            tracks: Arc::from([Arc::new(trk)]),
            ..SessionViewSnapshot::default()
        };
        let out =
            OfflineBounce::render_snapshot_stereo(&snap, 48_000, 4_096).expect("render preset");
        assert!(out.iter().all(|s| s.is_finite()));
        let rms = (out.iter().map(|s| s * s).sum::<f32>() / (out.len() as f32)).sqrt();
        assert!(
            rms > 0.005,
            "preset {preset:?} must render audible keys output (rms={rms})"
        );
    }

    // Verify inline `.sfz` pan split (`C3 = 48` panned left `-25%`, `C5 = 72` panned right `+30%`).
    let mut inline_inst = RackInstrumentSpec::core(CoreInstrumentKind::Keys);
    inline_inst.sfz = Some(Arc::from(custom_sfz));
    inline_inst.params.insert("tremolo_depth".to_owned(), 0.0);
    inline_inst.params.insert("stereo_width".to_owned(), 1.0);
    let inline_rack = CoreRackSpec::new(inline_inst, Vec::new(), Vec::new()).expect("inline rack");

    let render_pitch = |pitch: u8| -> (f32, f32) {
        let mut trk =
            TrackSnapshot::new(TrackId::new("trk_sfz").expect("id"), "SFZ", TrackKind::Midi)
                .expect("track");
        trk.rack = Some(Arc::new(inline_rack.clone()));
        trk.clips = Arc::from([build_note_clip("clip_s", &[(pitch, 0, 960, 80)], 1)]);
        let snap = SessionViewSnapshot {
            tracks: Arc::from([Arc::new(trk)]),
            ..SessionViewSnapshot::default()
        };
        let out = OfflineBounce::render_snapshot_stereo(&snap, 48_000, 2_048).expect("render sfz");
        let mut sum_l = 0.0_f32;
        let mut sum_r = 0.0_f32;
        for &[l, r] in out.as_chunks::<2>().0 {
            sum_l += l * l;
            sum_r += r * r;
        }
        (sum_l.sqrt(), sum_r.sqrt())
    };
    let (low_l, low_r) = render_pitch(48);
    let (high_l, high_r) = render_pitch(72);
    assert!(
        low_l > low_r,
        "low zone (pan=-25) must favor left channel: L={low_l}, R={low_r}"
    );
    assert!(
        high_r > high_l,
        "high zone (pan=+30) must favor right channel: L={high_l}, R={high_r}"
    );
}

#[test]
fn tape_saturator_2x_oversampling_adds_even_and_odd_harmonics_without_dc_drift() {
    let sr = 48_000_u32;
    let frames = 4_800usize;
    let mut dry_l = Vec::with_capacity(frames);
    for i in 0..frames {
        let t = (i as f32) / (sr as f32);
        dry_l.push((core::f32::consts::TAU * 440.0 * t).sin() * 0.7);
    }
    let mut wet_l = dry_l.clone();
    let mut wet_r = dry_l.clone();

    let mut sat = TapeSaturator::new(
        sr,
        TapeSaturatorParams {
            drive: 0.85,
            asymmetry: 0.65,
            tone: 0.15,
            output_db: 0.0,
            mix: 1.0,
        },
    );
    sat.process_stereo(&mut wet_l, &mut wet_r);
    assert!(wet_l.iter().all(|s| s.is_finite()));

    // Verify 2nd harmonic (`880 Hz`) and 3rd harmonic (`1320 Hz`) generation on steady-state window `[1200..4800)`.
    let harmonic_mag = |buf: &[f32], freq_hz: f32| -> f32 {
        let win = &buf[1_200..];
        let mut re = 0.0_f32;
        let mut im = 0.0_f32;
        for (k, &s) in win.iter().enumerate() {
            let ang = core::f32::consts::TAU * freq_hz * ((k as f32) / (sr as f32));
            re += s * ang.cos();
            im += s * ang.sin();
        }
        2.0 * (re * re + im * im).sqrt() / (win.len() as f32)
    };

    let dry_h2 = harmonic_mag(&dry_l, 880.0);
    let wet_h2 = harmonic_mag(&wet_l, 880.0);
    let wet_h3 = harmonic_mag(&wet_l, 1_320.0);
    assert!(dry_h2 < 1.0e-4);
    assert!(
        wet_h2 > 0.015 && wet_h3 > 0.03,
        "asymmetric 2x-oversampled TapeSaturator must generate measurable 2nd ({wet_h2}) and 3rd ({wet_h3}) harmonics"
    );

    let mean_dc: f32 = wet_l[1_200..].iter().sum::<f32>() / ((frames - 1_200) as f32);
    assert!(
        mean_dc.abs() < 0.025,
        "DC blocker must prevent asymmetric DC offset buildup, got mean_dc={mean_dc}"
    );
}

#[test]
fn isor_loop_custom_buffer_boundary_crossfade_is_click_free_and_tempo_locked() {
    // Construct a custom buffer with sharp disparity between start and end (`+0.8` -> `-0.8` ramp)
    // that would click harshly (`delta = 1.6`) on wrap without overlap boundary crossfading!
    let sr = 48_000_u32;
    let buf_len = 2_400usize;
    let mut left = Vec::with_capacity(buf_len);
    let mut right = Vec::with_capacity(buf_len);
    for i in 0..buf_len {
        let norm = (i as f32) / ((buf_len - 1) as f32);
        let v = 0.8 - 1.6 * norm;
        left.push(v);
        right.push(v);
    }
    let custom_buf = LoopAudioBuffer::from_stereo(left, right, sr);
    let mut player = IsorLoop::new(
        sr,
        176.0, // 2x `source_bpm` (88.0) -> plays at 2.0x speed, wrapping multiple times in 4,096 frames!
        custom_buf,
        IsorLoopParams {
            source_bpm: 88.0,
            start_norm: 0.10,
            end_norm: 0.90,
            pitch_semi: 0.0,
            fade_ms: 8.0,
            lpf_hz: 20_000.0,
            hpf_hz: 20.0,
            width: 1.0,
            level_db: 0.0,
        },
    );

    player.note_on(0, 60, 127, true);
    let mut out_l = vec![0.0_f32; 4_096];
    let mut out_r = vec![0.0_f32; 4_096];
    player.render_stereo_into(&mut out_l, &mut out_r);

    let mut max_step = 0.0_f32;
    for i in 64..out_l.len() {
        max_step = max_step.max((out_l[i] - out_l[i - 1]).abs());
    }
    assert!(
        max_step < 0.06,
        "IsorLoop overlap crossfade must eliminate wrap-around step discontinuity (max_step={max_step})"
    );
}

#[test]
fn topological_sidechain_renders_higher_index_source_before_lower_index_destination_and_preserves_meter_indices()
 {
    let sr = 48_000;

    // Track 0 (`trk_bass`, index 0!) taps sidechain from Track 2 (`trk_kick`, index 2!).
    // Track 1 (`trk_silent_mid`, index 1) sits in the middle with no notes.
    let build_scene = |kick_muted: bool, use_comp_fx: bool| -> SessionViewSnapshot {
        let mut bass_fx = Vec::new();
        if use_comp_fx {
            let mut comp = RackFxSpec::core(
                DeviceId::new("fx_sc").expect("id"),
                CoreFxKind::SidechainComp,
                true,
            )
            .expect("comp");
            comp.params.insert("threshold_db".to_owned(), -32.0);
            comp.params.insert("ratio".to_owned(), 12.0);
            comp.params.insert("attack_ms".to_owned(), 0.5);
            comp.params.insert("release_ms".to_owned(), 120.0);
            comp.params.insert("knee_db".to_owned(), 0.0);
            comp.params.insert("use_sidechain".to_owned(), 1.0);
            bass_fx.push(comp);
        }

        let mut poly_inst = RackInstrumentSpec::core(CoreInstrumentKind::Poly);
        poly_inst.params.insert("amp_attack_ms".to_owned(), 0.5);
        poly_inst.params.insert("amp_sustain".to_owned(), 1.0);
        let bass_rack = CoreRackSpec::new(poly_inst, bass_fx, Vec::new()).expect("bass rack");

        let mut trk_bass = TrackSnapshot::new(
            TrackId::new("trk_bass").expect("id"),
            "Bass",
            TrackKind::Midi,
        )
        .expect("track");
        trk_bass.sidechain = Some(
            SidechainRoute::new(TrackId::new("trk_kick").expect("id"), -18.0, 120.0)
                .expect("route"),
        );
        trk_bass.rack = Some(Arc::new(bass_rack));
        trk_bass.clips = Arc::from([build_note_clip("clip_bass", &[(41, 0, 1_920, 115)], 1)]);

        let trk_mid =
            TrackSnapshot::new(TrackId::new("trk_mid").expect("id"), "Mid", TrackKind::Midi)
                .expect("track");

        let mut trk_kick = TrackSnapshot::new(
            TrackId::new("trk_kick").expect("id"),
            "Kick",
            TrackKind::Midi,
        )
        .expect("track");
        trk_kick.mute = kick_muted;
        trk_kick.gain_db = 6.0;
        trk_kick.rack = Some(Arc::new(
            CoreRackSpec::new(
                RackInstrumentSpec::core(CoreInstrumentKind::Drum),
                Vec::new(),
                Vec::new(),
            )
            .expect("kick rack"),
        ));
        trk_kick.clips = Arc::from([build_note_clip("clip_kick", &[(36, 0, 480, 127)], 1)]);

        let mut snap = SessionViewSnapshot::default();
        snap.transport.bpm = 120.0;
        snap.transport.is_playing = true;
        snap.tracks = Arc::from([Arc::new(trk_bass), Arc::new(trk_mid), Arc::new(trk_kick)]);
        snap
    };

    for use_comp_fx in [true, false] {
        let snap_no_kick = build_scene(true, use_comp_fx);
        let snap_with_kick = build_scene(false, use_comp_fx);

        let compiled = GraphCompiler::compile(&snap_with_kick, sr).expect("compile topological");
        let pos_kick = compiled
            .execution_order
            .iter()
            .position(|&i| i == 2)
            .expect("kick in order");
        let pos_bass = compiled
            .execution_order
            .iter()
            .position(|&i| i == 0)
            .expect("bass in order");
        assert!(
            pos_kick < pos_bass,
            "source track index 2 must execute before destination track index 0: {:?}",
            compiled.execution_order
        );

        // Render a single first block (`1,024` frames = block 0!) and inspect ORIGINAL track meters!
        let mut bounce_dry =
            OfflineBounce::from_snapshots(&snap_no_kick, None, AbSlot::OriginalA, sr)
                .expect("dry bounce");
        let mut bounce_ducked =
            OfflineBounce::from_snapshots(&snap_with_kick, None, AbSlot::OriginalA, sr)
                .expect("ducked bounce");

        let mut buf_a = vec![0.0_f32; 1_024 * 2];
        let mut buf_b = vec![0.0_f32; 1_024 * 2];
        bounce_dry.process_interleaved(&mut buf_a, 2);
        bounce_ducked.process_interleaved(&mut buf_b, 2);

        let mut meters_dry = [StereoPeakRms::SILENCE; 3];
        let mut meters_ducked = [StereoPeakRms::SILENCE; 3];
        bounce_dry
            .telemetry_reader()
            .read_track_meters(&mut meters_dry);
        bounce_ducked
            .telemetry_reader()
            .read_track_meters(&mut meters_ducked);

        // Original session index invariants:
        // [0] = trk_bass (audible, ducked on block 0!), [1] = trk_mid (silent), [2] = trk_kick (audible when unmuted).
        assert_eq!(
            meters_ducked[1],
            StereoPeakRms::SILENCE,
            "track[1] is silent"
        );
        assert!(
            meters_ducked[2].peak_l > 0.1,
            "track[2] meter must reflect trk_kick at original index 2"
        );
        assert!(
            meters_ducked[0].rms_l < meters_dry[0].rms_l * 0.82,
            "track[0] (use_comp_fx={use_comp_fx}) must duck on block 0 from track[2]: dry_rms={}, ducked_rms={}",
            meters_dry[0].rms_l,
            meters_ducked[0].rms_l
        );
    }

    // Verify multi-hop sidechain cycle (`A -> B -> A`) is rejected cleanly by `GraphCompiler::compile`.
    let mut trk_a =
        TrackSnapshot::new(TrackId::new("trk_a").expect("id"), "A", TrackKind::Midi).expect("a");
    let mut trk_b =
        TrackSnapshot::new(TrackId::new("trk_b").expect("id"), "B", TrackKind::Midi).expect("b");
    trk_a.sidechain =
        Some(SidechainRoute::new(TrackId::new("trk_b").expect("id"), -6.0, 100.0).expect("a<-b"));
    trk_b.sidechain =
        Some(SidechainRoute::new(TrackId::new("trk_a").expect("id"), -6.0, 100.0).expect("b<-a"));
    let cyclic_snap = SessionViewSnapshot {
        tracks: Arc::from([Arc::new(trk_a), Arc::new(trk_b)]),
        ..SessionViewSnapshot::default()
    };
    let err = GraphCompiler::compile(&cyclic_snap, sr).expect_err("cycle must fail");
    assert!(
        matches!(
            err,
            EngineError::Format(FormatError::CyclicSidechain { .. })
        ),
        "expected CyclicSidechain error, got {err:?}"
    );
}

#[test]
fn delay_sync_divisions_and_live_midi_hot_swap_preserve_held_voices_across_reorder() {
    let sr = 48_000;

    // 1. Exercise all 3 `DelaySyncDivision` subdivisions (`1/4`, `1/8D`, `1/16`) on `ChorusDelay`.
    for div in DelaySyncDivision::ALL {
        let mut delay_fx = RackFxSpec::core(
            DeviceId::new("fx_delay").expect("id"),
            CoreFxKind::ChorusDelay,
            true,
        )
        .expect("delay");
        delay_fx
            .params
            .insert("note_div".to_owned(), div.to_param_value());
        delay_fx.params.insert("mix".to_owned(), 0.5);
        let rack = CoreRackSpec::new(
            RackInstrumentSpec::core(CoreInstrumentKind::Poly),
            vec![delay_fx],
            Vec::new(),
        )
        .expect("rack");
        let mut trk =
            TrackSnapshot::new(TrackId::new("trk_d").expect("id"), "Delay", TrackKind::Midi)
                .expect("track");
        trk.rack = Some(Arc::new(rack));
        trk.clips = Arc::from([build_note_clip("clip_d", &[(60, 0, 240, 100)], 1)]);
        let snap = SessionViewSnapshot {
            tracks: Arc::from([Arc::new(trk)]),
            ..SessionViewSnapshot::default()
        };
        let out = OfflineBounce::render_snapshot_stereo(&snap, sr, 2_048).expect("render delay");
        assert!(out.iter().all(|s| s.is_finite()));
    }

    // 2. Live MIDI held note preserved across graph hot-swap EVEN when track index moves (`0 -> 1`)!
    let poly_rack = Arc::new(
        CoreRackSpec::new(
            RackInstrumentSpec::core(CoreInstrumentKind::Poly),
            Vec::new(),
            Vec::new(),
        )
        .expect("poly rack"),
    );
    let mut trk_lead = TrackSnapshot::new(
        TrackId::new("trk_lead").expect("id"),
        "Lead",
        TrackKind::Midi,
    )
    .expect("lead");
    trk_lead.rack = Some(Arc::clone(&poly_rack));

    let trk_extra = TrackSnapshot::new(
        TrackId::new("trk_extra").expect("id"),
        "Extra",
        TrackKind::Midi,
    )
    .expect("extra");

    let snap1 = SessionViewSnapshot {
        tracks: Arc::from([Arc::new(trk_lead.clone())]),
        ..SessionViewSnapshot::default()
    };

    // Reorder `trk_lead` to index 1 in `snap2` while tweaking gain!
    trk_lead.gain_db = -1.0;
    let snap2 = SessionViewSnapshot {
        tracks: Arc::from([Arc::new(trk_extra), Arc::new(trk_lead)]),
        ..SessionViewSnapshot::default()
    };

    let mut bounce =
        OfflineBounce::from_snapshots(&snap1, None, AbSlot::OriginalA, sr).expect("bounce");
    let note_on =
        LiveMidiMessage::note_on(MidiChannel::CH1, Pitch::CONCERT_A4, 110).expect("note on");
    bounce
        .send_live_midi_rt(RtMidiEvent {
            message: note_on,
            target_track_index: Some(0),
            source: LiveMidiSource::ComputerKeyboard,
            sample_offset: 0,
        })
        .expect("send live note");

    let mut buf = vec![0.0_f32; 512 * 2];
    bounce.process_interleaved(&mut buf, 2);
    assert!(bounce.telemetry().master_meter().peak_l > 0.01);

    // Hot-swap `snap2` without sending another NoteOn -> `trk_lead` (now at index 1) keeps sounding!
    let g2 = GraphCompiler::compile(&snap2, sr).expect("compile g2");
    bounce
        .push_graph_update(isor_engine::GraphUpdate {
            slot_a: g2,
            slot_b: None,
            active_slot: AbSlot::OriginalA,
        })
        .expect("push g2");
    bounce.process_interleaved(&mut buf, 2);

    let mut meters = [StereoPeakRms::SILENCE; 2];
    bounce.telemetry_reader().read_track_meters(&mut meters);
    assert!(
        meters[1].peak_l > 0.01,
        "held live MIDI voice must migrate to trk_lead's new index 1 on hot-swap, got {:?}",
        meters[1]
    );
}

fn encode_test_mono_wav_i16(sample_rate: u32, samples: &[f32]) -> Vec<u8> {
    let channels: u16 = 1;
    let bits_per_sample: u16 = 16;
    let block_align: u16 = channels * (bits_per_sample / 8);
    let byte_rate: u32 = sample_rate * u32::from(block_align);
    let data_bytes: u32 = (samples.len() * usize::from(block_align)) as u32;
    let riff_size: u32 = 36 + data_bytes;

    let mut out = Vec::with_capacity((44 + data_bytes) as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16_u32.to_le_bytes());
    out.extend_from_slice(&1_u16.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits_per_sample.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());

    for &s in samples {
        let clamped = s.clamp(-1.0, 1.0);
        let q = (clamped * 32_767.0).round() as i16;
        out.extend_from_slice(&q.to_le_bytes());
    }
    out
}

fn count_zero_crossings(interleaved_stereo: &[f32]) -> usize {
    let mut crossings = 0usize;
    let mut prev = 0.0_f32;
    for (idx, &[l, _]) in interleaved_stereo.as_chunks::<2>().0.iter().enumerate() {
        if idx > 0 && ((prev < 0.0 && l >= 0.0) || (prev > 0.0 && l <= 0.0)) {
            crossings += 1;
        }
        prev = l;
    }
    crossings
}

#[test]
fn drum_custom_pad_override_plays_custom_pcm_and_falls_back_to_default_kit() {
    use isor_protocol::DrumPadBinding;
    use std::time::{SystemTime, UNIX_EPOCH};

    let sr = 48_000_u32;
    let src_sr = 44_100_u32;

    // Synthesize a distinct 44.1 kHz 1,200 Hz sine burst WAV on disk to prove decoding + resampling
    // (`44.1 kHz -> 48 kHz`) and unmistakable sonic contrast against the default low-end kick.
    let wav_frames = (src_sr / 4) as usize; // 250 ms
    let tone_samples: Vec<f32> = (0..wav_frames)
        .map(|i| {
            let t = (i as f32) / (src_sr as f32);
            (core::f32::consts::TAU * 1_200.0 * t).sin() * 0.85
        })
        .collect();
    let wav_bytes = encode_test_mono_wav_i16(src_sr, &tone_samples);

    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let temp_dir = std::env::temp_dir().join(format!(
        "isor_engine_custom_pad_{}_{}",
        std::process::id(),
        unique
    ));
    std::fs::create_dir_all(&temp_dir).expect("create temp dir");
    let custom_wav_path = temp_dir.join("custom_kick_1200hz.wav");
    let corrupt_wav_path = temp_dir.join("corrupt_rim.wav");
    let missing_wav_path = temp_dir.join("does_not_exist.wav");
    std::fs::write(&custom_wav_path, &wav_bytes).expect("write valid wav");
    std::fs::write(&corrupt_wav_path, b"not a valid riff wav file").expect("write corrupt wav");

    let build_drum_snap = |midi_note: u8, custom_pads: BTreeMap<u8, DrumPadBinding>| {
        let mut inst = RackInstrumentSpec::core(CoreInstrumentKind::Drum);
        inst.drum_pad_samples = custom_pads;
        let rack = CoreRackSpec::new(inst, Vec::new(), Vec::new()).expect("drum rack");
        let mut trk = TrackSnapshot::new(
            TrackId::new("trk_drums").expect("id"),
            "Custom Kit",
            TrackKind::Midi,
        )
        .expect("track");
        trk.register_hint = Some(Arc::from("percussion"));
        trk.rack = Some(Arc::new(rack));
        trk.clips = Arc::from([build_note_clip("clip_hit", &[(midi_note, 0, 480, 118)], 1)]);

        let mut snap = SessionViewSnapshot::default();
        snap.transport.bpm = 120.0;
        snap.transport.is_playing = true;
        snap.tracks = Arc::from([Arc::new(trk)]);
        snap
    };

    let mut pad_overrides = BTreeMap::new();
    pad_overrides.insert(
        0,
        DrumPadBinding::new(
            0,
            custom_wav_path.to_string_lossy().as_ref(),
            Some(Arc::from("1200Hz Kick")),
            None,
        )
        .expect("pad 0 binding"),
    );
    pad_overrides.insert(
        1,
        DrumPadBinding::new(
            1,
            corrupt_wav_path.to_string_lossy().as_ref(),
            Some(Arc::from("Corrupt Rim")),
            None,
        )
        .expect("pad 1 binding"),
    );
    pad_overrides.insert(
        3,
        DrumPadBinding::new(
            3,
            missing_wav_path.to_string_lossy().as_ref(),
            Some(Arc::from("Missing Clap")),
            None,
        )
        .expect("pad 3 binding"),
    );

    let render_frames = 4_096;

    // 1. Pad 0 (MIDI 36): custom 1200 Hz WAV vs default synthesized kick.
    let default_kick = OfflineBounce::render_snapshot_stereo(
        &build_drum_snap(36, BTreeMap::new()),
        sr,
        render_frames,
    )
    .expect("render default kick");
    let custom_kick = OfflineBounce::render_snapshot_stereo(
        &build_drum_snap(36, pad_overrides.clone()),
        sr,
        render_frames,
    )
    .expect("render custom kick");

    assert!(custom_kick.iter().all(|s| s.is_finite()));
    let custom_peak = custom_kick.iter().fold(0.0_f32, |acc, &s| acc.max(s.abs()));
    assert!(
        custom_peak > 0.1,
        "custom pad 0 WAV must render audible output, got peak={custom_peak}"
    );
    let max_kick_diff = default_kick
        .iter()
        .zip(custom_kick.iter())
        .fold(0.0_f32, |acc, (&a, &b)| acc.max((a - b).abs()));
    assert!(
        max_kick_diff > 0.15,
        "custom pad 0 WAV must differ measurably from default synthesized kick (max_diff={max_kick_diff})"
    );
    let custom_zc = count_zero_crossings(&custom_kick);
    let default_zc = count_zero_crossings(&default_kick);
    assert!(
        custom_zc > default_zc + 80,
        "resampled 1200 Hz custom pad should have far more zero crossings ({custom_zc}) than default low-end kick ({default_zc})"
    );

    // 2. Unassigned Pad 2 (MIDI 38 Snare): must match `default_studio_drum_kit()` sample-for-sample.
    let default_snare = OfflineBounce::render_snapshot_stereo(
        &build_drum_snap(38, BTreeMap::new()),
        sr,
        render_frames,
    )
    .expect("render default snare");
    let custom_kit_snare = OfflineBounce::render_snapshot_stereo(
        &build_drum_snap(38, pad_overrides.clone()),
        sr,
        render_frames,
    )
    .expect("render unassigned snare");
    let max_snare_diff = default_snare
        .iter()
        .zip(custom_kit_snare.iter())
        .fold(0.0_f32, |acc, (&a, &b)| acc.max((a - b).abs()));
    assert!(
        max_snare_diff < 1e-6,
        "unassigned pad 2 must fall back identically to default studio drum kit (diff={max_snare_diff})"
    );

    // 3. Corrupt Pad 1 (MIDI 37 Rim) & Missing Pad 3 (MIDI 39 Clap): graceful fallback without error/panic.
    let default_rim = OfflineBounce::render_snapshot_stereo(
        &build_drum_snap(37, BTreeMap::new()),
        sr,
        render_frames,
    )
    .expect("render default rim");
    let corrupt_rim = OfflineBounce::render_snapshot_stereo(
        &build_drum_snap(37, pad_overrides.clone()),
        sr,
        render_frames,
    )
    .expect("render corrupt fallback rim");
    let max_rim_diff = default_rim
        .iter()
        .zip(corrupt_rim.iter())
        .fold(0.0_f32, |acc, (&a, &b)| acc.max((a - b).abs()));
    assert!(
        max_rim_diff < 1e-6,
        "corrupt custom pad file must fall back cleanly to default kit (diff={max_rim_diff})"
    );

    let default_clap = OfflineBounce::render_snapshot_stereo(
        &build_drum_snap(39, BTreeMap::new()),
        sr,
        render_frames,
    )
    .expect("render default clap");
    let missing_clap = OfflineBounce::render_snapshot_stereo(
        &build_drum_snap(39, pad_overrides),
        sr,
        render_frames,
    )
    .expect("render missing fallback clap");
    let max_clap_diff = default_clap
        .iter()
        .zip(missing_clap.iter())
        .fold(0.0_f32, |acc, (&a, &b)| acc.max((a - b).abs()));
    assert!(
        max_clap_diff < 1e-6,
        "missing custom pad file must fall back cleanly to default kit (diff={max_clap_diff})"
    );

    let _ = std::fs::remove_dir_all(&temp_dir);
}

fn slice_rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f64 = samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
    (sum_sq / (samples.len() as f64)).sqrt() as f32
}

#[test]
fn resample_planar_and_decoded_buffer_sanitize_non_finite_inputs_before_rubato() {
    let sr_in = 44_100_u32;
    let sr_out = 48_000_u32;
    let frames_in = 2_205_usize; // 50 ms (> 2 FFT chunks of 1,024 frames)
    let expected_frames_out = 2_400_usize;

    let mut ch0: Vec<f32> = (0..frames_in)
        .map(|i| {
            let t = (i as f32) / (sr_in as f32);
            (std::f32::consts::TAU * 440.0 * t).sin() * 0.5
        })
        .collect();
    let mut ch1: Vec<f32> = (0..frames_in)
        .map(|i| {
            let t = (i as f32) / (sr_in as f32);
            (std::f32::consts::TAU * 660.0 * t).sin() * 0.5
        })
        .collect();

    // Inject non-finite samples inside the first 1,024-frame FFT window and second window.
    ch0[500] = f32::NAN;
    ch1[500] = f32::INFINITY;
    ch1[1_500] = f32::NEG_INFINITY;

    let resampled = resample_planar_f32(&[ch0.clone(), ch1.clone()], sr_in, sr_out)
        .expect("resample planar with NaN/Inf must succeed");
    assert_eq!(resampled.len(), 2);
    assert_eq!(resampled[0].len(), expected_frames_out);
    assert_eq!(resampled[1].len(), expected_frames_out);
    assert!(resampled[0].iter().all(|s| s.is_finite()));
    assert!(resampled[1].iter().all(|s| s.is_finite()));

    // First FFT block (~0..1024 output frames) must preserve surrounding sine energy instead of collapsing to 0.0.
    let first_block_rms_l = slice_rms(&resampled[0][..1_024]);
    let first_block_rms_r = slice_rms(&resampled[1][..1_024]);
    assert!(
        first_block_rms_l > 0.25,
        "NaN in ch0 must not collapse FFT block to silence (rms={first_block_rms_l})"
    );
    assert!(
        first_block_rms_r > 0.25,
        "Inf in ch1 must not collapse FFT block to silence (rms={first_block_rms_r})"
    );

    // Verify `resample_decoded_audio_buffer` for both mono-shared and stereo buffers.
    let mono_buf = DecodedAudioBuffer::new_mono(sr_in, ch0.clone()).expect("mono buffer");
    let (mono_l, mono_r) =
        resample_decoded_audio_buffer(&mono_buf, sr_out).expect("resample mono decoded buffer");
    assert!(Arc::ptr_eq(&mono_l, &mono_r));
    assert_eq!(mono_l.len(), expected_frames_out);
    assert!(mono_l.iter().all(|s| s.is_finite()));
    assert!(
        slice_rms(&mono_l[..1_024]) > 0.25,
        "mono decoded buffer with NaN must preserve surrounding audio"
    );

    let stereo_buf = DecodedAudioBuffer::new_stereo(sr_in, ch0, ch1).expect("stereo buffer");
    let (stereo_l, stereo_r) =
        resample_decoded_audio_buffer(&stereo_buf, sr_out).expect("resample stereo decoded buffer");
    assert_eq!(stereo_l.len(), expected_frames_out);
    assert_eq!(stereo_r.len(), expected_frames_out);
    assert!(stereo_l.iter().all(|s| s.is_finite()));
    assert!(stereo_r.iter().all(|s| s.is_finite()));
    assert!(
        slice_rms(&stereo_l[..1_024]) > 0.25 && slice_rms(&stereo_r[..1_024]) > 0.25,
        "stereo decoded buffer with NaN/Inf must preserve surrounding audio"
    );
}

#[test]
fn resample_planar_f32_rejects_mismatched_channel_lengths_on_all_paths() {
    // Mismatched with empty channel 0 on `sr_in != sr_out`.
    let err_empty_ch0 = resample_planar_f32(&[vec![], vec![0.5, 0.5]], 44_100, 48_000)
        .expect_err("empty channel 0 with non-empty channel 1 must be rejected");
    assert!(
        matches!(err_empty_ch0, EngineError::AudioDecode(ref msg) if msg.contains("mismatched")),
        "unexpected error for empty ch0 mismatch: {err_empty_ch0:?}"
    );

    // Mismatched on `sr_in == sr_out` fast path.
    let err_same_sr = resample_planar_f32(&[vec![0.5], vec![0.5, 0.5]], 48_000, 48_000)
        .expect_err("mismatched channel lengths must be rejected even when sr_in == sr_out");
    assert!(
        matches!(err_same_sr, EngineError::AudioDecode(ref msg) if msg.contains("mismatched")),
        "unexpected error for same-sr mismatch: {err_same_sr:?}"
    );

    // Mismatched with empty channel 0 on `sr_in == sr_out`.
    let err_same_sr_empty = resample_planar_f32(&[vec![], vec![0.25]], 48_000, 48_000)
        .expect_err("empty ch0 mismatch must be rejected on sr_in == sr_out");
    assert!(
        matches!(err_same_sr_empty, EngineError::AudioDecode(ref msg) if msg.contains("mismatched")),
        "unexpected error for same-sr empty ch0 mismatch: {err_same_sr_empty:?}"
    );

    // Valid empty inputs still succeed cleanly.
    assert!(
        resample_planar_f32(&[], 44_100, 48_000)
            .expect("zero channels")
            .is_empty()
    );
    assert_eq!(
        resample_planar_f32(&[vec![], vec![]], 44_100, 48_000).expect("matched empty channels"),
        vec![Vec::<f32>::new(), Vec::<f32>::new()]
    );
    assert_eq!(
        resample_planar_f32(&[vec![], vec![]], 48_000, 48_000)
            .expect("matched empty channels same sr"),
        vec![Vec::<f32>::new(), Vec::<f32>::new()]
    );
}

#[test]
fn decode_audio_file_to_mono_pcm_rejects_non_regular_files_and_allows_symlinks() {
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let temp_dir = std::env::temp_dir().join(format!(
        "isor_engine_regular_file_guard_{}_{}",
        std::process::id(),
        unique
    ));
    std::fs::create_dir_all(&temp_dir).expect("create temp dir");

    // 1. Directory must be rejected before reading.
    let dir_err = decode_audio_file_to_mono_pcm(&temp_dir, 48_000)
        .expect_err("directory must be rejected as non-regular file");
    assert!(
        matches!(dir_err, EngineError::AudioDecode(ref msg) if msg.contains("not a regular audio file")),
        "unexpected directory error: {dir_err:?}"
    );

    // 2. Character device (`/dev/zero`) must be rejected immediately without reading/OOMing.
    #[cfg(unix)]
    {
        let dev_zero = std::path::Path::new("/dev/zero");
        if dev_zero.exists() {
            let dev_err = decode_audio_file_to_mono_pcm(dev_zero, 48_000)
                .expect_err("/dev/zero must be rejected as non-regular file");
            assert!(
                matches!(dev_err, EngineError::AudioDecode(ref msg) if msg.contains("not a regular audio file")),
                "unexpected /dev/zero error: {dev_err:?}"
            );
        }

        // 3. Symlink pointing to a regular WAV file must still succeed (std::fs::metadata follows symlinks).
        let wav_path = temp_dir.join("target_kick.wav");
        let wav_samples: Vec<f32> = (0..1_024)
            .map(|i| ((i as f32) * 0.05).sin() * 0.6)
            .collect();
        std::fs::write(&wav_path, encode_test_mono_wav_i16(48_000, &wav_samples))
            .expect("write regular wav");
        let symlink_path = temp_dir.join("symlink_kick.wav");
        std::os::unix::fs::symlink(&wav_path, &symlink_path).expect("create symlink");
        let pcm = decode_audio_file_to_mono_pcm(&symlink_path, 48_000)
            .expect("symlink to regular wav must decode cleanly");
        assert_eq!(pcm.len(), 1_024);
        assert!(pcm.iter().all(|s| s.is_finite()));
    }

    let _ = std::fs::remove_dir_all(&temp_dir);
}
