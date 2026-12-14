//! Hard real-time audio processing core (`0` heap allocations, `0` deallocations, `0` locks).

pub mod crossfade;
pub mod dsp;
pub mod fx;
pub mod instruments;
pub mod processor;
pub mod synth;

pub use crossfade::{AbCrossfader, CROSSFADE_SAMPLES};
pub use dsp::{StereoZdfSvf, SvfResponse};
pub use fx::{
    ChorusDelay, ChorusDelayParams, LushReverb, LushReverbParams, ParametricEq4,
    ParametricEq4Params, RtFxProcessor, SidechainComp, SidechainCompParams, StripSidechainDucker,
    TapeSaturator, TapeSaturatorParams,
};
pub use instruments::{
    IsorDrum, IsorDrumParams, IsorKeys, IsorKeysParams, IsorLoop, IsorLoopParams, IsorPoly,
    IsorPolyParams, MAX_CORE_VOICES, MAX_DRUM_VOICES, MAX_LOOP_VOICES, MAX_UNISON_STACK,
    RtInstrument,
};
pub use processor::{
    AUDITION_STOP_FADE_FRAMES, AuditionCommand, RetiredAuditionBuffer, RtCommand, RtProcessor,
};
pub use synth::{EnvelopeStage, MAX_SYNTH_VOICES, PolySynth, VoiceState};
