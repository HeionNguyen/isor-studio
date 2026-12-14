//! Control-plane `GraphCompiler` translating `SessionViewSnapshot` into pre-allocated `CompiledGraph`s.

use crate::dsp_tables::{
    ChorusDelayBuffers, DRUM_PAD_COUNT, DrumPadSample, LushReverbBuffers, compile_keys_sfz_regions,
    default_loop_audio_buffer, load_custom_drum_pad_sample,
};
use crate::error::EngineError;
use crate::graph::{
    AudioBlockArena, CompiledAudioClip, CompiledGraph, CompiledNoteSpan, CompiledTrack,
    ScheduledMidiEvent, ScheduledNoteKind,
};
use crate::rt::dsp::{StereoZdfSvf, SvfResponse};
use crate::rt::fx::{
    ChorusDelay, ChorusDelayParams, LushReverb, LushReverbParams, ParametricEq4,
    ParametricEq4Params, RtFxProcessor, SidechainComp, SidechainCompParams, StripSidechainDucker,
    TapeSaturator, TapeSaturatorParams,
};
use crate::rt::instruments::{
    IsorDrum, IsorDrumParams, IsorKeys, IsorKeysParams, IsorLoop, IsorLoopParams, IsorPoly,
    IsorPolyParams, RtInstrument,
};
use core::f32::consts::PI;
use isor_core::{BarBeat, TempoMap, Tick, TimeSignature};
use isor_protocol::{
    AudioClipSnapshot, CompiledMidiClip, CoreFxKind, CoreInstrumentKind, CoreRackSpec,
    DrumPadBinding, LoopRange, MIN_GAIN_DB, RackFxKind, RackInstrumentKind, SessionViewSnapshot,
    TrackKind, TrackSnapshot, TransportMeta, topological_sidechain_order,
};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

/// Control-plane compiler producing self-contained `Box<CompiledGraph>` instances.
#[derive(Debug, Default)]
pub struct GraphCompiler;

impl GraphCompiler {
    /// Compiles an immutable [`SessionViewSnapshot`] for `sample_rate` Hz on a non-RT control thread.
    pub fn compile(
        snapshot: &SessionViewSnapshot,
        sample_rate: u32,
    ) -> Result<Box<CompiledGraph>, EngineError> {
        let sr = sample_rate.max(1);
        let execution_order = topological_sidechain_order(&snapshot.tracks)?;

        let tempo_map = TempoMap::new(
            snapshot.transport.bpm,
            snapshot.transport.time_signature,
            snapshot.transport.ppq,
            sr,
        )?;

        let loop_range_samples =
            compile_loop_range_with_map(snapshot.transport.loop_range, &tempo_map)?;

        let any_solo = snapshot.tracks.iter().any(|t| t.solo);
        let default_midi_track_index = select_default_midi_track(&snapshot.tracks, any_solo);

        let mut compiled_tracks = Vec::with_capacity(snapshot.tracks.len());
        for track in snapshot.tracks.iter() {
            let sidechain_source_index = track.sidechain.as_ref().and_then(|route| {
                snapshot
                    .tracks
                    .iter()
                    .position(|cand| cand.id == route.source_track_id)
            });
            compiled_tracks.push(compile_track(
                track,
                sidechain_source_index,
                any_solo,
                &tempo_map,
                snapshot.transport.bpm,
                snapshot.transport.time_signature,
                snapshot.transport.ppq,
                sr,
            )?);
        }

        let master_gain_linear = db_to_linear_gain(snapshot.master.gain_db);
        let master_limiter_ceiling_linear =
            db_to_linear_ceiling(snapshot.master.limiter_ceiling_dbtp);
        let arena = AudioBlockArena::new(compiled_tracks.len());

        Ok(Box::new(CompiledGraph {
            sample_rate: sr,
            ppq: snapshot.transport.ppq,
            bpm: snapshot.transport.bpm,
            time_signature: snapshot.transport.time_signature,
            loop_range_samples,
            any_solo,
            default_midi_track_index,
            master_gain_linear,
            master_limiter_ceiling_linear,
            execution_order: execution_order.into_boxed_slice(),
            tracks: compiled_tracks.into_boxed_slice(),
            arena,
            last_rendered_playhead: None,
        }))
    }

