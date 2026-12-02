use isor_core::{
    BarBeat, CoreError, DEFAULT_PPQ, DEFAULT_SAMPLE_RATE, Pitch, PitchClass, RevisionId, SamplePos,
    Scale, ScaleMode, TempoMap, TempoPoint, Tick, TimeSignature, TrackId,
};

#[test]
fn exact_single_tempo_tick_barbeat_and_sample_conversions() -> Result<(), CoreError> {
    // At 120 BPM, 4/4, 960 PPQ, 48_000 Hz:
    // 1 beat = 960 ticks = 0.5s = 24_000 samples -> 1 tick = 25 samples EXACTLY.
    let map = TempoMap::new(120.0, TimeSignature::COMMON_4_4, DEFAULT_PPQ, DEFAULT_SAMPLE_RATE)?;

    assert_eq!(map.tick_to_bar_beat(Tick::ZERO), BarBeat::new(1, 1, 0));
    assert_eq!(map.tick_to_sample(Tick::ZERO), SamplePos::ZERO);
    assert_eq!(map.tick_to_sample(Tick::new(1)), SamplePos::new(25));
    assert_eq!(map.tick_to_sample(Tick::new(960)), SamplePos::new(24_000));
    assert_eq!(map.tick_to_sample(Tick::new(3_840)), SamplePos::new(96_000));

    // Exact round-trip across bars, beats, and sub-beat ticks.
    for bar in [1_u32, 2, 5, 9, 17, 129] {
        for beat in 1_u8..=4 {
            for sub_tick in [0_u32, 1, 120, 240, 479, 480, 720, 959] {
                let bb = BarBeat::new(bar, beat, sub_tick);
                let tick = map.bar_beat_to_tick(bb)?;
                assert_eq!(map.tick_to_bar_beat(tick), bb);

                let sample = map.tick_to_sample(tick);
                assert_eq!(sample.as_u64(), tick.as_u64() * 25);
                assert_eq!(map.sample_to_tick(sample), tick);
                assert_eq!(map.sample_to_bar_beat(sample), bb);
            }
        }
    }

    assert_eq!(BarBeat::new(9, 1, 0).format_transport(960), "009.1.00");
    assert_eq!(BarBeat::new(9, 2, 480).format_transport(960), "009.2.50");
    Ok(())
}

#[test]
fn exact_fractional_bpm_and_compound_meter_conversions() -> Result<(), CoreError> {
    // 86.00 BPM Lo-Fi project in 6/8 at 48kHz, 960 PPQ:
    // 6/8 has ticks_per_beat = (960 * 4) / 8 = 480, ticks_per_bar = 2880.
    let sig_6_8 = TimeSignature::new(6, 8)?;
    assert_eq!(sig_6_8.ticks_per_beat(960), 480);
    assert_eq!(sig_6_8.ticks_per_bar(960), 2_880);

    let map = TempoMap::new(86.0, sig_6_8, 960, 48_000)?;
    let bar5_beat4 = BarBeat::new(5, 4, 240);
    let expected_ticks = 4 * 2_880 + 3 * 480 + 240;
    let tick = map.bar_beat_to_tick(bar5_beat4)?;
    assert_eq!(tick, Tick::new(expected_ticks));
    assert_eq!(map.tick_to_bar_beat(tick), bar5_beat4);

    // Sample -> Tick -> BarBeat round-trip within <= 0 ticks at 48kHz (50 samples/tick > 1).
    let sample = map.bar_beat_to_sample(bar5_beat4)?;
    assert_eq!(map.sample_to_tick(sample), tick);
    assert_eq!(map.sample_to_bar_beat(sample), bar5_beat4);
    Ok(())
}

#[test]
fn multi_segment_tempo_and_meter_map_is_piecewise_exact() -> Result<(), CoreError> {
    let sig_4_4 = TimeSignature::COMMON_4_4;
    let sig_3_4 = TimeSignature::new(3, 4)?;
    // Bars 1..5 (4 bars of 4/4 = 15,360 ticks) at 120 BPM (= 8.0s = 384,000 samples)
    // Bars 5..9 (4 bars of 3/4 = 11,520 ticks) at 60 BPM (= 12.0s = 576,000 samples)
    let map = TempoMap::from_points(
        960,
        48_000,
        vec![
            TempoPoint {
                tick: Tick::ZERO,
                bar: 1,
                bpm: 120.0,
                time_signature: sig_4_4,
            },
            TempoPoint {
                tick: Tick::new(15_360),
                bar: 5,
                bpm: 60.0,
                time_signature: sig_3_4,
            },
        ],
    )?;

    assert_eq!(map.bar_beat_to_tick(BarBeat::new(5, 1, 0))?, Tick::new(15_360));
    assert_eq!(map.bar_beat_to_sample(BarBeat::new(5, 1, 0))?, SamplePos::new(384_000));

    let bar9_start = map.bar_beat_to_tick(BarBeat::new(9, 1, 0))?;
    assert_eq!(bar9_start, Tick::new(26_880));
    assert_eq!(map.tick_to_sample(bar9_start), SamplePos::new(960_000));
    assert_eq!(map.sample_to_bar_beat(SamplePos::new(960_000)), BarBeat::new(9, 1, 0));

    // Reject out-of-range beat 4 in 3/4 section.
    let invalid = map.bar_beat_to_tick(BarBeat::new(6, 4, 0));
    assert!(matches!(invalid, Err(CoreError::InvalidBarBeat { .. })));
    Ok(())
}

#[test]
fn pitch_scale_and_identifier_invariants() -> Result<(), CoreError> {
    let kick = Pitch::parse("C1")?;
    let snare = Pitch::parse("D1")?;
    let chh = Pitch::parse("F#1")?;
    let middle_c = Pitch::parse("C4")?;
    let a4 = Pitch::parse("A4")?;
    let ab3 = Pitch::parse("Ab3")?;

    assert_eq!(kick.midi(), 24);
    assert_eq!(snare.midi(), 26);
    assert_eq!(chh.midi(), 30);
    assert_eq!(middle_c, Pitch::MIDDLE_C);
    assert!((a4.frequency_hz() - 440.0).abs() < 1e-12);
    assert_eq!(ab3.pitch_class(), PitchClass::Gs);
    assert_eq!(ab3.octave(), 3);

    // F Aeolian (F natural minor): F, G, Ab, Bb, C, Db, Eb.
    let f_minor = Scale::new(PitchClass::F, ScaleMode::from_name("aeolian")?, true);
    assert!(f_minor.contains(Pitch::parse("F3")?));
    assert!(f_minor.contains(Pitch::parse("Ab3")?));
    assert!(f_minor.contains(Pitch::parse("Db4")?));
    assert!(!f_minor.contains(Pitch::parse("F#3")?));
    assert_eq!(f_minor.snap_nearest(Pitch::parse("F#3")?), Pitch::parse("F3")?);

    let trk = TrackId::new("trk_rhodes")?;
    assert_eq!(trk.as_str(), "trk_rhodes");
    assert!(TrackId::new("  bad ").is_err());

    let rev = RevisionId::INITIAL.next().next();
    assert_eq!(rev.as_u64(), 2);
    Ok(())
}
