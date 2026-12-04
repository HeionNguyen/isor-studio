use std::f32::consts::PI;

use gpui::prelude::*;
use gpui::{
    App, ClickEvent, CursorStyle, ElementId, PathBuilder, Pixels, SharedString, Window, canvas,
    div, point, px,
};
use isor_protocol::round_norm_f32;
use serde::{Deserialize, Serialize};

use crate::error::UiKitError;
use crate::theme::StudioTheme;

/// Validated normalized studio control position in `0.0..=1.0`.
#[derive(Copy, Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "f32", into = "f32")]
pub struct NormalizedValue(f32);

impl NormalizedValue {
    pub const ZERO: Self = Self(0.0);
    pub const HALF: Self = Self(0.5);
    pub const ONE: Self = Self(1.0);

    pub fn new(raw: f32) -> Result<Self, UiKitError> {
        if !raw.is_finite() {
            return Err(UiKitError::NonFinite {
                field: "normalized_value",
                value: f64::from(raw),
            });
        }
        if !(0.0..=1.0).contains(&raw) {
            return Err(UiKitError::OutOfRange {
                field: "normalized_value",
                value: f64::from(raw),
                min: 0.0,
                max: 1.0,
            });
        }
        Ok(Self(round_norm_f32(raw)))
    }

    /// Clamps any `f32` into `0.0..=1.0` (`NaN` maps safely to `0.0`).
    #[must_use]
    pub fn clamped(raw: f32) -> Self {
        if !raw.is_finite() {
            return Self::ZERO;
        }
        Self(round_norm_f32(raw.clamp(0.0, 1.0)))
    }

    #[must_use]
    pub const fn get(self) -> f32 {
        self.0
    }
}

impl TryFrom<f32> for NormalizedValue {
    type Error = UiKitError;

    fn try_from(value: f32) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<NormalizedValue> for f32 {
    fn from(value: NormalizedValue) -> Self {
        value.0
    }
}

type KnobChangeCallback = Box<dyn Fn(&NormalizedValue, &mut Window, &mut App) + 'static>;

/// 270-degree Dark Metal rotary knob (`0.0..=1.0`) for 8-Macro Racks, Pan, and Send levels.
#[derive(IntoElement)]
pub struct RotaryKnob {
    id: ElementId,
    label: SharedString,
    value: NormalizedValue,
    default_value: NormalizedValue,
    diameter: Pixels,
    bipolar: bool,
    disabled: bool,
    value_text: Option<SharedString>,
    selector: Option<&'static str>,
    on_change: Option<KnobChangeCallback>,
}

impl RotaryKnob {
    /// Minimum sweep angle (`-135 deg` from 12 o'clock, in screen radians where 12 o'clock is `-PI/2`).
    pub const MIN_SWEEP_RAD: f32 = -1.25 * PI;
    /// Maximum sweep angle (`+135 deg` from 12 o'clock, in screen radians where 12 o'clock is `-PI/2`).
    pub const MAX_SWEEP_RAD: f32 = 0.25 * PI;
    /// Default vertical drag distance in pixels for full `0.0..=1.0` travel.
    pub const DEFAULT_DRAG_SENSITIVITY_PX: f32 = 140.0;

    #[must_use]
    pub fn new(
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        value: f32,
    ) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            value: NormalizedValue::clamped(value),
            default_value: NormalizedValue::ZERO,
            diameter: px(36.0),
            bipolar: false,
            disabled: false,
            value_text: None,
            selector: None,
            on_change: None,
        }
    }

    #[must_use]
    pub fn default_value(mut self, default_value: f32) -> Self {
        self.default_value = NormalizedValue::clamped(default_value);
        self
    }

    #[must_use]
    pub fn diameter(mut self, diameter: Pixels) -> Self {
        self.diameter = diameter;
        self
    }

    #[must_use]
    pub fn bipolar(mut self, bipolar: bool) -> Self {
        self.bipolar = bipolar;
        self
    }

    #[must_use]
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    #[must_use]
    pub fn value_text(mut self, text: impl Into<SharedString>) -> Self {
        self.value_text = Some(text.into());
        self
    }

    #[must_use]
    pub fn debug_selector(mut self, selector: &'static str) -> Self {
        self.selector = Some(selector);
        self
    }

    #[must_use]
    pub fn on_change(
        mut self,
        handler: impl Fn(&NormalizedValue, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_change = Some(Box::new(handler));
        self
    }

    /// Maps normalized `0.0..=1.0` to dial pointer angle in screen-space radians.
    #[must_use]
    pub fn angle_radians_for(value: NormalizedValue) -> f32 {
        let t = value.get();
        Self::MIN_SWEEP_RAD + t * (Self::MAX_SWEEP_RAD - Self::MIN_SWEEP_RAD)
    }

    /// Computes updated [`NormalizedValue`] from a vertical drag delta (`up` = negative `delta_y_px` = increase).
    #[must_use]
    pub fn apply_vertical_drag(
        start: NormalizedValue,
        delta_y_px: f32,
        sensitivity_px: f32,
    ) -> NormalizedValue {
        if !delta_y_px.is_finite() || !sensitivity_px.is_finite() || sensitivity_px <= 0.0 {
            return start;
        }
        NormalizedValue::clamped(start.get() - (delta_y_px / sensitivity_px))
    }

    /// Converts pan in `-1.0..=1.0` into normalized `0.0..=1.0`.
    #[must_use]
    pub fn pan_to_normalized(pan: f32) -> NormalizedValue {
        if !pan.is_finite() {
            return NormalizedValue::HALF;
        }
        NormalizedValue::clamped((pan.clamp(-1.0, 1.0) + 1.0) * 0.5)
    }

    /// Converts normalized `0.0..=1.0` back into stereo pan `-1.0..=1.0`.
    #[must_use]
    pub fn normalized_to_pan(norm: NormalizedValue) -> f32 {
        (norm.get() * 2.0 - 1.0).clamp(-1.0, 1.0)
    }
}

