//! Lock-free CoreAudio RT graph, CoreMIDI input, 4-Inst/5-FX Core Rack, and deterministic offline bounce.

use {fundsp as _, isor_plugin_host as _, rubato as _, symphonia as _};

pub mod bounce;
pub mod compiler;
pub mod dsp_tables;
pub mod engine;
pub mod error;
pub mod gc;
pub mod graph;
pub mod host;
pub mod midi_host;
pub mod rt;

pub use bounce::{OFFLINE_RENDER_CHUNK_FRAMES, OfflineBounce};
pub use compiler::{GraphCompiler, constant_power_pan, db_to_linear_ceiling, db_to_linear_gain};
pub use dsp_tables::{
    ChorusDelayBuffers, DRUM_PAD_COUNT, DrumPadSample, FDN_BRANCH_COUNT, LoopAudioBuffer,
    LushReverbBuffers, MAX_RT_SAMPLE_RATE, SfzBuiltinSample, SfzLoopMode, SfzRegion,
    StudioDrumKit, builtin_sfz_preset_source, compile_keys_sfz_regions, default_loop_audio_buffer,
    default_studio_drum_kit, map_midi_note_to_drum_pad, parse_sfz_regions,
};
pub use engine::{AudioEngine, DEFAULT_BUFFER_FRAMES, EngineConfig};
pub use error::EngineError;
pub use gc::GarbageCollector;
pub use graph::{
    AudioBlockArena, CompiledAudioClip, CompiledGraph, CompiledNoteSpan, CompiledTrack,
    GraphUpdate, MAX_BLOCK_FRAMES, ScheduledMidiEvent, ScheduledNoteKind, compute_stereo_peak_rms,
};
pub use host::{AudioHost, AudioHostMode};
pub use midi_host::{DEFAULT_MIDI_QUEUE_CAPACITY, MAX_HARDWARE_MIDI_PORTS, MidiHost};
pub use rt::{
    AbCrossfader, CROSSFADE_SAMPLES, ChorusDelay, ChorusDelayParams, IsorDrum, IsorDrumParams,
    IsorKeys, IsorKeysParams, IsorLoop, IsorLoopParams, IsorPoly, IsorPolyParams, LushReverb,
    LushReverbParams, MAX_CORE_VOICES, MAX_DRUM_VOICES, MAX_LOOP_VOICES, MAX_SYNTH_VOICES,
    MAX_UNISON_STACK, ParametricEq4, ParametricEq4Params, PolySynth, RtCommand, RtFxProcessor,
    RtInstrument, RtProcessor, SidechainComp, SidechainCompParams, StereoZdfSvf,
    StripSidechainDucker, SvfResponse, TapeSaturator, TapeSaturatorParams,
};
