use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use gpui::prelude::*;
use gpui::{
    ClickEvent, Context, Entity, Modifiers, Render, TestAppContext, VisualTestContext, Window, div,
    px, rgb,
};
use isor_protocol::{
    MAX_GAIN_DB, MIN_GAIN_DB, MOCK_MAX_TRACK_METERS, MockTelemetry, RealtimeTelemetryReader,
    StereoPeakRms,
};
use isor_ui_kit::{
    Fader, FaderChangeEvent, FaderDb, FaderOrientation, MeterOrientation, NormalizedValue,
    PeakMeter, RotaryKnob, StudioButton, StudioButtonSize, StudioButtonVariant, StudioTheme,
    UNITY_GAIN_NORMALIZED, UiKitError, db_to_normalized, format_gain_db, normalized_to_db,
    parse_hex_color,
};

struct CountingTelemetry {
    inner: MockTelemetry,
    meter_reads: AtomicUsize,
}

impl CountingTelemetry {
    fn new() -> Self {
        Self {
            inner: MockTelemetry::default(),
            meter_reads: AtomicUsize::new(0),
        }
    }

    fn read_count(&self) -> usize {
        self.meter_reads.load(Ordering::Relaxed)
    }
}

impl RealtimeTelemetryReader for CountingTelemetry {
    fn playhead_samples(&self) -> u64 {
        self.inner.playhead_samples()
    }

    fn sample_rate(&self) -> u32 {
        self.inner.sample_rate()
    }

    fn read_track_meters(&self, out: &mut [StereoPeakRms]) {
        self.meter_reads.fetch_add(1, Ordering::Relaxed);
        self.inner.read_track_meters(out);
    }

    fn rt_cpu_load_permille(&self) -> u16 {
        self.inner.rt_cpu_load_permille()
    }
}

struct ControlHarnessView {
    telemetry: Arc<CountingTelemetry>,
    clicks: usize,
    knob_value: NormalizedValue,
    fader_gain_db: f32,
}

impl ControlHarnessView {
    fn new(telemetry: Arc<CountingTelemetry>) -> Self {
        Self {
            telemetry,
            clicks: 0,
            knob_value: NormalizedValue::HALF,
            fader_gain_db: 0.0,
        }
    }
}

impl Render for ControlHarnessView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let reader: Arc<dyn RealtimeTelemetryReader> = Arc::clone(&self.telemetry) as _;

        div()
            .size_full()
            .w(px(640.0))
            .h(px(480.0))
            .flex()
            .flex_row()
            .gap(px(12.0))
            .child(
                StudioButton::new("btn-enabled", "Play")
                    .variant(StudioButtonVariant::Play)
                    .size(StudioButtonSize::Regular)
                    .active(self.clicks > 0)
                    .debug_selector("btn-enabled")
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.clicks += 1;
                        cx.notify();
                    })),
            )
            .child(
                StudioButton::new("btn-disabled", "Disabled")
                    .variant(StudioButtonVariant::Danger)
                    .size(StudioButtonSize::Compact)
                    .disabled(true)
                    .debug_selector("btn-disabled")
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.clicks += 100;
                        cx.notify();
                    })),
            )
            .child(
                RotaryKnob::new("knob-macro", "Warmth", self.knob_value.get())
                    .default_value(0.25)
                    .debug_selector("knob-macro")
                    .on_change(cx.listener(|this, next: &NormalizedValue, _, cx| {
                        this.knob_value = *next;
                        cx.notify();
                    })),
            )
            .child(
                RotaryKnob::new("knob-pan", "Pan", 0.5)
                    .bipolar(true)
                    .disabled(true)
                    .debug_selector("knob-pan-disabled")
                    .on_change(cx.listener(|this, next: &NormalizedValue, _, cx| {
                        this.knob_value = *next;
                        cx.notify();
                    })),
            )
            .child(
                Fader::from_db("fader-ch1", self.fader_gain_db)
                    .orientation(FaderOrientation::Vertical)
                    .debug_selector("fader-ch1")
                    .on_change(cx.listener(|this, evt: &FaderChangeEvent, _, cx| {
                        this.fader_gain_db = evt.gain_db;
                        cx.notify();
                    })),
            )
            .child(
                Fader::from_normalized("fader-horiz", 0.5)
                    .orientation(FaderOrientation::Horizontal)
                    .length(px(90.0))
                    .thickness(px(16.0)),
            )
            .child(
                PeakMeter::from_telemetry("meter-vert", Arc::clone(&reader), 0)
                    .orientation(MeterOrientation::Vertical)
                    .w(px(12.0))
                    .h(px(64.0)),
            )
            .child(
                PeakMeter::from_frame(
                    "meter-horiz-clip",
                    StereoPeakRms {
                        peak_l: 1.05,
                        peak_r: 0.8,
                        rms_l: 0.75,
                        rms_r: 0.5,
                    },
                )
                .orientation(MeterOrientation::Horizontal)
                .w(px(64.0))
                .h(px(12.0)),
            )
    }
}

