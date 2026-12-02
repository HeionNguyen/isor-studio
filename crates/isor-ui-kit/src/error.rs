use thiserror::Error;

/// Typed validation errors for `isor-ui-kit` domain value primitives.
#[derive(Clone, Debug, PartialEq, Error)]
pub enum UiKitError {
    #[error("{field} must be finite, got {value}")]
    NonFinite { field: &'static str, value: f64 },

    #[error("{field} value {value} out of range [{min}..={max}]")]
    OutOfRange {
        field: &'static str,
        value: f64,
        min: f64,
        max: f64,
    },

    #[error("invalid hex color string '{0}'")]
    InvalidHexColor(String),
}
