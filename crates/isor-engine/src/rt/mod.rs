//! Hard real-time audio processing core (`0` heap allocations, `0` deallocations, `0` locks).

pub mod crossfade;
pub mod processor;
pub mod synth;

pub use crossfade::{AbCrossfader, CROSSFADE_SAMPLES};
pub use processor::{RtCommand, RtProcessor};
pub use synth::{EnvelopeStage, MAX_SYNTH_VOICES, PolySynth, VoiceState};
