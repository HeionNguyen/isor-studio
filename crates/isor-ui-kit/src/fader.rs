use gpui::prelude::*;
use gpui::{
    App, Bounds, ClickEvent, CursorStyle, ElementId, Pixels, SharedString, Window, canvas, div,
    fill, point, px, size,
};
use isor_protocol::{MAX_GAIN_DB, MIN_GAIN_DB, round_db_f32};
use serde::{Deserialize, Serialize};

use crate::error::UiKitError;
use crate::knob::NormalizedValue;
use crate::theme::StudioTheme;

/// Normalized fader position corresponding to `0.0 dB` unity gain (`75%` travel).
pub const UNITY_GAIN_NORMALIZED: f32 = 0.75;

/// Validated decibel gain value within `[MIN_GAIN_DB, MAX_GAIN_DB]` (`-96.0..=+24.0 dB`).
#[derive(Copy, Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "f32", into = "f32")]
pub struct FaderDb(f32);

impl FaderDb {
    pub const UNITY: Self = Self(0.0);
    pub const SILENCE: Self = Self(MIN_GAIN_DB);

    pub fn new(raw_db: f32) -> Result<Self, UiKitError> {
        if !raw_db.is_finite() {
            return Err(UiKitError::NonFinite {
                field: "fader_db",
                value: f64::from(raw_db),
            });
        }
        if !(MIN_GAIN_DB..=MAX_GAIN_DB).contains(&raw_db) {
            return Err(UiKitError::OutOfRange {
                field: "fader_db",
                value: f64::from(raw_db),
                min: f64::from(MIN_GAIN_DB),
                max: f64::from(MAX_GAIN_DB),
            });
        }
        Ok(Self(round_db_f32(raw_db)))
    }

    #[must_use]
    pub fn clamped(raw_db: f32) -> Self {
        if !raw_db.is_finite() {
            return Self::UNITY;
        }
        Self(round_db_f32(raw_db.clamp(MIN_GAIN_DB, MAX_GAIN_DB)))
    }

    #[must_use]
    pub const fn get(self) -> f32 {
        self.0
    }
}

impl Default for FaderDb {
    fn default() -> Self {
        Self::UNITY
    }
}

impl TryFrom<f32> for FaderDb {
    type Error = UiKitError;

    fn try_from(value: f32) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<FaderDb> for f32 {
    fn from(value: FaderDb) -> Self {
        value.0
    }
}

/// Converts studio gain (`-96.0..=+24.0 dB`) to perceptual normalized travel (`0.0..=1.0`, unity at `0.75`).
#[must_use]
pub fn db_to_normalized(gain_db: f32) -> NormalizedValue {
    if !gain_db.is_finite() {
        return NormalizedValue::clamped(UNITY_GAIN_NORMALIZED);
    }
    let db = gain_db.clamp(MIN_GAIN_DB, MAX_GAIN_DB);
    let raw = if db <= 0.0 {
        ((db - MIN_GAIN_DB) / (0.0 - MIN_GAIN_DB)) * UNITY_GAIN_NORMALIZED
    } else {
        UNITY_GAIN_NORMALIZED + (db / MAX_GAIN_DB) * (1.0 - UNITY_GAIN_NORMALIZED)
    };
    NormalizedValue::clamped(raw)
}

/// Converts normalized travel (`0.0..=1.0`) back to studio gain (`-96.0..=+24.0 dB`).
#[must_use]
pub fn normalized_to_db(norm: NormalizedValue) -> f32 {
    let t = norm.get();
    let raw_db = if t <= UNITY_GAIN_NORMALIZED {
        MIN_GAIN_DB + (t / UNITY_GAIN_NORMALIZED) * (0.0 - MIN_GAIN_DB)
    } else {
        ((t - UNITY_GAIN_NORMALIZED) / (1.0 - UNITY_GAIN_NORMALIZED)) * MAX_GAIN_DB
    };
    round_db_f32(raw_db.clamp(MIN_GAIN_DB, MAX_GAIN_DB))
}

/// Formats decibel gain for mixer strip labels (`<= -95.95 dB` displays as `"-inf dB"`).
#[must_use]
pub fn format_gain_db(gain_db: f32) -> String {
    if !gain_db.is_finite() || gain_db <= MIN_GAIN_DB + 0.05 {
        "-inf dB".to_owned()
    } else if gain_db.abs() < 0.05 {
        "0.0 dB".to_owned()
    } else {
        format!("{gain_db:+.1} dB")
    }
}

/// Axis layout for [`Fader`].
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum FaderOrientation {
    #[default]
    Vertical,
    Horizontal,
}

/// Value payload emitted when a [`Fader`] is adjusted.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct FaderChangeEvent {
    pub gain_db: f32,
    pub normalized: NormalizedValue,
}

