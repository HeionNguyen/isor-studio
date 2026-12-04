use isor_core::{
    BarBeat, CoreError, DEFAULT_PPQ, DEFAULT_SAMPLE_RATE, MAX_PPQ, Pitch, PitchClass, RevisionId,
    SamplePos, Scale, ScaleMode, TempoMap, TempoPoint, Tick, TimeSignature, TrackId,
};
use serde::Deserialize;
use serde::de::IntoDeserializer;
use serde::de::value::{Error as DeError, MapDeserializer};

#[test]
fn exact_single_tempo_tick_barbeat_and_sample_conversions() -> Result<(), CoreError> {
    // At 120 BPM, 4/4, 960 PPQ, 48_000 Hz:
    // 1 beat = 960 ticks = 0.5s = 24_000 samples -> 1 tick = 25 samples EXACTLY.
    let map = TempoMap::new(
        120.0,
        TimeSignature::COMMON_4_4,
        DEFAULT_PPQ,
        DEFAULT_SAMPLE_RATE,
    )?;

    assert_eq!(map.tick_to_bar_beat(Tick::ZERO), BarBeat::new(1, 1, 0));
    assert_eq!(map.tick_to_sample(Tick::ZERO), SamplePos::ZERO);
    assert_eq!(map.tick_to_sample(Tick::new(1)), SamplePos::new(25));
    assert_eq!(map.tick_to_sample(Tick::new(960)), SamplePos::new(24_000));
    assert_eq!(map.tick_to_sample(Tick::new(3_840)), SamplePos::new(96_000));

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

    // Extreme bar numbers saturate cleanly without overflowing u64.
    let extreme = map.bar_beat_to_tick(BarBeat::new(u32::MAX, 4, 959))?;
    assert!(extreme.as_u64() > 0);

    assert_eq!(BarBeat::new(9, 1, 0).format_transport(960), "009.1.00");
    assert_eq!(BarBeat::new(9, 2, 480).format_transport(960), "009.2.50");
    Ok(())
}

#[test]
fn exact_fractional_bpm_and_compound_meter_conversions() -> Result<(), CoreError> {
    let sig_6_8 = TimeSignature::new(6, 8)?;
    assert_eq!(sig_6_8.numerator(), 6);
    assert_eq!(sig_6_8.denominator(), 8);
    assert_eq!(sig_6_8.ticks_per_beat(960), 480);
    assert_eq!(sig_6_8.ticks_per_bar(960), 2_880);

    let map = TempoMap::new(86.0, sig_6_8, 960, 48_000)?;
    let bar5_beat4 = BarBeat::new(5, 4, 240);
    let expected_ticks = 4 * 2_880 + 3 * 480 + 240;
    let tick = map.bar_beat_to_tick(bar5_beat4)?;
    assert_eq!(tick, Tick::new(expected_ticks));
    assert_eq!(map.tick_to_bar_beat(tick), bar5_beat4);

    let sample = map.bar_beat_to_sample(bar5_beat4)?;
    assert_eq!(map.sample_to_tick(sample), tick);
    assert_eq!(map.sample_to_bar_beat(sample), bar5_beat4);
    Ok(())
}

#[test]
fn multi_segment_tempo_and_meter_map_is_piecewise_exact() -> Result<(), CoreError> {
    let sig_4_4 = TimeSignature::COMMON_4_4;
    let sig_3_4 = TimeSignature::new(3, 4)?;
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

    assert_eq!(
        map.bar_beat_to_tick(BarBeat::new(5, 1, 0))?,
        Tick::new(15_360)
    );
    assert_eq!(
        map.bar_beat_to_sample(BarBeat::new(5, 1, 0))?,
        SamplePos::new(384_000)
    );

    let bar9_start = map.bar_beat_to_tick(BarBeat::new(9, 1, 0))?;
    assert_eq!(bar9_start, Tick::new(26_880));
    assert_eq!(map.tick_to_sample(bar9_start), SamplePos::new(960_000));
    assert_eq!(
        map.sample_to_bar_beat(SamplePos::new(960_000)),
        BarBeat::new(9, 1, 0)
    );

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

    // Regression: extreme octaves never overflow i16 or wrap into 0..=127 in debug or release.
    for out_of_range in ["C3000", "C32767", "C-3000", "G#5460", "B999999"] {
        assert!(matches!(
            Pitch::parse(out_of_range),
            Err(CoreError::InvalidMidiNote(_))
        ));
    }
    assert!(matches!(
        Pitch::parse("C999999999999999999999"),
        Err(CoreError::InvalidPitchNotation(_))
    ));
    assert!(Pitch::MIDDLE_C.transpose(i16::MIN).is_err());
    assert!(Pitch::MIDDLE_C.transpose(i16::MAX).is_err());
    assert_eq!(PitchClass::C.transpose(i16::MIN), PitchClass::E);

    let f_minor = Scale::new(PitchClass::F, ScaleMode::from_name("aeolian")?, true);
    assert!(f_minor.contains(Pitch::parse("F3")?));
    assert!(f_minor.contains(Pitch::parse("Ab3")?));
    assert!(f_minor.contains(Pitch::parse("Db4")?));
    assert!(!f_minor.contains(Pitch::parse("F#3")?));
    assert_eq!(f_minor.snap_nearest(Pitch::parse("F#3")?), Pitch::parse("F3")?);

    let trk = TrackId::new("trk_rhodes")?;
    assert_eq!(trk.as_str(), "trk_rhodes");
    assert!(TrackId::new("  bad ").is_err());
    assert!(TrackId::new("").is_err());

    let rev = RevisionId::INITIAL.next().next();
    assert_eq!(rev.as_u64(), 2);
    Ok(())
}

