//! Foundational musical time, pitch/scale, identifier, and error primitives for `isor-studio`.

pub mod error;
pub mod ids;
pub mod pitch;
pub mod time;

pub use error::CoreError;
pub use ids::{AssetId, ClipId, DeviceId, NoteId, RevisionId, SectionId, TrackId};
pub use pitch::{Pitch, PitchClass, Scale, ScaleMode};
pub use time::{
    BarBeat, DEFAULT_BPM, DEFAULT_PPQ, DEFAULT_SAMPLE_RATE, MAX_BPM, MAX_PPQ, MAX_SAMPLE_RATE,
    MIN_BPM, MIN_SAMPLE_RATE, SamplePos, TempoMap, TempoPoint, Tick, TimeSignature,
};