type FaderDbCallback = Box<dyn Fn(&FaderChangeEvent, &mut Window, &mut App) + 'static>;

/// Studio channel/master fader supporting both decibel (`-96..+24 dB`) and normalized (`0.0..=1.0`) views.
#[derive(IntoElement)]
pub struct Fader {
    id: ElementId,
    normalized: NormalizedValue,
    orientation: FaderOrientation,
    length: Pixels,
    thickness: Pixels,
    disabled: bool,
    show_readout: bool,
    selector: Option<&'static str>,
    on_change: Option<FaderDbCallback>,
}

impl Fader {
    #[must_use]
    pub fn from_db(id: impl Into<ElementId>, gain_db: f32) -> Self {
        Self {
            id: id.into(),
            normalized: db_to_normalized(gain_db),
            orientation: FaderOrientation::Vertical,
            length: px(112.0),
            thickness: px(18.0),
            disabled: false,
            show_readout: true,
            selector: None,
            on_change: None,
        }
    }

    #[must_use]
    pub fn from_normalized(id: impl Into<ElementId>, normalized: f32) -> Self {
        Self {
            id: id.into(),
            normalized: NormalizedValue::clamped(normalized),
            orientation: FaderOrientation::Vertical,
            length: px(112.0),
            thickness: px(18.0),
            disabled: false,
            show_readout: true,
            selector: None,
            on_change: None,
        }
    }

    #[must_use]
    pub fn orientation(mut self, orientation: FaderOrientation) -> Self {
        self.orientation = orientation;
        self
    }

    #[must_use]
    pub fn length(mut self, length: Pixels) -> Self {
        self.length = length;
        self
    }

    #[must_use]
    pub fn thickness(mut self, thickness: Pixels) -> Self {
        self.thickness = thickness;
        self
    }

    #[must_use]
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    #[must_use]
    pub fn show_readout(mut self, show_readout: bool) -> Self {
        self.show_readout = show_readout;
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
        handler: impl Fn(&FaderChangeEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_change = Some(Box::new(handler));
        self
    }

    #[must_use]
    pub fn normalized_value(&self) -> NormalizedValue {
        self.normalized
    }

    #[must_use]
    pub fn gain_db(&self) -> f32 {
        normalized_to_db(self.normalized)
    }
}

impl RenderOnce for Fader {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = StudioTheme::global_or_default(cx);
        let norm = self.normalized;
        let gain_db = normalized_to_db(norm);
        let orientation = self.orientation;
        let disabled = self.disabled;
        let (track_w, track_h) = match orientation {
            FaderOrientation::Vertical => (self.thickness, self.length),
            FaderOrientation::Horizontal => (self.length, self.thickness),
        };

