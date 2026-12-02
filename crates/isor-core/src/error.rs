use thiserror::Error;

/// Domain validation and conversion errors for `isor-core`.
#[derive(Clone, Debug, PartialEq, Error)]
pub enum CoreError {
    #[error("invalid pulses per quarter note (PPQ): {0} (must be > 0 and divisible by 8)")]
    InvalidPpq(u32),

    #[error("invalid tempo BPM: {0} (must be finite and within 1.0..=999.0)")]
    InvalidBpm(f64),

    #[error("invalid sample rate: {0} Hz (must be > 0)")]
    InvalidSampleRate(u32),

    #[error("invalid duration in seconds: {0} (must be finite and >= 0.0)")]
    InvalidSeconds(f64),

    #[error("invalid time signature {numerator}/{denominator}")]
    InvalidTimeSignature { numerator: u8, denominator: u8 },

    #[error("invalid BarBeat position {bar}.{beat}.{sub_tick} (max beat {max_beat}, ticks/beat {ticks_per_beat})")]
    InvalidBarBeat {
        bar: u32,
        beat: u8,
        sub_tick: u32,
        max_beat: u8,
        ticks_per_beat: u32,
    },

    #[error("MIDI note {0} out of valid 7-bit range (0..=127)")]
    InvalidMidiNote(i16),

    #[error("invalid pitch notation: '{0}'")]
    InvalidPitchNotation(String),

    #[error("unknown scale mode: '{0}'")]
    InvalidScaleMode(String),

    #[error("identifier for {kind} must be non-empty ASCII/UTF-8 without surrounding whitespace")]
    InvalidIdentifier { kind: &'static str },
}