    /// Computes sample-accurate `[start_sample, end_sample)` loop bounds from [`TransportMeta`].
    pub fn compile_loop_samples(
        transport: &TransportMeta,
        sample_rate: u32,
    ) -> Result<Option<(u64, u64)>, EngineError> {
        let sr = sample_rate.max(1);
        let tempo_map = TempoMap::new(transport.bpm, transport.time_signature, transport.ppq, sr)?;
        compile_loop_range_with_map(transport.loop_range, &tempo_map)
    }
}

fn compile_loop_range_with_map(
    loop_range: Option<LoopRange>,
    tempo_map: &TempoMap,
) -> Result<Option<(u64, u64)>, EngineError> {
    let Some(lr) = loop_range else {
        return Ok(None);
    };
    lr.validate()?;
    if !lr.enabled {
        return Ok(None);
    }
    let start_sample = tempo_map
        .bar_beat_to_sample(BarBeat::new(lr.start_bar, 1, 0))?
        .as_u64();
    let end_sample = tempo_map
        .bar_beat_to_sample(BarBeat::new(lr.end_bar, 1, 0))?
        .as_u64();
    if end_sample > start_sample {
        Ok(Some((start_sample, end_sample)))
    } else {
        Ok(None)
    }
}

fn select_default_midi_track(tracks: &[Arc<TrackSnapshot>], any_solo: bool) -> Option<usize> {
    let mut first_midi = None;
    for (idx, track) in tracks.iter().enumerate() {
        if track.kind == TrackKind::Midi {
            if first_midi.is_none() {
                first_midi = Some(idx);
            }
            let audible = !track.mute && (!any_solo || track.solo);
            if audible {
                return Some(idx);
            }
        }
    }
    first_midi
}

#[allow(clippy::too_many_arguments)]
fn compile_track(
    track: &TrackSnapshot,
    sidechain_source_index: Option<usize>,
    any_solo: bool,
    tempo_map: &TempoMap,
    session_bpm: f64,
    time_signature: TimeSignature,
    session_ppq: u32,
    sample_rate: u32,
) -> Result<CompiledTrack, EngineError> {
    let audible = !track.mute && (!any_solo || track.solo);
    let gain_linear = db_to_linear_gain(track.gain_db);
    let (pan_l, pan_r) = constant_power_pan(track.pan);
    let gain_l = gain_linear * pan_l;
    let gain_r = gain_linear * pan_r;

    let mut events = Vec::new();
    let mut spans = Vec::new();
    let mut audio_clips = Vec::new();

    if track.kind == TrackKind::Midi {
        for clip in track.clips.iter() {
            compile_clip_notes(
                clip,
                tempo_map,
                time_signature,
                session_ppq,
                &mut events,
                &mut spans,
            )?;
        }
    } else if track.kind == TrackKind::Audio {
        for clip in track.audio_clips.iter() {
            if let Some(compiled) = compile_audio_clip(clip, tempo_map, sample_rate) {
                audio_clips.push(compiled);
            }
        }
        audio_clips.sort_by_key(|clip| clip.start_sample);
    }

    events.sort_by(|a, b| {
        a.sample_pos
            .cmp(&b.sample_pos)
            .then_with(|| a.kind.cmp(&b.kind))
            .then_with(|| a.pitch.cmp(&b.pitch))
    });
    spans.sort_by(|a, b| {
        a.start_sample
            .cmp(&b.start_sample)
            .then_with(|| a.end_sample.cmp(&b.end_sample))
            .then_with(|| a.pitch.cmp(&b.pitch))
    });

    let rack = track.resolved_rack();
    let instrument = if track.kind == TrackKind::Midi {
        compile_rack_instrument(&rack, sample_rate, session_bpm)
    } else {
        RtInstrument::ExternalPlaceholder
    };
    let fx_chain = compile_rack_fx_chain(&rack, sample_rate, session_bpm);
    let fx_consumed_sidechain = fx_chain
        .iter()
        .any(RtFxProcessor::consumes_external_sidechain);

    let strip_hpf = track.hpf_hz.map(|hz| {
        let safe_hz = if hz.is_finite() {
            hz.clamp(10.0, 20_000.0)
        } else {
            30.0
        };
        let mut svf = StereoZdfSvf::passthrough();
        svf.set_coeffs(
            SvfResponse::HighPass,
            sample_rate as f32,
            safe_hz,
            0.707_106_77,
            0.0,
        );
        (safe_hz, svf)
    });

    let strip_ducker = match (&track.sidechain, fx_consumed_sidechain) {
        (Some(route), false) => Some(StripSidechainDucker::new(
            sample_rate,
            route.amount_db,
            route.release_ms,
        )),
        _ => None,
    };

    Ok(CompiledTrack {
        track_id: track.id.clone(),
        kind: track.kind,
        is_percussion: track.is_percussion(),
        mute: track.mute,
        solo: track.solo,
        audible,
        gain_l,
        gain_r,
        sidechain_source_index,
        events: events.into_boxed_slice(),
        spans: spans.into_boxed_slice(),
        audio_clips: audio_clips.into_boxed_slice(),
        event_cursor: 0,
        instrument,
        fx_chain,
        strip_hpf,
        strip_ducker,
    })
}

