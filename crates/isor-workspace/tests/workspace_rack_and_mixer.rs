use std::sync::Arc;

use gpui::{
    App, Bounds, Entity, Modifiers, MouseButton, MouseDownEvent, MouseUpEvent, Pixels, Point,
    TestAppContext, VisualTestContext, WindowHandle, point, px, size,
};
use isor_core::TrackId;
use isor_mixer_ui::{
    CHORUS_DELAY_SYNC_PARAM_KEY, MIXER_MASTER_CEILING_CYCLE_SELECTOR,
    MIXER_MASTER_CEILING_DOWN_SELECTOR, MIXER_MASTER_CEILING_UP_SELECTOR,
    MIXER_MASTER_FADER_SELECTOR, add_fx_selector, fx_bypass_selector, fx_delay_div_selector,
    fx_move_left_selector, fx_move_right_selector, fx_remove_selector,
    instrument_param_knob_selector, instrument_select_selector, macro_knob_selector,
    mixer_fader_selector, mixer_hpf_selector, mixer_mute_selector, mixer_pan_selector,
    mixer_select_selector, mixer_sidechain_selector, mixer_solo_selector,
};
use isor_protocol::{
    CoreFxKind, CoreInstrumentKind, DelaySyncDivision, MockStudioBackend, SessionViewSnapshot,
    StereoPeakRms, TrackKind, TrackSnapshot,
};
use isor_workspace::{InspectorTab, IsorWorkspace, open_workspace_window};

fn build_workspace_rack_mixer_fixture() -> SessionViewSnapshot {
    let mut drums = TrackSnapshot::new(
        TrackId::new("trk_drums").expect("trk_drums"),
        "Drums",
        TrackKind::Midi,
    )
    .expect("valid drums");
    drums.register_hint = Some(Arc::from("percussion"));

    let bass = TrackSnapshot::new(
        TrackId::new("trk_bass").expect("trk_bass"),
        "Bass",
        TrackKind::Midi,
    )
    .expect("valid bass");

    let keys = TrackSnapshot::new(
        TrackId::new("trk_keys").expect("trk_keys"),
        "Keys",
        TrackKind::Midi,
    )
    .expect("valid keys");

    SessionViewSnapshot {
        tracks: Arc::from(vec![Arc::new(drums), Arc::new(bass), Arc::new(keys)]),
        ..SessionViewSnapshot::default()
    }
}

fn center_of(bounds: Bounds<Pixels>) -> Point<Pixels> {
    point(
        bounds.origin.x + bounds.size.width * 0.5,
        bounds.origin.y + bounds.size.height * 0.5,
    )
}

fn click_selector(vcx: &mut VisualTestContext, selector: &'static str) {
    let bounds = vcx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("expected selector '{selector}' in workspace layout"));
    vcx.simulate_click(center_of(bounds), Modifiers::none());
    vcx.run_until_parked();
}

fn double_click_selector(vcx: &mut VisualTestContext, selector: &'static str) {
    let bounds = vcx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("expected selector '{selector}' in workspace layout"));
    let position = center_of(bounds);
    vcx.simulate_event(MouseDownEvent {
        position,
        button: MouseButton::Left,
        modifiers: Modifiers::none(),
        click_count: 2,
        first_mouse: false,
    });
    vcx.simulate_event(MouseUpEvent {
        position,
        button: MouseButton::Left,
        modifiers: Modifiers::none(),
        click_count: 2,
    });
    vcx.run_until_parked();
}

#[test]
fn open_workspace_window_helper_exports_expected_signature() {
    type LauncherFn =
        fn(&mut App, MockStudioBackend, SessionViewSnapshot) -> gpui::Result<WindowHandle<IsorWorkspace>>;
    let launcher: LauncherFn = open_workspace_window::<MockStudioBackend>;
    assert_ne!(launcher as usize, 0);
}