#[test]
fn studio_theme_and_hex_color_parsing_validate_inputs() {
    let theme = StudioTheme::dark_metal();
    assert_eq!(theme, StudioTheme::default());
    assert_eq!(parse_hex_color("#34d399"), Ok(rgb(0x34d399)));
    assert!(parse_hex_color("  #4EA1FFFF ").is_ok());

    assert_eq!(
        parse_hex_color("34d399"),
        Err(UiKitError::InvalidHexColor("34d399".to_owned()))
    );
    assert_eq!(
        parse_hex_color("#12345"),
        Err(UiKitError::InvalidHexColor("#12345".to_owned()))
    );
    assert_eq!(
        parse_hex_color("#ZZZZZZ"),
        Err(UiKitError::InvalidHexColor("#ZZZZZZ".to_owned()))
    );
}

#[test]
fn normalized_value_and_rotary_knob_math_respect_invariants() {
    assert_eq!(NormalizedValue::new(0.0), Ok(NormalizedValue::ZERO));
    assert_eq!(NormalizedValue::new(0.5), Ok(NormalizedValue::HALF));
    assert_eq!(NormalizedValue::new(1.0), Ok(NormalizedValue::ONE));
    assert!(matches!(
        NormalizedValue::new(f32::NAN),
        Err(UiKitError::NonFinite { .. })
    ));
    assert!(matches!(
        NormalizedValue::new(-0.01),
        Err(UiKitError::OutOfRange { .. })
    ));
    assert!(matches!(
        NormalizedValue::try_from(1.01_f32),
        Err(UiKitError::OutOfRange { .. })
    ));
    assert_eq!(NormalizedValue::clamped(f32::NAN), NormalizedValue::ZERO);
    assert_eq!(NormalizedValue::clamped(2.5), NormalizedValue::ONE);

    let min_rad = RotaryKnob::angle_radians_for(NormalizedValue::ZERO);
    let max_rad = RotaryKnob::angle_radians_for(NormalizedValue::ONE);
    assert!((min_rad - RotaryKnob::MIN_SWEEP_RAD).abs() < 1e-5);
    assert!((max_rad - RotaryKnob::MAX_SWEEP_RAD).abs() < 1e-5);

    let dragged_up = RotaryKnob::apply_vertical_drag(NormalizedValue::HALF, -70.0, 140.0);
    assert!((dragged_up.get() - 1.0).abs() < 1e-4);
    let dragged_down = RotaryKnob::apply_vertical_drag(NormalizedValue::HALF, 140.0, 140.0);
    assert_eq!(dragged_down, NormalizedValue::ZERO);
    assert_eq!(
        RotaryKnob::apply_vertical_drag(NormalizedValue::HALF, 20.0, 0.0),
        NormalizedValue::HALF
    );

    assert_eq!(RotaryKnob::pan_to_normalized(-1.0), NormalizedValue::ZERO);
    assert_eq!(RotaryKnob::pan_to_normalized(0.0), NormalizedValue::HALF);
    assert_eq!(RotaryKnob::pan_to_normalized(1.0), NormalizedValue::ONE);
    assert!((RotaryKnob::normalized_to_pan(NormalizedValue::HALF)).abs() < 1e-5);
}

