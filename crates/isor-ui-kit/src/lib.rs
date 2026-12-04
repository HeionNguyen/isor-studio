//! Dark Metal studio theme, rotary knobs, faders, lock-free meters, and Action Pill primitives.

pub mod button;
pub mod error;
pub mod fader;
pub mod knob;
pub mod meter;
pub mod theme;

pub use button::{StudioButton, StudioButtonSize, StudioButtonVariant};
pub use error::UiKitError;
pub use fader::{
    Fader, FaderChangeEvent, FaderDb, FaderOrientation, UNITY_GAIN_NORMALIZED, db_to_normalized,
    format_gain_db, normalized_to_db,
};
pub use knob::{NormalizedValue, RotaryKnob};
pub use meter::{MeterOrientation, PeakMeter};
pub use theme::{StudioTheme, parse_hex_color};