#[gpui::test]
fn workspace_tab2_macro_rack_edits_and_cmd_z_cmd_shift_z_undo_redo(cx: &mut TestAppContext) {
    let snap = build_workspace_rack_mixer_fixture();
    let backend = MockStudioBackend::new(snap.clone());

    let (view, vcx): (Entity<IsorWorkspace>, &mut VisualTestContext) =
        cx.add_window_view(|window, cx| IsorWorkspace::new(backend.clone(), snap, window, cx));
    vcx.simulate_resize(size(px(1440.0), px(900.0)));
    vcx.run_until_parked();

    // Collapse Zone 4 Crew Dock (`Cmd+J`) so the full horizontal device chain is visible in 1440px,
    // and ensure Tab 2 (`MacroRackAndDevices`) is active.
    vcx.simulate_keystrokes("cmd-j");
    vcx.run_until_parked();
    click_selector(vcx, "tab-macro-rack");
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.active_inspector_tab()),
        InspectorTab::MacroRackAndDevices
    );

    // Select track 1 (`trk_bass`) programmatically and redraw.
    let bass_id = TrackId::new("trk_bass").expect("trk_bass");
    view.update(vcx, |ws, cx| {
        ws.select_track(Some(bass_id.clone()), cx);
    });
    vcx.simulate_resize(size(px(1442.0), px(900.0)));
    vcx.run_until_parked();

    // 1. Switch instrument on `trk_bass` to `IsorPoly`, then adjust instrument param 0 (`cutoff_hz`).
    click_selector(vcx, instrument_select_selector(CoreInstrumentKind::Poly));
    assert_eq!(
        view.read_with(vcx, |ws, _| {
            ws.snapshot().tracks[1].resolved_rack().instrument.kind.as_core()
        }),
        Some(CoreInstrumentKind::Poly)
    );

    click_selector(
        vcx,
        instrument_param_knob_selector(0).expect("inst param 0"),
    );
    assert!(
        view.read_with(vcx, |ws, _| {
            ws.snapshot().tracks[1]
                .resolved_rack()
                .instrument
                .params
                .contains_key("cutoff_hz")
        }),
        "instrument knob click must update IsorWorkspace snapshot via SetRackInstrumentParam"
    );

    // 2. Adjust Smart Macro slot 1 (`SetMacroValue`), verify Cmd+Z Undo and Cmd+Shift+Z Redo!
    let (_, macro_before) = view.read_with(vcx, |ws, _| {
        ws.snapshot().tracks[1]
            .resolved_rack()
            .macro_value_or_default(1)
    });
    click_selector(vcx, macro_knob_selector(1).expect("macro 1"));
    let (_, macro_after) = view.read_with(vcx, |ws, _| {
        ws.snapshot().tracks[1]
            .resolved_rack()
            .macro_value_or_default(1)
    });
    assert!((macro_after - macro_before).abs() > 0.05);

    vcx.simulate_keystrokes("cmd-z");
    vcx.run_until_parked();
    let (_, macro_undone) = view.read_with(vcx, |ws, _| {
        ws.snapshot().tracks[1]
            .resolved_rack()
            .macro_value_or_default(1)
    });
    assert!((macro_undone - macro_before).abs() < 1e-4);

    vcx.simulate_keystrokes("cmd-shift-z");
    vcx.run_until_parked();
    let (_, macro_redone) = view.read_with(vcx, |ws, _| {
        ws.snapshot().tracks[1]
            .resolved_rack()
            .macro_value_or_default(1)
    });
    assert!((macro_redone - macro_after).abs() < 1e-4);

    // Double-click macro 1 resets to 0.5.
    double_click_selector(vcx, macro_knob_selector(1).expect("macro 1"));
    let (_, macro_reset) = view.read_with(vcx, |ws, _| {
        ws.snapshot().tracks[1]
            .resolved_rack()
            .macro_value_or_default(1)
    });
    assert!((macro_reset - 0.5).abs() < 1e-4);

    // 3. Clear default FX, add ParametricEq4 + ChorusDelay, bypass, reorder, set DelaySyncDivision, remove, and Undo/Redo!
    while !view.read_with(vcx, |ws, _| {
        ws.snapshot().tracks[1].resolved_rack().fx_chain.is_empty()
    }) {
        click_selector(vcx, fx_remove_selector(0).expect("remove fx 0"));
    }

    click_selector(vcx, add_fx_selector(CoreFxKind::ParametricEq4));
    click_selector(vcx, add_fx_selector(CoreFxKind::ChorusDelay));
    assert_eq!(
        view.read_with(vcx, |ws, _| {
            ws.snapshot().tracks[1].resolved_rack().fx_chain.len()
        }),
        2
    );

    // Switch ChorusDelay (`slot 1`) sync division to `1/16`.
    click_selector(
        vcx,
        fx_delay_div_selector(1, DelaySyncDivision::Sixteenth).expect("div 1/16"),
    );
    let div_val = view.read_with(vcx, |ws, _| {
        ws.snapshot().tracks[1].resolved_rack().fx_chain[1]
            .params
            .get(CHORUS_DELAY_SYNC_PARAM_KEY)
            .copied()
            .expect("note_div present")
    });
    assert_eq!(
        DelaySyncDivision::from_param_value(div_val),
        DelaySyncDivision::Sixteenth
    );

    // Bypass slot 0, reorder slot 0 right -> slot 1, then move back left -> slot 0.
    click_selector(vcx, fx_bypass_selector(0).expect("bypass 0"));
    assert!(!view.read_with(vcx, |ws, _| {
        ws.snapshot().tracks[1].resolved_rack().fx_chain[0].enabled
    }));

    click_selector(vcx, fx_move_right_selector(0).expect("move right 0"));
    assert_eq!(
        view.read_with(vcx, |ws, _| {
            ws.snapshot().tracks[1].resolved_rack().fx_chain[0]
                .kind
                .as_core()
        }),
        Some(CoreFxKind::ChorusDelay)
    );
    click_selector(vcx, fx_move_left_selector(1).expect("move left 1"));
    assert_eq!(
        view.read_with(vcx, |ws, _| {
            ws.snapshot().tracks[1].resolved_rack().fx_chain[0]
                .kind
                .as_core()
        }),
        Some(CoreFxKind::ParametricEq4)
    );

    // Remove slot 1 (`ChorusDelay`), then Undo (`Cmd+Z`) and Redo (`Cmd+Shift+Z`).
    click_selector(vcx, fx_remove_selector(1).expect("remove 1"));
    assert_eq!(
        view.read_with(vcx, |ws, _| {
            ws.snapshot().tracks[1].resolved_rack().fx_chain.len()
        }),
        1
    );

    vcx.simulate_keystrokes("cmd-z");
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| {
            ws.snapshot().tracks[1].resolved_rack().fx_chain.len()
        }),
        2
    );

    vcx.simulate_keystrokes("cmd-shift-z");
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| {
            ws.snapshot().tracks[1].resolved_rack().fx_chain.len()
        }),
        1
    );
}

