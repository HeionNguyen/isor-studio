use std::sync::Arc;

use gpui::{
    App, Bounds, Element, ElementId, GlobalElementId, InspectorElementId, IntoElement, LayoutId,
    Pixels, Refineable as _, Style, StyleRefinement, Styled, Window, fill, point, px, size,
};
use isor_protocol::{MOCK_MAX_TRACK_METERS, RealtimeTelemetryReader, StereoPeakRms};

use crate::theme::StudioTheme;

const MIN_METER_DBFS: f32 = -60.0;
const MAX_METER_DBFS: f32 = 6.0;

#[derive(Clone)]
enum MeterSource {
    Telemetry {
        reader: Arc<dyn RealtimeTelemetryReader>,
        track_index: usize,
    },
    Static(StereoPeakRms),
}

/// Orientation of [`PeakMeter`] stereo bars.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum MeterOrientation {
    #[default]
    Vertical,
    Horizontal,
}

/// Lock-free stereo Peak + RMS meter custom [`Element`].
///
/// Polls [`RealtimeTelemetryReader::read_track_meters`] directly inside [`Element::paint`]
/// using a stack-allocated buffer (`0` heap allocations, `0` `cx.notify()` entity wakeups).
pub struct PeakMeter {
    id: ElementId,
    source: MeterSource,
    orientation: MeterOrientation,
    style: StyleRefinement,
}

impl PeakMeter {
    #[must_use]
    pub fn from_telemetry(
        id: impl Into<ElementId>,
        reader: Arc<dyn RealtimeTelemetryReader>,
        track_index: usize,
    ) -> Self {
        let mut style = StyleRefinement::default();
        style.size.width = Some(px(10.0).into());
        style.size.height = Some(px(48.0).into());
        Self {
            id: id.into(),
            source: MeterSource::Telemetry {
                reader,
                track_index,
            },
            orientation: MeterOrientation::Vertical,
            style,
        }
    }

    #[must_use]
    pub fn from_frame(id: impl Into<ElementId>, frame: StereoPeakRms) -> Self {
        let mut style = StyleRefinement::default();
        style.size.width = Some(px(10.0).into());
        style.size.height = Some(px(48.0).into());
        Self {
            id: id.into(),
            source: MeterSource::Static(frame),
            orientation: MeterOrientation::Vertical,
            style,
        }
    }

    #[must_use]
    pub fn orientation(mut self, orientation: MeterOrientation) -> Self {
        self.orientation = orientation;
        self
    }

    /// Samples the latest [`StereoPeakRms`] frame without heap allocation or locks.
    #[must_use]
    pub fn sample_frame(&self) -> StereoPeakRms {
        match &self.source {
            MeterSource::Static(frame) => *frame,
            MeterSource::Telemetry {
                reader,
                track_index,
            } => {
                if *track_index >= MOCK_MAX_TRACK_METERS {
                    return StereoPeakRms::default();
                }
                let mut stack_slots = [StereoPeakRms::default(); MOCK_MAX_TRACK_METERS];
                let end = *track_index + 1;
                reader.read_track_meters(&mut stack_slots[..end]);
                stack_slots[*track_index]
            }
        }
    }

    /// Maps linear amplitude (`0.0..=2.0+`) to visual bar fill ratio (`0.0..=1.0`, `-60..+6 dBFS`).
    #[must_use]
    pub fn amplitude_to_meter_ratio(linear: f32) -> f32 {
        if !linear.is_finite() || linear <= 0.0 {
            return 0.0;
        }
        let dbfs = 20.0 * linear.log10();
        if dbfs <= MIN_METER_DBFS {
            return 0.0;
        }
        ((dbfs - MIN_METER_DBFS) / (MAX_METER_DBFS - MIN_METER_DBFS)).clamp(0.0, 1.0)
    }

    /// Returns `true` when either stereo channel reaches or exceeds digital full-scale (`1.0` linear / `0 dBFS`).
    #[must_use]
    pub fn is_clipping(frame: StereoPeakRms) -> bool {
        (frame.peak_l.is_finite() && frame.peak_l >= 1.0)
            || (frame.peak_r.is_finite() && frame.peak_r >= 1.0)
    }
}