fn compile_rack_instrument(
    rack: &CoreRackSpec,
    sample_rate: u32,
    session_bpm: f64,
) -> RtInstrument {
    let eff = rack.effective_instrument_params();
    match rack.instrument.kind {
        RackInstrumentKind::Core(CoreInstrumentKind::Drum) => {
            let custom_pads =
                compile_drum_custom_pads(&rack.instrument.drum_pad_samples, sample_rate);
            RtInstrument::Drum(IsorDrum::with_custom_pads(
                sample_rate,
                extract_drum_params(&eff),
                custom_pads,
            ))
        }
        RackInstrumentKind::Core(CoreInstrumentKind::Keys) => {
            let regions = compile_keys_sfz_regions(
                rack.instrument.preset.as_deref(),
                rack.instrument.sfz.as_deref(),
            );
            RtInstrument::Keys(IsorKeys::new(
                sample_rate,
                regions,
                extract_keys_params(&eff),
            ))
        }
        RackInstrumentKind::Core(CoreInstrumentKind::Poly) => RtInstrument::Poly(IsorPoly::new(
            sample_rate,
            session_bpm,
            extract_poly_params(&eff),
        )),
        RackInstrumentKind::Core(CoreInstrumentKind::Loop) => RtInstrument::Loop(IsorLoop::new(
            sample_rate,
            session_bpm,
            default_loop_audio_buffer(),
            extract_loop_params(&eff),
        )),
        RackInstrumentKind::ExternalPlugin(_) => RtInstrument::ExternalPlaceholder,
    }
}

fn compile_drum_custom_pads(
    drum_pad_samples: &BTreeMap<u8, DrumPadBinding>,
    sample_rate: u32,
) -> [Option<DrumPadSample>; DRUM_PAD_COUNT] {
    let mut pads: [Option<DrumPadSample>; DRUM_PAD_COUNT] = [const { None }; DRUM_PAD_COUNT];
    if drum_pad_samples.is_empty() {
        return pads;
    }
    for (&pad_index, binding) in drum_pad_samples {
        let idx = usize::from(pad_index);
        if idx >= DRUM_PAD_COUNT {
            continue;
        }
        let path = Path::new(binding.sample_path.as_ref());
        if let Ok(sample) = load_custom_drum_pad_sample(idx, path, sample_rate) {
            pads[idx] = Some(sample);
        }
    }
    pads
}