#[test]
fn fader_db_and_normalized_taper_round_trip() {
    assert_eq!(FaderDb::new(0.0), Ok(FaderDb::UNITY));
    assert_eq!(FaderDb::new(MIN_GAIN_DB), Ok(FaderDb::SILENCE));
    assert!(FaderDb::new(MAX_GAIN_DB).is_ok());
    assert!(matches!(
        FaderDb::new(MIN_GAIN_DB - 1.0),
        Err(UiKitError::OutOfRange { .. })
    ));
    assert!(matches!(
        FaderDb::new(MAX_GAIN_DB + 1.0),
        Err(UiKitError::OutOfRange { .. })
    ));

    let unity_norm = db_to_normalized(0.0);
    assert!((unity_norm.get() - UNITY_GAIN_NORMALIZED).abs() < 1e-4);
    assert!((normalized_to_db(unity_norm)).abs() < 1e-3);
    assert_eq!(db_to_normalized(MIN_GAIN_DB), NormalizedValue::ZERO);
    assert_eq!(db_to_normalized(MAX_GAIN_DB), NormalizedValue::ONE);

    for sample_db in [-48.0_f32, -24.0, -6.0, 0.0, 6.0, 12.0] {
        let round_trip = normalized_to_db(db_to_normalized(sample_db));
        assert!(
            (round_trip - sample_db).abs() <= 0.15,
            "expected {sample_db} dB round-trip, got {round_trip}"
        );
    }

    assert_eq!(format_gain_db(MIN_GAIN_DB), "-inf dB");
    assert_eq!(format_gain_db(0.0), "0.0 dB");
    assert_eq!(format_gain_db(6.0), "+6.0 dB");
    assert_eq!(format_gain_db(-12.5), "-12.5 dB");
}

#[test]
fn peak_meter_mapping_and_bounds_safe_sampling() {
    assert_eq!(PeakMeter::amplitude_to_meter_ratio(0.0), 0.0);
    assert_eq!(PeakMeter::amplitude_to_meter_ratio(-1.0), 0.0);
    assert_eq!(PeakMeter::amplitude_to_meter_ratio(f32::NAN), 0.0);
    let zero_dbfs = PeakMeter::amplitude_to_meter_ratio(1.0);
    assert!(zero_dbfs > 0.85 && zero_dbfs < 1.0);
    assert_eq!(PeakMeter::amplitude_to_meter_ratio(4.0), 1.0);

    assert!(!PeakMeter::is_clipping(StereoPeakRms {
        peak_l: 0.99,
        peak_r: 0.5,
        rms_l: 0.4,
        rms_r: 0.3,
    }));
    assert!(PeakMeter::is_clipping(StereoPeakRms {
        peak_l: 0.2,
        peak_r: 1.0,
        rms_l: 0.2,
        rms_r: 0.7,
    }));

    let telemetry = Arc::new(MockTelemetry::default());
    telemetry.set_track_meters(&[StereoPeakRms {
        peak_l: 0.8,
        peak_r: 0.6,
        rms_l: 0.5,
        rms_r: 0.4,
    }]);

    let valid_meter = PeakMeter::from_telemetry(
        "m0",
        Arc::clone(&telemetry) as Arc<dyn RealtimeTelemetryReader>,
        0,
    );
    assert_eq!(valid_meter.sample_frame().peak_l, 0.8);

    let out_of_bounds_meter = PeakMeter::from_telemetry(
        "m-oob",
        telemetry as Arc<dyn RealtimeTelemetryReader>,
        MOCK_MAX_TRACK_METERS + 8,
    );
    assert_eq!(out_of_bounds_meter.sample_frame(), StereoPeakRms::default());
}