impl Styled for PeakMeter {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}

impl IntoElement for PeakMeter {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for PeakMeter {
    type RequestLayoutState = Style;
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.refine(&self.style);
        let layout_id = window.request_layout(style.clone(), [], cx);
        (layout_id, style)
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Self::PrepaintState {
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        style: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let frame = self.sample_frame();
        let orientation = self.orientation;
        style.paint(bounds, window, cx, |window, cx| {
            let theme = StudioTheme::global_or_default(cx);
            let x = f32::from(bounds.origin.x);
            let y = f32::from(bounds.origin.y);
            let w = f32::from(bounds.size.width).max(2.0);
            let h = f32::from(bounds.size.height).max(2.0);

            window.paint_quad(fill(bounds, theme.meter_trough));

            let channels = [(frame.rms_l, frame.peak_l), (frame.rms_r, frame.peak_r)];
            let gap = 1.0_f32;

            match orientation {
                MeterOrientation::Vertical => {
                    let lane_w = ((w - gap) * 0.5).max(1.0);
                    for (idx, (rms, peak)) in channels.into_iter().enumerate() {
                        let lane_x = x + (idx as f32) * (lane_w + gap);
                        let rms_ratio = Self::amplitude_to_meter_ratio(rms);
                        let peak_ratio = Self::amplitude_to_meter_ratio(peak);
                        let bar_color = if peak >= 1.0 {
                            theme.meter_clip
                        } else if peak >= 0.70 {
                            theme.meter_warn
                        } else {
                            theme.meter_nominal
                        };

                        let rms_h = rms_ratio * h;
                        if rms_h > 0.5 {
                            window.paint_quad(fill(
                                Bounds::new(
                                    point(px(lane_x), px(y + (h - rms_h))),
                                    size(px(lane_w), px(rms_h)),
                                ),
                                bar_color,
                            ));
                        }

                        if peak_ratio > 0.02 {
                            let tick_y = (y + (1.0 - peak_ratio) * h).clamp(y, (y + h - 1.5).max(y));
                            window.paint_quad(fill(
                                Bounds::new(point(px(lane_x), px(tick_y)), size(px(lane_w), px(1.5))),
                                theme.meter_rms_overlay,
                            ));
                        }

                        if peak.is_finite() && peak >= 1.0 {
                            window.paint_quad(fill(
                                Bounds::new(
                                    point(px(lane_x), px(y)),
                                    size(px(lane_w), px(2.5_f32.min(h))),
                                ),
                                theme.meter_clip,
                            ));
                        }
                    }
                }
                MeterOrientation::Horizontal => {
                    let lane_h = ((h - gap) * 0.5).max(1.0);
                    for (idx, (rms, peak)) in channels.into_iter().enumerate() {
                        let lane_y = y + (idx as f32) * (lane_h + gap);
                        let rms_ratio = Self::amplitude_to_meter_ratio(rms);
                        let peak_ratio = Self::amplitude_to_meter_ratio(peak);
                        let bar_color = if peak >= 1.0 {
                            theme.meter_clip
                        } else if peak >= 0.70 {
                            theme.meter_warn
                        } else {
                            theme.meter_nominal
                        };

                        let rms_w = rms_ratio * w;
                        if rms_w > 0.5 {
                            window.paint_quad(fill(
                                Bounds::new(
                                    point(px(x), px(lane_y)),
                                    size(px(rms_w), px(lane_h)),
                                ),
                                bar_color,
                            ));
                        }

                        if peak_ratio > 0.02 {
                            let tick_x = (x + peak_ratio * w).clamp(x, (x + w - 1.5).max(x));
                            window.paint_quad(fill(
                                Bounds::new(point(px(tick_x), px(lane_y)), size(px(1.5), px(lane_h))),
                                theme.meter_rms_overlay,
                            ));
                        }

                        if peak.is_finite() && peak >= 1.0 {
                            let cap_w = 2.5_f32.min(w);
                            window.paint_quad(fill(
                                Bounds::new(
                                    point(px(x + w - cap_w), px(lane_y)),
                                    size(px(cap_w), px(lane_h)),
                                ),
                                theme.meter_clip,
                            ));
                        }
                    }
                }
            }
        });
    }
}