fn compile_rack_fx_chain(
    rack: &CoreRackSpec,
    sample_rate: u32,
    session_bpm: f64,
) -> Box<[RtFxProcessor]> {
    let mut chain = Vec::with_capacity(rack.fx_chain.len());
    for fx in rack.fx_chain.iter() {
        if !fx.enabled {
            continue;
        }
        let eff = rack
            .effective_fx_params(&fx.id)
            .unwrap_or_else(|| fx.params.clone());
        let proc = match fx.kind {
            RackFxKind::Core(CoreFxKind::ParametricEq4) => {
                RtFxProcessor::Eq4(ParametricEq4::new(sample_rate, extract_eq4_params(&eff)))
            }
            RackFxKind::Core(CoreFxKind::SidechainComp) => {
                RtFxProcessor::Comp(SidechainComp::new(sample_rate, extract_comp_params(&eff)))
            }
            RackFxKind::Core(CoreFxKind::TapeSaturator) => {
                RtFxProcessor::Sat(TapeSaturator::new(sample_rate, extract_sat_params(&eff)))
            }
            RackFxKind::Core(CoreFxKind::ChorusDelay) => RtFxProcessor::ModDelay(ChorusDelay::new(
                sample_rate,
                session_bpm,
                extract_mod_delay_params(&eff),
                ChorusDelayBuffers::allocate(),
            )),
            RackFxKind::Core(CoreFxKind::LushReverb) => RtFxProcessor::Reverb(LushReverb::new(
                sample_rate,
                extract_reverb_params(&eff),
                LushReverbBuffers::allocate(),
            )),
            RackFxKind::ExternalPlugin(_) => RtFxProcessor::ExternalPassthrough,
        };
        chain.push(proc);
    }
    chain.into_boxed_slice()
}

#[inline]
fn inst_param_f64(
    kind: CoreInstrumentKind,
    map: &BTreeMap<String, f64>,
    key: &str,
    fallback: f64,
) -> f64 {
    match (kind.param_descriptor(key), map.get(key).copied()) {
        (Some(desc), Some(val)) => desc.clamp_value(val),
        (Some(desc), None) => desc.default,
        (None, Some(val)) if val.is_finite() => val,
        _ => fallback,
    }
}

#[inline]
fn fx_param_f64(kind: CoreFxKind, map: &BTreeMap<String, f64>, key: &str, fallback: f64) -> f64 {
    match (kind.param_descriptor(key), map.get(key).copied()) {
        (Some(desc), Some(val)) => desc.clamp_value(val),
        (Some(desc), None) => desc.default,
        (None, Some(val)) if val.is_finite() => val,
        _ => fallback,
    }
}

fn extract_drum_params(map: &BTreeMap<String, f64>) -> IsorDrumParams {
    let k = CoreInstrumentKind::Drum;
    IsorDrumParams {
        attack_ms: inst_param_f64(k, map, "attack_ms", 0.5) as f32,
        hold_ms: inst_param_f64(k, map, "hold_ms", 25.0) as f32,
        decay_scale: inst_param_f64(k, map, "decay_scale", 1.0) as f32,
        pitch_semi: inst_param_f64(k, map, "pitch_semi", 0.0) as f32,
        lpf_hz: inst_param_f64(k, map, "lpf_hz", 18_500.0) as f32,
        hpf_hz: inst_param_f64(k, map, "hpf_hz", 24.0) as f32,
        punch: inst_param_f64(k, map, "punch", 0.45) as f32,
        hat_choke_group: (inst_param_f64(k, map, "hat_choke_group", 1.0).round() as i32).clamp(0, 8)
            as u8,
        pan_spread: inst_param_f64(k, map, "pan_spread", 0.5) as f32,
        level_db: inst_param_f64(k, map, "level_db", 0.0) as f32,
    }
}

fn extract_keys_params(map: &BTreeMap<String, f64>) -> IsorKeysParams {
    let k = CoreInstrumentKind::Keys;
    IsorKeysParams {
        tine_bell: inst_param_f64(k, map, "tine_bell", 0.28) as f32,
        brightness: inst_param_f64(k, map, "brightness", 0.55) as f32,
        tremolo_depth: inst_param_f64(k, map, "tremolo_depth", 0.25) as f32,
        tremolo_rate_hz: inst_param_f64(k, map, "tremolo_rate_hz", 4.2) as f32,
        attack_ms: inst_param_f64(k, map, "attack_ms", 4.0) as f32,
        decay_ms: inst_param_f64(k, map, "decay_ms", 1_400.0) as f32,
        sustain: inst_param_f64(k, map, "sustain", 0.65) as f32,
        release_ms: inst_param_f64(k, map, "release_ms", 420.0) as f32,
        vel_sens: inst_param_f64(k, map, "vel_sens", 0.75) as f32,
        stereo_width: inst_param_f64(k, map, "stereo_width", 0.6) as f32,
        level_db: inst_param_f64(k, map, "level_db", 0.0) as f32,
    }
}