fn build_arc_stroke(
    cx_px: f32,
    cy_px: f32,
    radius_px: f32,
    start_rad: f32,
    end_rad: f32,
    stroke_px: Pixels,
) -> Option<gpui::Path<Pixels>> {
    const SEGMENTS: usize = 20;
    if (end_rad - start_rad).abs() < 1e-4 {
        return None;
    }
    let mut builder = PathBuilder::stroke(stroke_px);
    for step in 0..=SEGMENTS {
        let t = (step as f32) / (SEGMENTS as f32);
        let angle = start_rad + (end_rad - start_rad) * t;
        let pt = point(
            px(cx_px + radius_px * angle.cos()),
            px(cy_px + radius_px * angle.sin()),
        );
        if step == 0 {
            builder.move_to(pt);
        } else {
            builder.line_to(pt);
        }
    }
    builder.build().ok()
}

impl RenderOnce for RotaryKnob {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = StudioTheme::global_or_default(cx);
        let norm = self.value;
        let default_val = self.default_value;
        let bipolar = self.bipolar;
        let disabled = self.disabled;
        let diameter = self.diameter;
        let readout = self.value_text.unwrap_or_else(|| {
            if bipolar {
                let pan = Self::normalized_to_pan(norm);
                if pan.abs() < 0.02 {
                    SharedString::from("C")
                } else if pan < 0.0 {
                    SharedString::from(format!("L{:.0}", (-pan * 100.0).round()))
                } else {
                    SharedString::from(format!("R{:.0}", (pan * 100.0).round()))
                }
            } else {
                SharedString::from(format!("{:.0}%", (norm.get() * 100.0).round()))
            }
        });

        let dial = canvas(
            move |_, _, _| (),
            move |bounds, (), window, cx| {
                let theme = StudioTheme::global_or_default(cx);
                let w = f32::from(bounds.size.width);
                let h = f32::from(bounds.size.height);
                let center_x = f32::from(bounds.origin.x) + w * 0.5;
                let center_y = f32::from(bounds.origin.y) + h * 0.5;
                let radius = (w.min(h) * 0.5 - 3.0).max(4.0);

                if let Some(track_path) = build_arc_stroke(
                    center_x,
                    center_y,
                    radius,
                    Self::MIN_SWEEP_RAD,
                    Self::MAX_SWEEP_RAD,
                    px(2.5),
                ) {
                    window.paint_path(track_path, theme.border_strong);
                }

                let active_color = if disabled {
                    theme.text_muted
                } else {
                    theme.accent_primary
                };
                let start_angle = if bipolar {
                    Self::angle_radians_for(NormalizedValue::HALF)
                } else {
                    Self::MIN_SWEEP_RAD
                };
                let end_angle = Self::angle_radians_for(norm);
                if let Some(value_path) =
                    build_arc_stroke(center_x, center_y, radius, start_angle, end_angle, px(2.5))
                {
                    window.paint_path(value_path, active_color);
                }

                let inner_r = (radius * 0.25).max(1.5);
                let outer_r = (radius * 0.82).max(inner_r + 1.0);
                let mut pointer = PathBuilder::stroke(px(2.0));
                pointer.move_to(point(
                    px(center_x + inner_r * end_angle.cos()),
                    px(center_y + inner_r * end_angle.sin()),
                ));
                pointer.line_to(point(
                    px(center_x + outer_r * end_angle.cos()),
                    px(center_y + outer_r * end_angle.sin()),
                ));
                if let Ok(pointer_path) = pointer.build() {
                    window.paint_path(
                        pointer_path,
                        if disabled {
                            theme.text_muted
                        } else {
                            theme.text_primary
                        },
                    );
                }
            },
        )
        .w(diameter)
        .h(diameter);

        let mut root = div()
            .id(self.id)
            .flex()
            .flex_col()
            .items_center()
            .gap(px(2.0))
            .child(dial)
            .child(
                div()
                    .text_size(px(10.0))
                    .text_color(theme.text_secondary)
                    .child(self.label),
            )
            .child(
                div()
                    .text_size(px(10.0))
                    .text_color(theme.text_muted)
                    .child(readout),
            );

        if let Some(sel) = self.selector {
            root = root.debug_selector(move || sel.to_owned());
        }

        if !disabled {
            root = root.cursor(CursorStyle::PointingHand);
            if let Some(on_change) = self.on_change {
                root = root.on_click(move |evt: &ClickEvent, window, cx| {
                    let next = if evt.click_count() >= 2 || evt.modifiers().alt {
                        default_val
                    } else if evt.modifiers().shift {
                        NormalizedValue::clamped(norm.get() - 0.1)
                    } else {
                        let stepped = norm.get() + 0.1;
                        if stepped > 1.0001 {
                            NormalizedValue::ZERO
                        } else {
                            NormalizedValue::clamped(stepped)
                        }
                    };
                    on_change(&next, window, cx);
                });
            }
        }

        root
    }
}