#[test]
fn constructor_and_deserialize_invariants_reject_malformed_inputs() -> Result<(), CoreError> {
    // TimeSignature validation & Deserialize guard
    assert!(TimeSignature::new(0, 4).is_err());
    assert!(TimeSignature::new(4, 0).is_err());
    assert!(TimeSignature::new(4, 3).is_err());

    let bad_ts = TimeSignature::deserialize(MapDeserializer::<_, DeError>::new(
        [("numerator", 0_u8), ("denominator", 0_u8)].into_iter(),
    ));
    assert!(bad_ts.is_err());

    let ok_ts = TimeSignature::deserialize(MapDeserializer::<_, DeError>::new(
        [("numerator", 6_u8), ("denominator", 8_u8)].into_iter(),
    ));
    assert_eq!(ok_ts, Ok(TimeSignature::new(6, 8)?));

    // Pitch & TrackId Deserialize guards
    let de_u8 = |v: u8| serde::de::value::U8Deserializer::<DeError>::new(v);

    assert!(Pitch::deserialize(de_u8(200)).is_err());
    assert_eq!(Pitch::deserialize(de_u8(60)), Ok(Pitch::MIDDLE_C));
    assert!(TrackId::deserialize(serde::de::value::StrDeserializer::<DeError>::new("")).is_err());
    assert!(
        TrackId::deserialize(serde::de::value::StrDeserializer::<DeError>::new(" bad ")).is_err()
    );
    assert_eq!(
        TrackId::deserialize(serde::de::value::StrDeserializer::<DeError>::new("trk_drums")),
        Ok(TrackId::new("trk_drums")?)
    );

    // TempoMap validation bounds (PPQ, sample_rate, empty points, non-zero anchor, mismatched bar, duplicates)
    assert!(TempoMap::new(120.0, TimeSignature::COMMON_4_4, MAX_PPQ + 8, 48_000).is_err());
    assert!(TempoMap::new(120.0, TimeSignature::COMMON_4_4, 960, 0).is_err());
    assert_eq!(
        TempoMap::from_points(960, 48_000, vec![]),
        Err(CoreError::EmptyTempoMap)
    );
    assert!(
        TempoMap::from_points(
            960,
            48_000,
            vec![TempoPoint {
                tick: Tick::new(960),
                bar: 1,
                bpm: 120.0,
                time_signature: TimeSignature::COMMON_4_4,
            }],
        )
        .is_err()
    );
    assert!(
        TempoMap::from_points(
            960,
            48_000,
            vec![TempoPoint {
                tick: Tick::ZERO,
                bar: 2,
                bpm: 120.0,
                time_signature: TimeSignature::COMMON_4_4,
            }],
        )
        .is_err()
    );
    assert!(
        TempoMap::from_points(
            960,
            48_000,
            vec![
                TempoPoint {
                    tick: Tick::ZERO,
                    bar: 1,
                    bpm: 120.0,
                    time_signature: TimeSignature::COMMON_4_4,
                },
                TempoPoint {
                    tick: Tick::new(3_840),
                    bar: 9,
                    bpm: 100.0,
                    time_signature: TimeSignature::COMMON_4_4,
                },
            ],
        )
        .is_err()
    );
    assert!(
        TempoMap::from_points(
            960,
            48_000,
            vec![
                TempoPoint {
                    tick: Tick::ZERO,
                    bar: 1,
                    bpm: 120.0,
                    time_signature: TimeSignature::COMMON_4_4,
                },
                TempoPoint {
                    tick: Tick::ZERO,
                    bar: 1,
                    bpm: 90.0,
                    time_signature: TimeSignature::COMMON_4_4,
                },
            ],
        )
        .is_err()
    );

    // TempoMap Deserialize guard rejects malformed maps (empty points, sample_rate=0) via #[serde(try_from)]
    #[derive(Clone)]
    enum MapField {
        U32(u32),
        EmptySeq,
    }
    impl<'de> IntoDeserializer<'de, DeError> for MapField {
        type Deserializer = MapFieldDe;
        fn into_deserializer(self) -> Self::Deserializer {
            MapFieldDe(self)
        }
    }
    struct MapFieldDe(MapField);
    impl<'de> serde::Deserializer<'de> for MapFieldDe {
        type Error = DeError;
        fn deserialize_any<V: serde::de::Visitor<'de>>(
            self,
            visitor: V,
        ) -> Result<V::Value, Self::Error> {
            match self.0 {
                MapField::U32(n) => visitor.visit_u32(n),
                MapField::EmptySeq => {
                    visitor.visit_seq(serde::de::value::SeqDeserializer::new(std::iter::empty::<u8>()))
                }
            }
        }
        serde::forward_to_deserialize_any! {
            bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
            bytes byte_buf option unit unit_struct newtype_struct seq tuple
            tuple_struct map struct enum identifier ignored_any
        }
    }

    let empty_points_de = TempoMap::deserialize(MapDeserializer::<_, DeError>::new(
        [
            ("ppq", MapField::U32(960)),
            ("sample_rate", MapField::U32(48_000)),
            ("points", MapField::EmptySeq),
        ]
        .into_iter(),
    ));
    assert!(empty_points_de.is_err());

    let zero_sr_de = TempoMap::deserialize(MapDeserializer::<_, DeError>::new(
        [
            ("ppq", MapField::U32(960)),
            ("sample_rate", MapField::U32(0)),
            ("points", MapField::EmptySeq),
        ]
        .into_iter(),
    ));
    assert!(zero_sr_de.is_err());

    let n1 = isor_core::NoteId::FIRST;
    assert_eq!(n1.as_u64(), 1);
    assert_eq!(n1.next(), isor_core::NoteId::new(2));
    assert_eq!(n1.to_string(), "note-1");

    Ok(())
}