fn extract_poly_params(map: &BTreeMap<String, f64>) -> IsorPolyParams {
    let k = CoreInstrumentKind::Poly;
    IsorPolyParams {
        osc1_wave: (inst_param_f64(k, map, "osc1_wave", 0.0).round() as i32).clamp(0, 3) as u8,
        osc2_wave: (inst_param_f64(k, map, "osc2_wave", 1.0).round() as i32).clamp(0, 3) as u8,
        osc_mix: inst_param_f64(k, map, "osc_mix", 0.45) as f32,
        osc2_detune_cents: inst_param_f64(k, map, "osc2_detune_cents", 7.0) as f32,
        pulse_width: inst_param_f64(k, map, "pulse_width", 0.5) as f32,
        sub_level: inst_param_f64(k, map, "sub_level", 0.35) as f32,
        noise_level: inst_param_f64(k, map, "noise_level", 0.04) as f32,
        filter_mode: (inst_param_f64(k, map, "filter_mode", 0.0).round() as i32).clamp(0, 2) as u8,
        cutoff_hz: inst_param_f64(k, map, "cutoff_hz", 1_800.0) as f32,
        resonance: inst_param_f64(k, map, "resonance", 0.25) as f32,
        filter_env_amt: inst_param_f64(k, map, "filter_env_amt", 0.4) as f32,
        amp_attack_ms: inst_param_f64(k, map, "amp_attack_ms", 8.0) as f32,
        amp_decay_ms: inst_param_f64(k, map, "amp_decay_ms", 450.0) as f32,
        amp_sustain: inst_param_f64(k, map, "amp_sustain", 0.7) as f32,
        amp_release_ms: inst_param_f64(k, map, "amp_release_ms", 280.0) as f32,
        filt_attack_ms: inst_param_f64(k, map, "filt_attack_ms", 12.0) as f32,
        filt_decay_ms: inst_param_f64(k, map, "filt_decay_ms", 360.0) as f32,
        filt_sustain: inst_param_f64(k, map, "filt_sustain", 0.25) as f32,
        filt_release_ms: inst_param_f64(k, map, "filt_release_ms", 240.0) as f32,
        lfo1_rate_beats: inst_param_f64(k, map, "lfo1_rate_beats", 2.0) as f32,
        lfo1_depth: inst_param_f64(k, map, "lfo1_depth", 0.15) as f32,
        lfo2_rate_beats: inst_param_f64(k, map, "lfo2_rate_beats", 4.0) as f32,
        lfo2_depth: inst_param_f64(k, map, "lfo2_depth", 0.12) as f32,
        unison_voices: (inst_param_f64(k, map, "unison_voices", 2.0).round() as i32).clamp(1, 4)
            as u8,
        unison_detune: inst_param_f64(k, map, "unison_detune", 0.22) as f32,
        stereo_spread: inst_param_f64(k, map, "stereo_spread", 0.5) as f32,
        level_db: inst_param_f64(k, map, "level_db", 0.0) as f32,
    }
}

fn extract_loop_params(map: &BTreeMap<String, f64>) -> IsorLoopParams {
    let k = CoreInstrumentKind::Loop;
    IsorLoopParams {
        source_bpm: inst_param_f64(k, map, "source_bpm", 88.0),
        start_norm: inst_param_f64(k, map, "start_norm", 0.0),
        end_norm: inst_param_f64(k, map, "end_norm", 1.0),
        pitch_semi: inst_param_f64(k, map, "pitch_semi", 0.0) as f32,
        fade_ms: inst_param_f64(k, map, "fade_ms", 12.0) as f32,
        lpf_hz: inst_param_f64(k, map, "lpf_hz", 16_000.0) as f32,
        hpf_hz: inst_param_f64(k, map, "hpf_hz", 40.0) as f32,
        width: inst_param_f64(k, map, "width", 1.0) as f32,
        level_db: inst_param_f64(k, map, "level_db", 0.0) as f32,
    }
}