        let fader_track = canvas(
            move |bounds, _, _| bounds,
            move |bounds, _, window, cx| {
                let theme = StudioTheme::global_or_default(cx);
                let x = f32::from(bounds.origin.x);
                let y = f32::from(bounds.origin.y);
                let w = f32::from(bounds.size.width).max(1.0);
                let h = f32::from(bounds.size.height).max(1.0);

                match orientation {
                    FaderOrientation::Vertical => {
                        let groove_w = 4.0_f32.min(w);
                        let groove_x = x + (w - groove_w) * 0.5;
                        window.paint_quad(fill(
                            Bounds::new(point(px(groove_x), px(y)), size(px(groove_w), px(h))),
                            theme.meter_trough,
                        ));

                        let unity_y = y + (1.0 - UNITY_GAIN_NORMALIZED) * h;
                        window.paint_quad(fill(
                            Bounds::new(point(px(x), px(unity_y)), size(px(w), px(1.0))),
                            theme.border_strong,
                        ));

                        let fill_h = norm.get() * h;
                        let fill_y = y + (h - fill_h);
                        window.paint_quad(fill(
                            Bounds::new(
                                point(px(groove_x), px(fill_y)),
                                size(px(groove_w), px(fill_h)),
                            ),
                            if disabled {
                                theme.text_muted
                            } else {
                                theme.accent_primary
                            },
                        ));

                        let cap_h = 8.0_f32.min(h);
                        let cap_y = (fill_y - cap_h * 0.5).clamp(y, (y + h - cap_h).max(y));
                        window.paint_quad(fill(
                            Bounds::new(point(px(x), px(cap_y)), size(px(w), px(cap_h))),
                            if disabled {
                                theme.panel_secondary
                            } else {
                                theme.text_primary
                            },
                        ));
                    }
                    FaderOrientation::Horizontal => {
                        let groove_h = 4.0_f32.min(h);
                        let groove_y = y + (h - groove_h) * 0.5;
                        window.paint_quad(fill(
                            Bounds::new(point(px(x), px(groove_y)), size(px(w), px(groove_h))),
                            theme.meter_trough,
                        ));

                        let unity_x = x + UNITY_GAIN_NORMALIZED * w;
                        window.paint_quad(fill(
                            Bounds::new(point(px(unity_x), px(y)), size(px(1.0), px(h))),
                            theme.border_strong,
                        ));

                        let fill_w = norm.get() * w;
                        window.paint_quad(fill(
                            Bounds::new(
                                point(px(x), px(groove_y)),
                                size(px(fill_w), px(groove_h)),
                            ),
                            if disabled {
                                theme.text_muted
                            } else {
                                theme.accent_primary
                            },
                        ));

                        let cap_w = 8.0_f32.min(w);
                        let cap_x = (x + fill_w - cap_w * 0.5).clamp(x, (x + w - cap_w).max(x));
                        window.paint_quad(fill(
                            Bounds::new(point(px(cap_x), px(y)), size(px(cap_w), px(h))),
                            if disabled {
                                theme.panel_secondary
                            } else {
                                theme.text_primary
                            },
                        ));
                    }
                }
            },
        )
        .w(track_w)
        .h(track_h);

        let mut root = div()
            .id(self.id)
            .flex()
            .items_center()
            .gap(px(4.0));

        root = match orientation {
            FaderOrientation::Vertical => root.flex_col(),
            FaderOrientation::Horizontal => root.flex_row(),
        };

        root = root.child(fader_track);

        if self.show_readout {
            root = root.child(
                div()
                    .text_size(px(10.0))
                    .text_color(theme.text_secondary)
                    .child(SharedString::from(format_gain_db(gain_db))),
            );
        }

        if let Some(sel) = self.selector {
            root = root.debug_selector(move || sel.to_owned());
        }

        if !disabled {
            root = root.cursor(CursorStyle::PointingHand);
            if let Some(on_change) = self.on_change {
                root = root.on_click(move |evt: &ClickEvent, window, cx| {
                    let next_norm = if evt.click_count() >= 2 || evt.modifiers().alt {
                        NormalizedValue::clamped(UNITY_GAIN_NORMALIZED)
                    } else if evt.modifiers().shift {
                        NormalizedValue::clamped(norm.get() - 0.05)
                    } else {
                        NormalizedValue::clamped((norm.get() + 0.05).min(1.0))
                    };
                    let next_db = normalized_to_db(next_norm);
                    let event = FaderChangeEvent {
                        gain_db: next_db,
                        normalized: next_norm,
                    };
                    on_change(&event, window, cx);
                });
            }
        }

        root
    }
}