#[gpui::test]
fn headless_controls_interactive_callbacks_and_lock_free_meter_paint(cx: &mut TestAppContext) {
    let telemetry = Arc::new(CountingTelemetry::new());
    telemetry.inner.set_track_meters(&[StereoPeakRms {
        peak_l: 0.5,
        peak_r: 0.5,
        rms_l: 0.3,
        rms_r: 0.3,
    }]);

    cx.update(|app| {
        let mut custom_theme = StudioTheme::dark_metal();
        custom_theme.accent_play = rgb(0x10b981);
        app.set_global(custom_theme);
        assert_eq!(
            StudioTheme::global_or_default(app).accent_play,
            rgb(0x10b981)
        );
    });

    let notify_counter = Arc::new(AtomicUsize::new(0));
    let notify_counter_observer = Arc::clone(&notify_counter);

    let telemetry_for_view = Arc::clone(&telemetry);
    let (view, vcx): (Entity<ControlHarnessView>, &mut VisualTestContext) =
        cx.add_window_view(|_window, _cx| ControlHarnessView::new(telemetry_for_view));

    let _sub = vcx.update(|_window, app| {
        app.observe(&view, move |_, _| {
            notify_counter_observer.fetch_add(1, Ordering::Relaxed);
        })
    });

    vcx.run_until_parked();
    let reads_after_initial_paint = telemetry.read_count();
    assert!(
        reads_after_initial_paint >= 1,
        "PeakMeter::paint must poll RealtimeTelemetryReader during initial draw"
    );
    assert_eq!(
        notify_counter.load(Ordering::Relaxed),
        0,
        "PeakMeter paint must never emit cx.notify() on parent entities"
    );

    // Update atomic telemetry frames and trigger a window redraw without touching entity state.
    telemetry.inner.set_track_meters(&[StereoPeakRms {
        peak_l: 1.02,
        peak_r: 0.92,
        rms_l: 0.72,
        rms_r: 0.68,
    }]);
    vcx.update(|window, _app| {
        window.refresh();
    });
    vcx.run_until_parked();

    assert!(
        telemetry.read_count() > reads_after_initial_paint,
        "PeakMeter::paint must re-sample updated telemetry on frame refresh"
    );
    assert_eq!(
        notify_counter.load(Ordering::Relaxed),
        0,
        "120Hz meter refreshes must cause zero entity notifications"
    );

    // Click enabled StudioButton vs disabled StudioButton.
    let enabled_bounds = vcx
        .debug_bounds("btn-enabled")
        .unwrap_or_else(|| panic!("missing btn-enabled bounds"));
    vcx.simulate_click(enabled_bounds.center(), Modifiers::none());
    vcx.run_until_parked();
    assert_eq!(view.read_with(vcx, |v, _| v.clicks), 1);

    let disabled_bounds = vcx
        .debug_bounds("btn-disabled")
        .unwrap_or_else(|| panic!("missing btn-disabled bounds"));
    vcx.simulate_click(disabled_bounds.center(), Modifiers::none());
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |v, _| v.clicks),
        1,
        "disabled StudioButton must suppress click callbacks"
    );

    // Click RotaryKnob (steps +0.1 from 0.5 -> 0.6), then Alt+Click resets to default (0.25).
    let knob_bounds = vcx
        .debug_bounds("knob-macro")
        .unwrap_or_else(|| panic!("missing knob-macro bounds"));
    vcx.simulate_click(knob_bounds.center(), Modifiers::none());
    vcx.run_until_parked();
    let stepped_knob = view.read_with(vcx, |v, _| v.knob_value.get());
    assert!((stepped_knob - 0.6).abs() < 1e-3);

    vcx.simulate_click(
        knob_bounds.center(),
        Modifiers {
            alt: true,
            ..Modifiers::none()
        },
    );
    vcx.run_until_parked();
    let reset_knob = view.read_with(vcx, |v, _| v.knob_value.get());
    assert!((reset_knob - 0.25).abs() < 1e-3);

    // Click Fader (steps +0.05 normalized above unity 0.75 -> positive dB), then Alt+Click resets to 0.0 dB.
    let fader_bounds = vcx
        .debug_bounds("fader-ch1")
        .unwrap_or_else(|| panic!("missing fader-ch1 bounds"));
    vcx.simulate_click(fader_bounds.center(), Modifiers::none());
    vcx.run_until_parked();
    let boosted_db = view.read_with(vcx, |v, _| v.fader_gain_db);
    assert!(boosted_db > 0.0, "expected boosted gain_db > 0.0, got {boosted_db}");

    vcx.simulate_click(
        fader_bounds.center(),
        Modifiers {
            alt: true,
            ..Modifiers::none()
        },
    );
    vcx.run_until_parked();
    let reset_db = view.read_with(vcx, |v, _| v.fader_gain_db);
    assert!(reset_db.abs() < 1e-3, "expected reset to 0.0 dB, got {reset_db}");
}