fn extract_eq4_params(map: &BTreeMap<String, f64>) -> ParametricEq4Params {
    let k = CoreFxKind::ParametricEq4;
    ParametricEq4Params {
        hp_hz: fx_param_f64(k, map, "hp_hz", 30.0) as f32,
        hp_q: fx_param_f64(k, map, "hp_q", 0.71) as f32,
        low_freq_hz: fx_param_f64(k, map, "low_freq_hz", 110.0) as f32,
        low_gain_db: fx_param_f64(k, map, "low_gain_db", 0.0) as f32,
        mid1_freq_hz: fx_param_f64(k, map, "mid1_freq_hz", 650.0) as f32,
        mid1_gain_db: fx_param_f64(k, map, "mid1_gain_db", 0.0) as f32,
        mid1_q: fx_param_f64(k, map, "mid1_q", 1.0) as f32,
        mid2_freq_hz: fx_param_f64(k, map, "mid2_freq_hz", 2_800.0) as f32,
        mid2_gain_db: fx_param_f64(k, map, "mid2_gain_db", 0.0) as f32,
        mid2_q: fx_param_f64(k, map, "mid2_q", 1.0) as f32,
        high_freq_hz: fx_param_f64(k, map, "high_freq_hz", 8_500.0) as f32,
        high_gain_db: fx_param_f64(k, map, "high_gain_db", 0.0) as f32,
        output_db: fx_param_f64(k, map, "output_db", 0.0) as f32,
    }
}

fn extract_comp_params(map: &BTreeMap<String, f64>) -> SidechainCompParams {
    let k = CoreFxKind::SidechainComp;
    SidechainCompParams {
        threshold_db: fx_param_f64(k, map, "threshold_db", -18.0) as f32,
        ratio: fx_param_f64(k, map, "ratio", 4.0) as f32,
        attack_ms: fx_param_f64(k, map, "attack_ms", 10.0) as f32,
        release_ms: fx_param_f64(k, map, "release_ms", 140.0) as f32,
        knee_db: fx_param_f64(k, map, "knee_db", 6.0) as f32,
        makeup_db: fx_param_f64(k, map, "makeup_db", 0.0) as f32,
        mix: fx_param_f64(k, map, "mix", 1.0) as f32,
        use_sidechain: fx_param_f64(k, map, "use_sidechain", 1.0) as f32,
    }
}

fn extract_sat_params(map: &BTreeMap<String, f64>) -> TapeSaturatorParams {
    let k = CoreFxKind::TapeSaturator;
    TapeSaturatorParams {
        drive: fx_param_f64(k, map, "drive", 0.22) as f32,
        asymmetry: fx_param_f64(k, map, "asymmetry", 0.15) as f32,
        tone: fx_param_f64(k, map, "tone", 0.0) as f32,
        output_db: fx_param_f64(k, map, "output_db", 0.0) as f32,
        mix: fx_param_f64(k, map, "mix", 0.6) as f32,
    }
}

fn extract_mod_delay_params(map: &BTreeMap<String, f64>) -> ChorusDelayParams {
    let k = CoreFxKind::ChorusDelay;
    ChorusDelayParams {
        note_div: fx_param_f64(k, map, "note_div", 1.0),
        feedback: fx_param_f64(k, map, "feedback", 0.35) as f32,
        feedback_cut_hz: fx_param_f64(k, map, "feedback_cut_hz", 4_500.0) as f32,
        chorus_rate_hz: fx_param_f64(k, map, "chorus_rate_hz", 0.85) as f32,
        chorus_depth: fx_param_f64(k, map, "chorus_depth", 0.35) as f32,
        ping_pong: fx_param_f64(k, map, "ping_pong", 1.0) as f32,
        mix: fx_param_f64(k, map, "mix", 0.25) as f32,
    }
}

fn extract_reverb_params(map: &BTreeMap<String, f64>) -> LushReverbParams {
    let k = CoreFxKind::LushReverb;
    LushReverbParams {
        pre_delay_ms: fx_param_f64(k, map, "pre_delay_ms", 18.0) as f32,
        size: fx_param_f64(k, map, "size", 0.55) as f32,
        decay: fx_param_f64(k, map, "decay", 1.8) as f32,
        damping: fx_param_f64(k, map, "damping", 0.65) as f32,
        width: fx_param_f64(k, map, "width", 1.0) as f32,
        mix: fx_param_f64(k, map, "mix", 0.22) as f32,
    }
}

