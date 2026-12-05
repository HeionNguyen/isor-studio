//! Lock-free CoreAudio RT graph, CoreMIDI input, 4-Inst/5-FX Core Rack, and deterministic offline bounce.

use {fundsp as _, isor_plugin_host as _, rubato as _, symphonia as _};

pub mod bounce;
pub mod compiler;
pub mod engine;
pub mod error;
pub mod gc;
pub mod graph;
pub mod host;
pub mod midi_host;
pub mod rt;

pub use bounce::OfflineBounce;
pub use compiler::{GraphCompiler, constant_power_pan, db_to_linear_ceiling, db_to_linear_gain};
pub use engine::{AudioEngine, DEFAULT_BUFFER_FRAMES, EngineConfig};
pub use error::EngineError;
pub use gc::GarbageCollector;
pub use graph::{
    AudioBlockArena, CompiledGraph, CompiledNoteSpan, CompiledTrack, GraphUpdate,
    MAX_BLOCK_FRAMES, ScheduledMidiEvent, ScheduledNoteKind, compute_stereo_peak_rms,
};
pub use host::{AudioHost, AudioHostMode};
pub use midi_host::{DEFAULT_MIDI_QUEUE_CAPACITY, MAX_HARDWARE_MIDI_PORTS, MidiHost};
pub use rt::{AbCrossfader, CROSSFADE_SAMPLES, MAX_SYNTH_VOICES, PolySynth, RtCommand, RtProcessor};
