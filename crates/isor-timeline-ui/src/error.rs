use thiserror::Error;

/// Typed validation errors for `isor-timeline-ui` configuration and view state DTOs.
#[derive(Clone, Debug, PartialEq, Error)]
pub enum TimelineUiError {
    #[error("{field} must be finite, got {value}")]
    NonFinite { field: &'static str, value: f64 },

    #[error("{field} value {value} out of valid range [{min}..={max}]")]
    OutOfRange {
        field: &'static str,
        value: f64,
        min: f64,
        max: f64,
    },
}

pub(crate) fn validate_f32_metric(
    field: &'static str,
    value: f32,
    min: f32,
    max: f32,
) -> Result<f32, TimelineUiError> {
    if !value.is_finite() {
        return Err(TimelineUiError::NonFinite {
            field,
            value: f64::from(value),
        });
    }
    if !(min..=max).contains(&value) {
        return Err(TimelineUiError::OutOfRange {
            field,
            value: f64::from(value),
            min: f64::from(min),
            max: f64::from(max),
        });
    }
    Ok(value)
}