fn compile_clip_notes(
    clip: &CompiledMidiClip,
    tempo_map: &TempoMap,
    time_signature: TimeSignature,
    session_ppq: u32,
    events: &mut Vec<ScheduledMidiEvent>,
    spans: &mut Vec<CompiledNoteSpan>,
) -> Result<(), EngineError> {
    if clip.notes.is_empty() || clip.length_bars == 0 {
        return Ok(());
    }

    let clip_ppq = clip.ppq.max(8);
    let ticks_per_bar_clip = time_signature.ticks_per_bar(clip_ppq);
    let clip_total_ticks = u64::from(clip.length_bars).saturating_mul(ticks_per_bar_clip);
    let clip_start_session_tick = tempo_map
        .bar_beat_to_tick(BarBeat::new(clip.bar_start, 1, 0))?
        .as_u64();

    let repeat_period_ticks = match clip.loop_bars {
        Some(lb) if lb >= 1 && lb < clip.length_bars => {
            let period = u64::from(lb).saturating_mul(ticks_per_bar_clip);
            let already_expanded = clip.notes.iter().any(|n| {
                n.authored_start_tick.as_u64() >= period || n.start_tick.as_u64() >= period
            });
            if already_expanded || period == 0 {
                None
            } else {
                Some(period)
            }
        }
        _ => None,
    };

    if let Some(period_ticks) = repeat_period_ticks {
        let mut offset_ticks = 0u64;
        while offset_ticks < clip_total_ticks {
            for note in clip.notes.iter() {
                let rel_start = offset_ticks.saturating_add(note.start_tick.as_u64());
                if rel_start >= clip_total_ticks {
                    continue;
                }
                let rel_end = rel_start
                    .saturating_add(note.duration_ticks.max(1))
                    .min(clip_total_ticks);
                push_compiled_note(
                    clip_start_session_tick,
                    rel_start,
                    rel_end,
                    clip_ppq,
                    session_ppq,
                    note.pitch.midi(),
                    note.velocity,
                    tempo_map,
                    events,
                    spans,
                );
            }
            offset_ticks = offset_ticks.saturating_add(period_ticks);
        }
    } else {
        for note in clip.notes.iter() {
            let rel_start = note.start_tick.as_u64();
            if rel_start >= clip_total_ticks {
                continue;
            }
            let rel_end = rel_start
                .saturating_add(note.duration_ticks.max(1))
                .min(clip_total_ticks);
            push_compiled_note(
                clip_start_session_tick,
                rel_start,
                rel_end,
                clip_ppq,
                session_ppq,
                note.pitch.midi(),
                note.velocity,
                tempo_map,
                events,
                spans,
            );
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn push_compiled_note(
    clip_start_session_tick: u64,
    rel_start_clip_tick: u64,
    rel_end_clip_tick: u64,
    clip_ppq: u32,
    session_ppq: u32,
    pitch: u8,
    velocity: u8,
    tempo_map: &TempoMap,
    events: &mut Vec<ScheduledMidiEvent>,
    spans: &mut Vec<CompiledNoteSpan>,
) {
    let scaled_start = scale_ticks(rel_start_clip_tick, clip_ppq, session_ppq);
    let scaled_end = scale_ticks(rel_end_clip_tick, clip_ppq, session_ppq).max(scaled_start + 1);

    let abs_start_tick = Tick::new(clip_start_session_tick.saturating_add(scaled_start));
    let abs_end_tick = Tick::new(clip_start_session_tick.saturating_add(scaled_end));

    let start_sample = tempo_map.tick_to_sample(abs_start_tick).as_u64();
    let end_sample = tempo_map
        .tick_to_sample(abs_end_tick)
        .as_u64()
        .max(start_sample.saturating_add(1));

    events.push(ScheduledMidiEvent {
        sample_pos: start_sample,
        kind: ScheduledNoteKind::NoteOn,
        pitch,
        velocity,
    });
    events.push(ScheduledMidiEvent {
        sample_pos: end_sample,
        kind: ScheduledNoteKind::NoteOff,
        pitch,
        velocity: 0,
    });
    spans.push(CompiledNoteSpan {
        start_sample,
        end_sample,
        pitch,
        velocity,
    });
}

#[inline]
#[must_use]
fn scale_ticks(ticks: u64, from_ppq: u32, to_ppq: u32) -> u64 {
    if from_ppq == to_ppq || from_ppq == 0 {
        ticks
    } else {
        let scaled = (u128::from(ticks) * u128::from(to_ppq)) / u128::from(from_ppq);
        u64::try_from(scaled).unwrap_or(u64::MAX)
    }
}

fn compile_audio_clip(
    clip: &AudioClipSnapshot,
    tempo_map: &TempoMap,
    graph_sample_rate: u32,
) -> Option<CompiledAudioClip> {
    let buffer = clip.audio_buffer.as_ref()?;
    if buffer.frame_len() == 0 || clip.duration_frames == 0 {
        return None;
    }

    let start_sample = tempo_map.tick_to_sample(clip.start_tick).as_u64();
    let duration_frames =
        rescale_frames(clip.duration_frames, clip.sample_rate, graph_sample_rate).max(1);
    let fade_in_frames = rescale_frames(clip.fade_in_frames, clip.sample_rate, graph_sample_rate)
        .min(duration_frames);
    let fade_out_frames = rescale_frames(clip.fade_out_frames, clip.sample_rate, graph_sample_rate)
        .min(duration_frames.saturating_sub(fade_in_frames));
    let source_offset_frames = rescale_frames(
        clip.source_offset_frames,
        clip.sample_rate,
        buffer.sample_rate,
    );
    let gain_linear = db_to_linear_gain(clip.gain_db);

    Some(CompiledAudioClip {
        left: Arc::clone(&buffer.left),
        right: Arc::clone(&buffer.right),
        source_sample_rate: buffer.sample_rate,
        start_sample,
        duration_frames,
        source_offset_frames,
        gain_linear,
        fade_in_frames,
        fade_out_frames,
    })
}

#[inline]
#[must_use]
fn rescale_frames(frames: u64, from_sr: u32, to_sr: u32) -> u64 {
    if from_sr == to_sr || from_sr == 0 {
        frames
    } else {
        let scaled = (u128::from(frames) * u128::from(to_sr)) / u128::from(from_sr);
        u64::try_from(scaled).unwrap_or(u64::MAX)
    }
}

/// Converts decibels to linear gain (`<= MIN_GAIN_DB` maps to exact silence `0.0`).
#[inline]
#[must_use]
pub fn db_to_linear_gain(db: f32) -> f32 {
    if !db.is_finite() || db <= MIN_GAIN_DB {
        0.0
    } else {
        10.0_f32.powf(db / 20.0)
    }
}

/// Converts brickwall limiter ceiling `dBTP` (`<= 0.0`) to linear amplitude ceiling.
#[inline]
#[must_use]
pub fn db_to_linear_ceiling(ceiling_dbtp: f32) -> f32 {
    if !ceiling_dbtp.is_finite() {
        1.0
    } else {
        10.0_f32.powf(ceiling_dbtp.clamp(-96.0, 0.0) / 20.0)
    }
}

/// Constant-power stereo pan law (`pan` in `-1.0..=1.0`, center `0.0` -> `cos(pi/4), sin(pi/4)`).
#[inline]
#[must_use]
pub fn constant_power_pan(pan: f32) -> (f32, f32) {
    let clamped = if pan.is_finite() {
        pan.clamp(-1.0, 1.0)
    } else {
        0.0
    };
    if clamped <= -1.0 {
        (1.0, 0.0)
    } else if clamped >= 1.0 {
        (0.0, 1.0)
    } else if clamped == 0.0 {
        (
            core::f32::consts::FRAC_1_SQRT_2,
            core::f32::consts::FRAC_1_SQRT_2,
        )
    } else {
        let angle = (clamped + 1.0) * 0.25 * PI;
        (angle.cos(), angle.sin())
    }
}