#[gpui::test]
fn workspace_tab3_mixer_acyclic_sidechain_live_midi_wake_and_zero_notify_120hz_meters(
    cx: &mut TestAppContext,
) {
    let snap = build_workspace_rack_mixer_fixture();
    let backend = MockStudioBackend::new(snap.clone());

    let (view, vcx): (Entity<IsorWorkspace>, &mut VisualTestContext) =
        cx.add_window_view(|window, cx| IsorWorkspace::new(backend.clone(), snap, window, cx));
    vcx.simulate_resize(size(px(1440.0), px(900.0)));
    vcx.run_until_parked();

    // Switch Zone 3 to Tab 3 (`Mixer`).
    click_selector(vcx, "tab-mixer");
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.active_inspector_tab()),
        InspectorTab::Mixer
    );

    // 1. Select `trk_bass` (`strip 1`) via mixer strip button and verify Mute, Solo, HPF, Pan, and Fader.
    click_selector(vcx, mixer_select_selector(1).expect("select strip 1"));
    assert_eq!(
        view.read_with(vcx, |ws, _| {
            ws.selected_track_id().map(|tid| tid.as_str().to_owned())
        })
        .as_deref(),
        Some("trk_bass")
    );

    click_selector(vcx, mixer_mute_selector(1).expect("mute 1"));
    assert!(view.read_with(vcx, |ws, _| ws.snapshot().tracks[1].mute));
    click_selector(vcx, mixer_mute_selector(1).expect("unmute 1"));
    assert!(!view.read_with(vcx, |ws, _| ws.snapshot().tracks[1].mute));

    click_selector(vcx, mixer_solo_selector(1).expect("solo 1"));
    assert!(view.read_with(vcx, |ws, _| ws.snapshot().tracks[1].solo));

    click_selector(vcx, mixer_hpf_selector(1).expect("hpf 1"));
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().tracks[1].hpf_hz),
        Some(40.0)
    );

    click_selector(vcx, mixer_pan_selector(1).expect("pan 1"));
    assert!(view.read_with(vcx, |ws, _| ws.snapshot().tracks[1].pan > 0.15));
    double_click_selector(vcx, mixer_pan_selector(1).expect("pan 1"));
    assert!(view.read_with(vcx, |ws, _| ws.snapshot().tracks[1].pan.abs() < 1e-4));

    click_selector(vcx, mixer_fader_selector(1).expect("fader 1"));
    assert!(view.read_with(vcx, |ws, _| ws.snapshot().tracks[1].gain_db > 1.0));
    double_click_selector(vcx, mixer_fader_selector(1).expect("fader 1"));
    assert!(view.read_with(vcx, |ws, _| ws.snapshot().tracks[1].gain_db.abs() < 0.05));

    // 2. Acyclic sidechain cycling: set `trk_bass <- trk_drums`, then verify `trk_drums` skips self and `trk_bass`, picking `trk_keys`.
    click_selector(vcx, mixer_sidechain_selector(1).expect("sc bass <- drums"));
    assert_eq!(
        view.read_with(vcx, |ws, _| {
            ws.snapshot().tracks[1]
                .sidechain
                .as_ref()
                .map(|sc| sc.source_track_id.as_str().to_owned())
        })
        .as_deref(),
        Some("trk_drums")
    );

    click_selector(vcx, mixer_sidechain_selector(0).expect("sc drums -> keys"));
    assert_eq!(
        view.read_with(vcx, |ws, _| {
            ws.snapshot().tracks[0]
                .sidechain
                .as_ref()
                .map(|sc| sc.source_track_id.as_str().to_owned())
        })
        .as_deref(),
        Some("trk_keys")
    );

    // 3. Master Bus gain fader and limiter ceiling controls.
    click_selector(vcx, MIXER_MASTER_FADER_SELECTOR);
    assert!(view.read_with(vcx, |ws, _| ws.snapshot().master.gain_db > 1.0));
    double_click_selector(vcx, MIXER_MASTER_FADER_SELECTOR);
    assert!(view.read_with(vcx, |ws, _| ws.snapshot().master.gain_db.abs() < 0.05));

    let ceil0 = view.read_with(vcx, |ws, _| ws.snapshot().master.limiter_ceiling_dbtp);
    click_selector(vcx, MIXER_MASTER_CEILING_DOWN_SELECTOR);
    assert!(view.read_with(vcx, |ws, _| ws.snapshot().master.limiter_ceiling_dbtp < ceil0));
    click_selector(vcx, MIXER_MASTER_CEILING_UP_SELECTOR);
    click_selector(vcx, MIXER_MASTER_CEILING_CYCLE_SELECTOR);

    // 4. 120Hz Lock-Free PeakMeter & MixerMeterPaintProbe with ZERO cx.notify() entity re-renders.
    let probe = view.read_with(vcx, |ws, _| Arc::clone(ws.mixer_meter_probe()));
    let renders_before_burst = view.read_with(vcx, |ws, _| ws.render_count());
    let paints_before_burst = probe.paint_count();

    for step in 1..=120_u32 {
        let ratio = (step as f32) / 120.0;
        backend.mock_telemetry().set_rt_playing(true);
        backend.mock_telemetry().set_track_meter(
            0,
            StereoPeakRms {
                peak_l: 0.75 * ratio,
                peak_r: 0.70 * ratio,
                rms_l: 0.45 * ratio,
                rms_r: 0.42 * ratio,
            },
        );
        backend.mock_telemetry().set_track_meter(
            1,
            StereoPeakRms {
                peak_l: 0.60 * ratio,
                peak_r: 0.58 * ratio,
                rms_l: 0.36 * ratio,
                rms_r: 0.34 * ratio,
            },
        );
        backend.mock_telemetry().set_master_meter(StereoPeakRms {
            peak_l: 0.88 * ratio,
            peak_r: 0.85 * ratio,
            rms_l: 0.55 * ratio,
            rms_r: 0.53 * ratio,
        });
    }
    vcx.run_until_parked();

    assert_eq!(
        view.read_with(vcx, |ws, _| ws.render_count()),
        renders_before_burst,
        "120 RT audio telemetry bursts must produce ZERO cx.notify() re-renders on IsorWorkspace"
    );

    vcx.simulate_resize(size(px(1446.0), px(900.0)));
    vcx.run_until_parked();
    assert!(probe.paint_count() > paints_before_burst);
    assert!(probe.last_requested_animation_frame());
    assert_eq!(probe.last_track_peaks(0), Some((0.75, 0.70)));
    assert_eq!(probe.last_track_peaks(1), Some((0.60, 0.58)));
    assert_eq!(probe.last_master_peaks(), (0.88, 0.85));

    // 5. Stop RT playback and verify Cmd+K computer MIDI note press wakes Tab 3 Mixer meters at 120Hz with 0 cx.notify() on note press!
    backend.mock_telemetry().set_rt_playing(false);
    vcx.simulate_resize(size(px(1440.0), px(900.0)));
    vcx.run_until_parked();
    assert!(!probe.last_requested_animation_frame());

    // Arm Cmd+K computer keyboard, then press 'a' (Note-On C4) while transport is stopped.
    vcx.simulate_keystrokes("cmd-k");
    vcx.run_until_parked();
    assert!(view.read_with(vcx, |ws, _| ws.is_computer_keyboard_armed()));

    let renders_before_note = view.read_with(vcx, |ws, _| ws.render_count());
    vcx.simulate_keystrokes("a");
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.render_count()),
        renders_before_note,
        "live computer MIDI note-on must NOT emit cx.notify() on IsorWorkspace"
    );

    // Clear mock midi_in_active so only `mixer_wake_frames` drives the mixer meter animation frame wake.
    backend.mock_telemetry().clear_midi_activity();
    vcx.simulate_resize(size(px(1444.0), px(900.0)));
    vcx.run_until_parked();
    assert!(
        probe.last_requested_animation_frame(),
        "Cmd+K live MIDI wake frames must keep Tab 3 MixerConsoleView meters animating smoothly while transport is stopped"
    );
}
