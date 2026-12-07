//! Starter demo session factory (`"Midnight Core Showcase"`) for `isor-app` and integration verification.

use std::collections::BTreeMap;
use std::sync::Arc;

use isor_core::{
    BarBeat, DEFAULT_PPQ, DeviceId, PitchClass, Scale, ScaleMode, SectionId, TimeSignature, TrackId,
};
use isor_protocol::{
    ChordEvent, CoreFxKind, CoreInstrumentKind, CoreRackSpec, DEFAULT_CORE_MACRO_LABELS,
    DelaySyncDivision, LoopRange, MacroBinding, MacroTargetDevice, MacroTargetRef,
    MasterBusSnapshot, RACKS_DIR, RackFxSpec, RackInstrumentKind, RackInstrumentSpec, SCORES_DIR,
    SidechainRoute, SongSection, TrackKind,
};

use crate::error::SessionError;
use crate::state::{SessionState, TrackState};

const DRUMS_SCORE_DSL: &str = r#"@isor-score v1
groove = "boombap-swing-58"
humanize = { timing_ms = 5.0, velocity_pct = 10.0, amount = 0.65, seed = 42 }

[clip "boombap_groove" bars=1..5 loop_bars=2]
grid res=1/16 {
  kick2 (C2):  X... .... ..x. X... | X... .... .x.. X..g
  snare2 (D2): .... X... .... X... | .... X..g .... X...
  chh2 (F#2):  x.g. x.g. x.g. x.g. | x.g. x.g. x.g. x...
  ohh2 (A#2):  .... ..o. .... .... | .... .... .... ..o.
}
"#;

const KEYS_SCORE_DSL: &str = r#"@isor-score v1
groove = "neo-soul-laidback"
humanize = { timing_ms = 7.0, velocity_pct = 12.0, strum_ms = 16.0, amount = 0.6, seed = 108 }

[clip "rhodes_chords" bars=1..5]
voicing {
  1.1 : [F3 G#3 C4 D#4 G4] * 3.75 @84
  2.1 : [C#3 F3 G#3 C4] * 3.75 @80
  3.1 : [C3 G3 A#3 D#4] * 3.75 @78
  4.1 : [C3 E3 A#3 C#4] * 3.75 @82
}
"#;

const BASS_SCORE_DSL: &str = r#"@isor-score v1
groove = "boombap-swing-58"
humanize = { timing_ms = 4.0, velocity_pct = 8.0, amount = 0.5, seed = 77 }

[clip "sub_bassline" bars=1..5]
notes {
  bar 1: F1:1.0:1.5@108 C2:2.5:0.5@92 F1:3.0:1.75@104
  bar 2: C#2:1.0:2.0@104 G#1:3.0:1.75@98
  bar 3: C2:1.0:2.0@102 G1:3.0:1.75@96
  bar 4: C2:1.0:2.5@106 G1:3.5:0.5@94 C2:4.0:0.75@100
}
"#;

const ATMOS_SCORE_DSL: &str = r#"@isor-score v1

[clip "midnight_loop" bars=1..5]
notes {
  bar 1: C4:1.0:4.0@96
  bar 2: C4:1.0:4.0@94
  bar 3: C4:1.0:4.0@96
  bar 4: C4:1.0:4.0@94
}
"#;

/// Constructs the 4-track `"Midnight Core Showcase"` starter session (`88.0 BPM`, `4/4`, `F Aeolian`)
/// exercising all 4 Core Instruments, all 5 Core FX, 8-Knob Smart Macro bindings, sidechain compression,
/// and compiled `IsorScore v1` MIDI clips ready for immediate playback and `0`-byte-drift `.isor/` persistence.
pub fn build_demo_core_rack_session(sample_rate: u32) -> Result<SessionState, SessionError> {
    let sr = sample_rate.max(1);
    let scale = Scale::new(PitchClass::F, ScaleMode::Aeolian, true);
    let master = MasterBusSnapshot::new(0.0, -1.0)?;

    let sections = vec![
        SongSection::new(SectionId::new("sec_intro")?, "Intro", 1, 4, "#4F6D7A")?,
        SongSection::new(
            SectionId::new("sec_groove")?,
            "Midnight Groove",
            5,
            4,
            "#56A3A6",
        )?,
    ];

    let chords = vec![
        ChordEvent::new(BarBeat::new(1, 1, 0), "Fm9")?,
        ChordEvent::new(BarBeat::new(2, 1, 0), "DbMaj7")?,
        ChordEvent::new(BarBeat::new(3, 1, 0), "Cm7")?,
        ChordEvent::new(BarBeat::new(4, 1, 0), "C7b9")?,
        ChordEvent::new(BarBeat::new(5, 1, 0), "Fm9")?,
        ChordEvent::new(BarBeat::new(6, 1, 0), "DbMaj7")?,
        ChordEvent::new(BarBeat::new(7, 1, 0), "Bbm7")?,
        ChordEvent::new(BarBeat::new(8, 1, 0), "C7b9")?,
    ];

    let drums_id = TrackId::new("trk_drums")?;
    let keys_id = TrackId::new("trk_keys")?;
    let bass_id = TrackId::new("trk_bass")?;
    let atmos_id = TrackId::new("trk_atmos")?;

    let mut trk_drums = TrackState::new(drums_id.clone(), "BoomBap Kit", TrackKind::Midi)?;
    trk_drums.gain_db = -2.0;
    trk_drums.pan = 0.0;
    trk_drums.hpf_hz = Some(26.0);
    trk_drums.register_hint = Some(Arc::from("percussion"));
    trk_drums.score_file = Some(Arc::from(format!("{SCORES_DIR}/{drums_id}.score")));
    trk_drums.rack_file = Some(Arc::from(format!("{RACKS_DIR}/{drums_id}.rack.toml")));
    trk_drums.rack = Some(Arc::new(build_demo_drums_rack()?));

    let mut trk_keys = TrackState::new(keys_id.clone(), "Suitcase Rhodes", TrackKind::Midi)?;
    trk_keys.gain_db = -4.0;
    trk_keys.pan = -0.10;
    trk_keys.hpf_hz = Some(110.0);
    trk_keys.register_hint = Some(Arc::from("C3..C5"));
    trk_keys.score_file = Some(Arc::from(format!("{SCORES_DIR}/{keys_id}.score")));
    trk_keys.rack_file = Some(Arc::from(format!("{RACKS_DIR}/{keys_id}.rack.toml")));
    trk_keys.rack = Some(Arc::new(build_demo_keys_rack()?));

    let mut trk_bass = TrackState::new(bass_id.clone(), "Sub Poly Bass", TrackKind::Midi)?;
    trk_bass.gain_db = -3.0;
    trk_bass.pan = 0.0;
    trk_bass.hpf_hz = Some(30.0);
    trk_bass.register_hint = Some(Arc::from("F1..F3"));
    trk_bass.score_file = Some(Arc::from(format!("{SCORES_DIR}/{bass_id}.score")));
    trk_bass.rack_file = Some(Arc::from(format!("{RACKS_DIR}/{bass_id}.rack.toml")));
    trk_bass.sidechain = Some(SidechainRoute::new(drums_id.clone(), -5.5, 135.0)?);
    trk_bass.rack = Some(Arc::new(build_demo_bass_rack()?));

    let mut trk_atmos = TrackState::new(atmos_id.clone(), "Midnight Loop", TrackKind::Midi)?;
    trk_atmos.gain_db = -7.5;
    trk_atmos.pan = 0.12;
    trk_atmos.hpf_hz = Some(160.0);
    trk_atmos.register_hint = Some(Arc::from("C3..C5"));
    trk_atmos.score_file = Some(Arc::from(format!("{SCORES_DIR}/{atmos_id}.score")));
    trk_atmos.rack_file = Some(Arc::from(format!("{RACKS_DIR}/{atmos_id}.rack.toml")));
    trk_atmos.sidechain = Some(SidechainRoute::new(drums_id.clone(), -3.5, 180.0)?);
    trk_atmos.rack = Some(Arc::new(build_demo_atmos_rack()?));

    let state = SessionState::build_validated(
        "Midnight Core Showcase",
        88.0,
        TimeSignature::COMMON_4_4,
        DEFAULT_PPQ,
        sr,
        scale,
        master,
        sections,
        chords,
        vec![
            Arc::new(trk_drums),
            Arc::new(trk_keys),
            Arc::new(trk_bass),
            Arc::new(trk_atmos),
        ],
    )?;

    let state = state.with_track_score_dsl(&drums_id, DRUMS_SCORE_DSL)?;
    let state = state.with_track_score_dsl(&keys_id, KEYS_SCORE_DSL)?;
    let state = state.with_track_score_dsl(&bass_id, BASS_SCORE_DSL)?;
    let state = state.with_track_score_dsl(&atmos_id, ATMOS_SCORE_DSL)?;
    let state = state.with_default_loop_range(Some(LoopRange::new(1, 5, true)?))?;
    Ok(state)
}

fn build_full_8_macros(
    values: [f64; 8],
    mut per_slot_targets: BTreeMap<u8, Vec<MacroTargetRef>>,
) -> Result<Vec<MacroBinding>, SessionError> {
    let mut macros = Vec::with_capacity(8);
    for (idx, &val) in values.iter().enumerate() {
        let slot = (idx as u8) + 1;
        let targets = per_slot_targets.remove(&slot).unwrap_or_default();
        macros.push(MacroBinding::new(
            slot,
            DEFAULT_CORE_MACRO_LABELS[idx],
            val,
            targets,
        )?);
    }
    Ok(macros)
}

fn build_demo_drums_rack() -> Result<CoreRackSpec, SessionError> {
    let mut inst_params = BTreeMap::new();
    inst_params.insert("punch".to_owned(), 0.55);
    inst_params.insert("hat_choke_group".to_owned(), 1.0);
    inst_params.insert("pan_spread".to_owned(), 0.45);
    let inst = RackInstrumentSpec::new(
        RackInstrumentKind::Core(CoreInstrumentKind::Drum),
        Some(Arc::from("studio-boombap-16")),
        None,
        inst_params,
    )?;

    let fx_eq_id = DeviceId::new("fx_drum_eq")?;
    let fx_sat_id = DeviceId::new("fx_drum_sat")?;

    let mut eq_params = BTreeMap::new();
    eq_params.insert("low_freq_hz".to_owned(), 85.0);
    eq_params.insert("low_gain_db".to_owned(), 2.0);
    eq_params.insert("high_gain_db".to_owned(), 1.5);
    let fx_eq = RackFxSpec::new(
        fx_eq_id.clone(),
        CoreFxKind::ParametricEq4.into(),
        true,
        eq_params,
    )?;

    let mut sat_params = BTreeMap::new();
    sat_params.insert("drive".to_owned(), 0.28);
    sat_params.insert("mix".to_owned(), 0.5);
    let fx_sat = RackFxSpec::new(
        fx_sat_id.clone(),
        CoreFxKind::TapeSaturator.into(),
        true,
        sat_params,
    )?;

    let mut targets = BTreeMap::new();
    targets.insert(
        1,
        vec![MacroTargetRef::new(
            MacroTargetDevice::Fx(fx_sat_id.clone()),
            "tone",
            0.25,
            -0.35,
        )?],
    );
    targets.insert(
        2,
        vec![MacroTargetRef::new(
            MacroTargetDevice::Instrument,
            "lpf_hz",
            4_500.0,
            19_000.0,
        )?],
    );
    targets.insert(
        3,
        vec![MacroTargetRef::new(
            MacroTargetDevice::Instrument,
            "punch",
            0.15,
            0.9,
        )?],
    );
    targets.insert(
        5,
        vec![MacroTargetRef::new(
            MacroTargetDevice::Fx(fx_sat_id),
            "drive",
            0.05,
            0.7,
        )?],
    );
    targets.insert(
        7,
        vec![MacroTargetRef::new(
            MacroTargetDevice::Instrument,
            "pan_spread",
            0.0,
            1.0,
        )?],
    );
    targets.insert(
        8,
        vec![MacroTargetRef::new(
            MacroTargetDevice::Fx(fx_eq_id),
            "high_gain_db",
            -2.0,
            4.5,
        )?],
    );

    let macros = build_full_8_macros([0.45, 0.75, 0.55, 0.2, 0.35, 0.4, 0.45, 0.5], targets)?;
    Ok(CoreRackSpec::new(inst, vec![fx_eq, fx_sat], macros)?)
}

fn build_demo_keys_rack() -> Result<CoreRackSpec, SessionError> {
    let mut inst_params = BTreeMap::new();
    inst_params.insert("tine_bell".to_owned(), 0.28);
    inst_params.insert("tremolo_depth".to_owned(), 0.32);
    inst_params.insert("release_ms".to_owned(), 420.0);
    let inst = RackInstrumentSpec::new(
        RackInstrumentKind::Core(CoreInstrumentKind::Keys),
        Some(Arc::from("vintage-mk1-warm")),
        None,
        inst_params,
    )?;

    let fx_delay_id = DeviceId::new("fx_keys_delay")?;
    let fx_rev_id = DeviceId::new("fx_keys_reverb")?;

    let mut delay_params = BTreeMap::new();
    delay_params.insert(
        "note_div".to_owned(),
        DelaySyncDivision::DottedEighth.to_param_value(),
    );
    delay_params.insert("feedback".to_owned(), 0.32);
    delay_params.insert("mix".to_owned(), 0.22);
    let fx_delay = RackFxSpec::new(
        fx_delay_id.clone(),
        CoreFxKind::ChorusDelay.into(),
        true,
        delay_params,
    )?;

    let mut rev_params = BTreeMap::new();
    rev_params.insert("size".to_owned(), 0.58);
    rev_params.insert("decay".to_owned(), 2.1);
    rev_params.insert("mix".to_owned(), 0.24);
    let fx_rev = RackFxSpec::new(
        fx_rev_id.clone(),
        CoreFxKind::LushReverb.into(),
        true,
        rev_params,
    )?;

    let mut targets = BTreeMap::new();
    targets.insert(
        1,
        vec![MacroTargetRef::new(
            MacroTargetDevice::Instrument,
            "tine_bell",
            0.55,
            0.15,
        )?],
    );
    targets.insert(
        2,
        vec![MacroTargetRef::new(
            MacroTargetDevice::Instrument,
            "brightness",
            0.2,
            0.9,
        )?],
    );
    targets.insert(
        4,
        vec![MacroTargetRef::new(
            MacroTargetDevice::Fx(fx_rev_id.clone()),
            "mix",
            0.05,
            0.48,
        )?],
    );
    targets.insert(
        6,
        vec![
            MacroTargetRef::new(MacroTargetDevice::Instrument, "tremolo_depth", 0.0, 0.75)?,
            MacroTargetRef::new(
                MacroTargetDevice::Fx(fx_delay_id),
                "chorus_depth",
                0.05,
                0.65,
            )?,
        ],
    );
    targets.insert(
        7,
        vec![
            MacroTargetRef::new(MacroTargetDevice::Instrument, "stereo_width", 0.15, 1.0)?,
            MacroTargetRef::new(MacroTargetDevice::Fx(fx_rev_id), "width", 0.3, 1.0)?,
        ],
    );

    let macros = build_full_8_macros([0.65, 0.5, 0.45, 0.4, 0.25, 0.42, 0.6, 0.45], targets)?;
    Ok(CoreRackSpec::new(inst, vec![fx_delay, fx_rev], macros)?)
}

fn build_demo_bass_rack() -> Result<CoreRackSpec, SessionError> {
    let mut inst_params = BTreeMap::new();
    inst_params.insert("osc1_wave".to_owned(), 0.0);
    inst_params.insert("osc2_wave".to_owned(), 2.0);
    inst_params.insert("sub_level".to_owned(), 0.65);
    inst_params.insert("cutoff_hz".to_owned(), 380.0);
    inst_params.insert("resonance".to_owned(), 0.28);
    inst_params.insert("unison_voices".to_owned(), 2.0);
    let inst = RackInstrumentSpec::new(
        RackInstrumentKind::Core(CoreInstrumentKind::Poly),
        Some(Arc::from("warm-sub-ladder")),
        None,
        inst_params,
    )?;

    let fx_comp_id = DeviceId::new("fx_bass_comp")?;
    let fx_sat_id = DeviceId::new("fx_bass_sat")?;

    let mut comp_params = BTreeMap::new();
    comp_params.insert("threshold_db".to_owned(), -22.0);
    comp_params.insert("ratio".to_owned(), 5.5);
    comp_params.insert("attack_ms".to_owned(), 3.0);
    comp_params.insert("release_ms".to_owned(), 130.0);
    comp_params.insert("use_sidechain".to_owned(), 1.0);
    let fx_comp = RackFxSpec::new(
        fx_comp_id.clone(),
        CoreFxKind::SidechainComp.into(),
        true,
        comp_params,
    )?;

    let mut sat_params = BTreeMap::new();
    sat_params.insert("drive".to_owned(), 0.24);
    sat_params.insert("mix".to_owned(), 0.45);
    let fx_sat = RackFxSpec::new(
        fx_sat_id.clone(),
        CoreFxKind::TapeSaturator.into(),
        true,
        sat_params,
    )?;

    let mut targets = BTreeMap::new();
    targets.insert(
        1,
        vec![MacroTargetRef::new(
            MacroTargetDevice::Instrument,
            "sub_level",
            0.25,
            0.9,
        )?],
    );
    targets.insert(
        2,
        vec![MacroTargetRef::new(
            MacroTargetDevice::Instrument,
            "cutoff_hz",
            160.0,
            1_400.0,
        )?],
    );
    targets.insert(
        3,
        vec![MacroTargetRef::new(
            MacroTargetDevice::Fx(fx_comp_id),
            "ratio",
            2.0,
            10.0,
        )?],
    );
    targets.insert(
        5,
        vec![MacroTargetRef::new(
            MacroTargetDevice::Fx(fx_sat_id),
            "drive",
            0.05,
            0.65,
        )?],
    );

    let macros = build_full_8_macros([0.62, 0.25, 0.45, 0.1, 0.3, 0.2, 0.35, 0.3], targets)?;
    Ok(CoreRackSpec::new(inst, vec![fx_comp, fx_sat], macros)?)
}

fn build_demo_atmos_rack() -> Result<CoreRackSpec, SessionError> {
    let mut inst_params = BTreeMap::new();
    inst_params.insert("source_bpm".to_owned(), 88.0);
    inst_params.insert("fade_ms".to_owned(), 20.0);
    inst_params.insert("lpf_hz".to_owned(), 8_500.0);
    let inst = RackInstrumentSpec::new(
        RackInstrumentKind::Core(CoreInstrumentKind::Loop),
        Some(Arc::from("f-minor-vinyl-bed")),
        None,
        inst_params,
    )?;

    let fx_eq_id = DeviceId::new("fx_atmos_eq")?;
    let fx_rev_id = DeviceId::new("fx_atmos_reverb")?;

    let mut eq_params = BTreeMap::new();
    eq_params.insert("hp_hz".to_owned(), 180.0);
    eq_params.insert("high_gain_db".to_owned(), 1.5);
    let fx_eq = RackFxSpec::new(
        fx_eq_id.clone(),
        CoreFxKind::ParametricEq4.into(),
        true,
        eq_params,
    )?;

    let mut rev_params = BTreeMap::new();
    rev_params.insert("size".to_owned(), 0.76);
    rev_params.insert("decay".to_owned(), 3.2);
    rev_params.insert("mix".to_owned(), 0.38);
    let fx_rev = RackFxSpec::new(
        fx_rev_id.clone(),
        CoreFxKind::LushReverb.into(),
        true,
        rev_params,
    )?;

    let mut targets = BTreeMap::new();
    targets.insert(
        2,
        vec![MacroTargetRef::new(
            MacroTargetDevice::Instrument,
            "lpf_hz",
            1_800.0,
            16_000.0,
        )?],
    );
    targets.insert(
        4,
        vec![MacroTargetRef::new(
            MacroTargetDevice::Fx(fx_rev_id.clone()),
            "mix",
            0.1,
            0.65,
        )?],
    );
    targets.insert(
        7,
        vec![
            MacroTargetRef::new(MacroTargetDevice::Instrument, "width", 0.2, 1.0)?,
            MacroTargetRef::new(MacroTargetDevice::Fx(fx_rev_id), "width", 0.4, 1.0)?,
        ],
    );
    targets.insert(
        8,
        vec![MacroTargetRef::new(
            MacroTargetDevice::Fx(fx_eq_id),
            "high_gain_db",
            -3.0,
            5.0,
        )?],
    );

    let macros = build_full_8_macros([0.5, 0.48, 0.3, 0.52, 0.2, 0.35, 0.8, 0.55], targets)?;
    Ok(CoreRackSpec::new(inst, vec![fx_eq, fx_rev], macros)?)
}
