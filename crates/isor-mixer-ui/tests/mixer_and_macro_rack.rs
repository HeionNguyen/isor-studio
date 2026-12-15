use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use gpui::prelude::*;
use gpui::{
    Bounds, Context, Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels,
    Point, Render, ScrollDelta, ScrollWheelEvent, SharedString, Subscription, Task, TestAppContext,
    TouchPhase, VisualTestContext, WeakEntity, Window, div, point, px, size,
};
use isor_core::{Pitch, TrackId};
use isor_mixer_ui::{
    CHORUS_DELAY_SYNC_PARAM_KEY, DEFAULT_DRUM_PAD_AUDITION_VELOCITY, DRUM_PAD_GRID_SELECTOR,
    MACRO_RACK_EMPTY_SELECTOR, MACRO_RACK_ROOT_SELECTOR, MIXER_MASTER_CEILING_CYCLE_SELECTOR,
    MIXER_MASTER_CEILING_DOWN_SELECTOR, MIXER_MASTER_CEILING_UP_SELECTOR,
    MIXER_MASTER_CLIP_BADGE_SELECTOR, MIXER_MASTER_FADER_SELECTOR, MacroRackView, MixerConsoleView,
    MixerMeterPaintProbe, add_fx_selector, arm_mixer_wake_frames, drum_pad_audition_selector,
    drum_pad_cell_selector, drum_pad_clear_selector, drum_pad_display_label,
    drum_pad_midi_note_label, fx_bypass_selector, fx_delay_div_selector, fx_move_left_selector,
    fx_move_right_selector, fx_param_knob_selector, fx_remove_selector,
    instrument_param_knob_selector, instrument_select_selector, macro_knob_selector,
    mixer_clip_badge_selector, mixer_fader_selector, mixer_hpf_selector,
    mixer_masking_badge_selector, mixer_mute_selector, mixer_pan_selector, mixer_select_selector,
    mixer_sidechain_selector, mixer_solo_selector,
};
use isor_protocol::{
    BackendEvent, CoreFxKind, CoreInstrumentKind, DEFAULT_AUDITION_GAIN_DB,
    DEFAULT_DRUM_PAD_LABELS, DRUM_PAD_BASE_MIDI_NOTE, DRUM_PAD_COUNT, DelaySyncDivision,
    LiveMidiMessage, LiveMidiSource, MidiChannel, MockStudioBackend, PreviewAcousticUpdate,
    ProjectCommand, RealtimeTelemetryReader, SampleCategory, SampleDragPayload,
    SessionViewSnapshot, StereoPeakRms, StudioBackendHandle, TrackKind, TrackSnapshot,
};
use isor_ui_kit::StudioTheme;

fn build_three_track_snapshot() -> SessionViewSnapshot {
    let mut trk_a = TrackSnapshot::new(
        TrackId::new("trk_a").expect("valid track id"),
        "Drums A",
        TrackKind::Midi,
    )
    .expect("valid track a");
    trk_a.register_hint = Some(Arc::from("percussion"));

    let trk_b = TrackSnapshot::new(
        TrackId::new("trk_b").expect("valid track id"),
        "Bass B",
        TrackKind::Midi,
    )
    .expect("valid track b");

    let trk_c = TrackSnapshot::new(
        TrackId::new("trk_c").expect("valid track id"),
        "Keys C",
        TrackKind::Midi,
    )
    .expect("valid track c");

    SessionViewSnapshot {
        tracks: Arc::from(vec![Arc::new(trk_a), Arc::new(trk_b), Arc::new(trk_c)]),
        ..SessionViewSnapshot::default()
    }
}

struct MixerTestHarness {
    backend: MockStudioBackend,
    telemetry: Arc<dyn RealtimeTelemetryReader>,
    snapshot: SessionViewSnapshot,
    selected_track_id: Option<TrackId>,
    show_mixer_tab: bool,
    render_count: usize,
    meter_probe: Arc<MixerMeterPaintProbe>,
    wake_frames: Arc<AtomicU32>,
    _events_task: Task<()>,
    _subs: Vec<Subscription>,
}

impl MixerTestHarness {
    fn new(
        backend: MockStudioBackend,
        selected_track_id: Option<TrackId>,
        show_mixer_tab: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        if !cx.has_global::<StudioTheme>() {
            cx.set_global(StudioTheme::dark_metal());
        }
        let snapshot = backend.snapshot();
        let telemetry = backend.telemetry();
        let rx = backend.subscribe_events();
        let events_task = cx.spawn(
            async move |weak: WeakEntity<Self>, cx: &mut gpui::AsyncApp| {
                while let Ok(evt) = rx.recv().await {
                    let ok = weak.update(cx, |this, cx| {
                        if let BackendEvent::SnapshotUpdated(next) = evt
                            && next.revision_id >= this.snapshot.revision_id
                        {
                            this.snapshot = next;
                            cx.notify();
                        }
                    });
                    if ok.is_err() {
                        break;
                    }
                }
            },
        );

        Self {
            backend,
            telemetry,
            snapshot,
            selected_track_id,
            show_mixer_tab,
            render_count: 0,
            meter_probe: Arc::new(MixerMeterPaintProbe::new()),
            wake_frames: Arc::new(AtomicU32::new(0)),
            _events_task: events_task,
            _subs: Vec::new(),
        }
    }

    fn dispatch(&mut self, cmd: &ProjectCommand, cx: &mut Context<Self>) {
        let backend = self.backend.clone();
        let cloned = cmd.clone();
        cx.background_spawn(async move {
            let _ = backend.send_command(cloned);
        })
        .detach();
    }

    fn select_track(&mut self, track_id: &TrackId, cx: &mut Context<Self>) {
        self.selected_track_id = Some(track_id.clone());
        cx.notify();
    }

    fn selected_track(&self) -> Option<Arc<TrackSnapshot>> {
        let target = self.selected_track_id.as_ref()?;
        self.snapshot
            .tracks
            .iter()
            .find(|t| &t.id == target)
            .cloned()
    }
}

impl Render for MixerTestHarness {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_count += 1;
        let view = if self.show_mixer_tab {
            MixerConsoleView::new(
                "test-mixer-console",
                self.snapshot.clone(),
                Arc::clone(&self.telemetry),
            )
            .selected_track_id(self.selected_track_id.clone())
            .paint_probe(Arc::clone(&self.meter_probe))
            .wake_frames(Arc::clone(&self.wake_frames))
            .on_command(cx.listener(|this, cmd: &ProjectCommand, _w, cx| {
                this.dispatch(cmd, cx);
            }))
            .on_select_track(cx.listener(|this, tid: &TrackId, _w, cx| {
                this.select_track(tid, cx);
            }))
            .into_any_element()
        } else {
            MacroRackView::new("test-macro-rack", self.selected_track())
                .on_command(cx.listener(|this, cmd: &ProjectCommand, _w, cx| {
                    this.dispatch(cmd, cx);
                }))
                .into_any_element()
        };

        div().w(px(1440.0)).h(px(420.0)).child(view)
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
        .unwrap_or_else(|| panic!("expected selector '{selector}' to be laid out"));
    let pt = center_of(bounds);
    vcx.simulate_click(pt, Modifiers::none());
    vcx.run_until_parked();
}

fn double_click_selector(vcx: &mut VisualTestContext, selector: &'static str) {
    let bounds = vcx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("expected selector '{selector}' to be laid out"));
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

#[gpui::test]
fn macro_rack_empty_state_and_full_rack_editing_with_undo_redo(cx: &mut TestAppContext) {
    let backend = MockStudioBackend::new(build_three_track_snapshot());
    let (harness, vcx) =
        cx.add_window_view(|_window, cx| MixerTestHarness::new(backend.clone(), None, false, cx));
    vcx.simulate_resize(size(px(1440.0), px(480.0)));
    vcx.run_until_parked();

    // 1. Empty state renders when no track is selected (instrument card is not yet rendered).
    assert!(
        vcx.debug_bounds(MACRO_RACK_EMPTY_SELECTOR).is_some(),
        "empty state banner should render when selected_track_id is None"
    );
    assert!(
        vcx.debug_bounds(isor_mixer_ui::INSTRUMENT_CARD_SELECTOR)
            .is_none(),
        "instrument card must not render while no track is selected"
    );

    // Select track B (`Bass B`).
    let trk_b_id = TrackId::new("trk_b").expect("trk_b");
    harness.update(vcx, |this, cx| {
        this.select_track(&trk_b_id, cx);
    });
    vcx.simulate_resize(size(px(1442.0), px(480.0)));
    vcx.run_until_parked();
    assert!(
        vcx.debug_bounds(isor_mixer_ui::INSTRUMENT_CARD_SELECTOR)
            .is_some(),
        "selecting a track renders the instrument card and macro bank"
    );

    // 2. Switch across all 4 CoreInstrumentKinds (`Drum`, `Keys`, `Poly`, `Loop`).
    for kind in CoreInstrumentKind::ALL {
        click_selector(vcx, instrument_select_selector(kind));
        let snap = backend.snapshot();
        let rack = snap.tracks[1].resolved_rack();
        assert_eq!(rack.instrument.kind.as_core(), Some(kind));
    }

    // Switch back to `Poly` and tweak instrument parameter 0 (`cutoff_hz`).
    click_selector(vcx, instrument_select_selector(CoreInstrumentKind::Poly));
    let before_cutoff = backend.snapshot().tracks[1]
        .resolved_rack()
        .effective_instrument_params()
        .get("cutoff_hz")
        .copied()
        .expect("cutoff_hz present");
    click_selector(
        vcx,
        instrument_param_knob_selector(0).expect("inst param 0 selector"),
    );
    let after_cutoff = backend.snapshot().tracks[1]
        .resolved_rack()
        .instrument
        .params
        .get("cutoff_hz")
        .copied()
        .expect("authored cutoff_hz override");
    assert!(
        (after_cutoff - before_cutoff).abs() > 1.0,
        "clicking instrument param knob should dispatch SetRackInstrumentParam"
    );

    // 3. Turn all 8 Smart Macro knobs (`1..=8`) and verify double-click resets to 0.5.
    for slot in 1_u8..=8_u8 {
        let sel = macro_knob_selector(slot).expect("macro slot selector");
        let (_, initial_val) = backend.snapshot().tracks[1]
            .resolved_rack()
            .macro_value_or_default(slot);
        click_selector(vcx, sel);
        let (_, stepped_val) = backend.snapshot().tracks[1]
            .resolved_rack()
            .macro_value_or_default(slot);
        assert!(
            (stepped_val - initial_val).abs() > 0.05,
            "macro slot {slot} should update in backend snapshot"
        );
    }
    double_click_selector(vcx, macro_knob_selector(1).expect("macro 1"));
    let (_, reset_val) = backend.snapshot().tracks[1]
        .resolved_rack()
        .macro_value_or_default(1);
    assert!(
        (reset_val - 0.5).abs() < 1e-4,
        "double-clicking macro knob 1 should reset to 0.5"
    );

    // Clear default FX so we test adding all 5 CoreFxKinds deterministically from an empty chain.
    while let Some(first_fx) = backend.snapshot().tracks[1]
        .resolved_rack()
        .fx_chain
        .first()
        .cloned()
    {
        let _ = first_fx;
        click_selector(vcx, fx_remove_selector(0).expect("remove slot 0"));
    }
    assert!(
        backend.snapshot().tracks[1]
            .resolved_rack()
            .fx_chain
            .is_empty()
    );

    // 4. Add all 5 CoreFxKinds + a second EQ4 to verify deterministic unique DeviceId generation.
    for fx_kind in CoreFxKind::ALL {
        click_selector(vcx, add_fx_selector(fx_kind));
    }
    click_selector(vcx, add_fx_selector(CoreFxKind::ParametricEq4));

    let rack = backend.snapshot().tracks[1].resolved_rack();
    assert_eq!(rack.fx_chain.len(), 6);
    assert_eq!(rack.fx_chain[0].id.as_str(), "fx_eq4_1");
    assert_eq!(rack.fx_chain[1].id.as_str(), "fx_comp_1");
    assert_eq!(rack.fx_chain[2].id.as_str(), "fx_sat_1");
    assert_eq!(rack.fx_chain[3].id.as_str(), "fx_delay_1");
    assert_eq!(rack.fx_chain[4].id.as_str(), "fx_reverb_1");
    assert_eq!(rack.fx_chain[5].id.as_str(), "fx_eq4_2");

    // 5. Toggle bypass on slot 0 (`fx_eq4_1`).
    click_selector(vcx, fx_bypass_selector(0).expect("fx 0 bypass"));
    assert!(!backend.snapshot().tracks[1].resolved_rack().fx_chain[0].enabled);
    click_selector(vcx, fx_bypass_selector(0).expect("fx 0 bypass"));
    assert!(backend.snapshot().tracks[1].resolved_rack().fx_chain[0].enabled);

    // 6. Reorder FX right (slot 0 -> slot 1) and back left (slot 1 -> slot 0).
    click_selector(vcx, fx_move_right_selector(0).expect("fx 0 right"));
    assert_eq!(
        backend.snapshot().tracks[1].resolved_rack().fx_chain[0]
            .id
            .as_str(),
        "fx_comp_1"
    );
    assert_eq!(
        backend.snapshot().tracks[1].resolved_rack().fx_chain[1]
            .id
            .as_str(),
        "fx_eq4_1"
    );
    click_selector(vcx, fx_move_left_selector(1).expect("fx 1 left"));
    assert_eq!(
        backend.snapshot().tracks[1].resolved_rack().fx_chain[0]
            .id
            .as_str(),
        "fx_eq4_1"
    );

    // 7. Adjust ChorusDelay (`slot 3`) DelaySyncDivision buttons (`1/4`, `1/16`, `1/8D`) + param knob.
    for division in [
        DelaySyncDivision::Quarter,
        DelaySyncDivision::Sixteenth,
        DelaySyncDivision::DottedEighth,
    ] {
        click_selector(
            vcx,
            fx_delay_div_selector(3, division).expect("delay div selector"),
        );
        let stored_div = backend.snapshot().tracks[1].resolved_rack().fx_chain[3]
            .params
            .get(CHORUS_DELAY_SYNC_PARAM_KEY)
            .copied()
            .expect("note_div stored");
        assert_eq!(DelaySyncDivision::from_param_value(stored_div), division);
    }

    click_selector(
        vcx,
        fx_param_knob_selector(3, 0).expect("delay feedback knob"),
    );
    assert!(
        backend.snapshot().tracks[1].resolved_rack().fx_chain[3]
            .params
            .contains_key("feedback"),
        "clicking ChorusDelay param knob 0 should set feedback param"
    );

    // 8. Remove last FX (`fx_eq4_2` at slot 5) and verify Undo / Redo round-trip.
    click_selector(vcx, fx_remove_selector(5).expect("remove slot 5"));
    assert_eq!(
        backend.snapshot().tracks[1].resolved_rack().fx_chain.len(),
        5
    );

    backend.send_command(ProjectCommand::Undo).expect("undo");
    vcx.run_until_parked();
    assert_eq!(
        backend.snapshot().tracks[1].resolved_rack().fx_chain.len(),
        6
    );

    backend.send_command(ProjectCommand::Redo).expect("redo");
    vcx.run_until_parked();
    assert_eq!(
        backend.snapshot().tracks[1].resolved_rack().fx_chain.len(),
        5
    );
}

#[gpui::test]
fn mixer_console_controls_acyclic_sidechain_and_zero_notify_120hz_meters(cx: &mut TestAppContext) {
    let backend = MockStudioBackend::new(build_three_track_snapshot());
    let initial_track = Some(TrackId::new("trk_a").expect("trk_a"));
    let (harness, vcx) = cx.add_window_view(|_window, cx| {
        MixerTestHarness::new(backend.clone(), initial_track, true, cx)
    });
    vcx.simulate_resize(size(px(1440.0), px(480.0)));
    vcx.run_until_parked();

    // 1. Track selection via mixer strip header button.
    click_selector(vcx, mixer_select_selector(1).expect("select track 1"));
    let selected = harness.read_with(vcx, |h, _| h.selected_track_id.clone());
    assert_eq!(selected.as_ref().map(TrackId::as_str), Some("trk_b"));

    // 2. Mute, Solo, HPF cycle, Pan knob, and Channel Gain Fader on strip 0 (`trk_a`).
    click_selector(vcx, mixer_mute_selector(0).expect("mute 0"));
    assert!(backend.snapshot().tracks[0].mute);
    click_selector(vcx, mixer_mute_selector(0).expect("unmute 0"));
    assert!(!backend.snapshot().tracks[0].mute);

    click_selector(vcx, mixer_solo_selector(0).expect("solo 0"));
    assert!(backend.snapshot().tracks[0].solo);

    // HPF cycle: None -> 40 -> 80 -> 120 -> None.
    click_selector(vcx, mixer_hpf_selector(0).expect("hpf 0"));
    assert_eq!(backend.snapshot().tracks[0].hpf_hz, Some(40.0));
    click_selector(vcx, mixer_hpf_selector(0).expect("hpf 0"));
    assert_eq!(backend.snapshot().tracks[0].hpf_hz, Some(80.0));
    click_selector(vcx, mixer_hpf_selector(0).expect("hpf 0"));
    assert_eq!(backend.snapshot().tracks[0].hpf_hz, Some(120.0));
    click_selector(vcx, mixer_hpf_selector(0).expect("hpf 0"));
    assert_eq!(backend.snapshot().tracks[0].hpf_hz, None);

    // Pan knob click steps away from center 0.0, double-click resets to 0.0.
    click_selector(vcx, mixer_pan_selector(0).expect("pan 0"));
    assert!(backend.snapshot().tracks[0].pan > 0.15);
    double_click_selector(vcx, mixer_pan_selector(0).expect("pan 0"));
    assert!(backend.snapshot().tracks[0].pan.abs() < 1e-4);

    // Channel Gain Fader click steps up from 0.0 dB, double-click resets to 0.0 dB.
    click_selector(vcx, mixer_fader_selector(0).expect("fader 0"));
    assert!(backend.snapshot().tracks[0].gain_db > 1.0);
    double_click_selector(vcx, mixer_fader_selector(0).expect("fader 0"));
    assert!(backend.snapshot().tracks[0].gain_db.abs() < 0.05);

    // 3. Acyclic Sidechain Source cycling across 3 tracks (`A`, `B`, `C`):
    // Strip 1 (`B`) valid sources: `[A, C]` (self `B` excluded).
    click_selector(vcx, mixer_sidechain_selector(1).expect("sc B"));
    assert_eq!(
        backend.snapshot().tracks[1]
            .sidechain
            .as_ref()
            .map(|sc| sc.source_track_id.as_str()),
        Some("trk_a")
    );
    click_selector(vcx, mixer_sidechain_selector(1).expect("sc B"));
    assert_eq!(
        backend.snapshot().tracks[1]
            .sidechain
            .as_ref()
            .map(|sc| sc.source_track_id.as_str()),
        Some("trk_c")
    );
    click_selector(vcx, mixer_sidechain_selector(1).expect("sc B"));
    assert!(backend.snapshot().tracks[1].sidechain.is_none());

    // Now set `B <- A`. Then `A`'s valid sources MUST exclude both `A` (self) and `B` (cycle `A <- B <- A`),
    // leaving only `[C]`!
    click_selector(vcx, mixer_sidechain_selector(1).expect("sc B <- A"));
    assert_eq!(
        backend.snapshot().tracks[1]
            .sidechain
            .as_ref()
            .map(|sc| sc.source_track_id.as_str()),
        Some("trk_a")
    );

    click_selector(vcx, mixer_sidechain_selector(0).expect("sc A"));
    assert_eq!(
        backend.snapshot().tracks[0]
            .sidechain
            .as_ref()
            .map(|sc| sc.source_track_id.as_str()),
        Some("trk_c"),
        "A must skip self A and cycle-inducing B, selecting C directly"
    );
    click_selector(vcx, mixer_sidechain_selector(0).expect("sc A off"));
    assert!(backend.snapshot().tracks[0].sidechain.is_none());

    // Set `C <- B` as well (`C <- B <- A`), leaving `A` with zero legal acyclic sources (`[]`).
    // Strip 2 (`C`) valid sources when `B <- A`: `[A, B]`. Click twice to reach `B`.
    click_selector(vcx, mixer_sidechain_selector(2).expect("sc C <- A"));
    click_selector(vcx, mixer_sidechain_selector(2).expect("sc C <- B"));
    assert_eq!(
        backend.snapshot().tracks[2]
            .sidechain
            .as_ref()
            .map(|sc| sc.source_track_id.as_str()),
        Some("trk_b")
    );
    let rev_before = backend.snapshot().revision_id;
    click_selector(vcx, mixer_sidechain_selector(0).expect("sc A disabled"));
    assert_eq!(backend.snapshot().revision_id, rev_before);
    assert!(backend.snapshot().tracks[0].sidechain.is_none());

    // 4. Master Bus Gain Fader & Limiter Ceiling controls.
    click_selector(vcx, MIXER_MASTER_FADER_SELECTOR);
    assert!(backend.snapshot().master.gain_db > 1.0);
    double_click_selector(vcx, MIXER_MASTER_FADER_SELECTOR);
    assert!(backend.snapshot().master.gain_db.abs() < 0.05);

    let initial_ceiling = backend.snapshot().master.limiter_ceiling_dbtp;
    click_selector(vcx, MIXER_MASTER_CEILING_DOWN_SELECTOR);
    assert!(backend.snapshot().master.limiter_ceiling_dbtp < initial_ceiling);
    click_selector(vcx, MIXER_MASTER_CEILING_UP_SELECTOR);
    assert!((backend.snapshot().master.limiter_ceiling_dbtp - initial_ceiling).abs() < 0.05);
    click_selector(vcx, MIXER_MASTER_CEILING_CYCLE_SELECTOR);
    assert!(backend.snapshot().master.limiter_ceiling_dbtp <= 0.0);

    // 5. 120Hz Lock-Free PeakMeter & MixerMeterPaintProbe with ZERO cx.notify() entity-tree thrashing.
    let probe = harness.read_with(vcx, |h, _| Arc::clone(&h.meter_probe));
    let wake_frames = harness.read_with(vcx, |h, _| Arc::clone(&h.wake_frames));
    let baseline_renders = harness.read_with(vcx, |h, _| h.render_count);
    let baseline_paints = probe.paint_count();
    assert!(!probe.last_requested_animation_frame());

    // Push 120 high-frequency RT telemetry buffer updates on `AtomicTelemetryBank` (`MockTelemetry`).
    for step in 1..=120_u32 {
        let scale = (step as f32) / 120.0;
        backend.mock_telemetry().set_rt_playing(true);
        backend.mock_telemetry().set_track_meter(
            0,
            StereoPeakRms {
                peak_l: 0.82 * scale,
                peak_r: 0.76 * scale,
                rms_l: 0.52 * scale,
                rms_r: 0.49 * scale,
            },
        );
        backend.mock_telemetry().set_track_meter(
            1,
            StereoPeakRms {
                peak_l: 0.64 * scale,
                peak_r: 0.61 * scale,
                rms_l: 0.35 * scale,
                rms_r: 0.33 * scale,
            },
        );
        backend.mock_telemetry().set_master_meter(StereoPeakRms {
            peak_l: 0.91 * scale,
            peak_r: 0.88 * scale,
            rms_l: 0.60 * scale,
            rms_r: 0.58 * scale,
        });
    }
    vcx.run_until_parked();

    // Entity `render_count` MUST remain strictly invariant across 120 telemetry bursts (`0` cx.notify()).
    assert_eq!(
        harness.read_with(vcx, |h, _| h.render_count),
        baseline_renders,
        "120 RT telemetry meter updates must NOT emit cx.notify() or re-render MixerTestHarness"
    );

    // Drive a deterministic paint pass via `simulate_resize` and verify meters sampled latest atomic peaks.
    vcx.simulate_resize(size(px(1448.0), px(480.0)));
    vcx.run_until_parked();

    assert!(probe.paint_count() > baseline_paints);
    assert!(probe.last_requested_animation_frame());
    assert_eq!(probe.last_track_peaks(0), Some((0.82, 0.76)));
    assert_eq!(probe.last_track_peaks(1), Some((0.64, 0.61)));
    assert_eq!(probe.last_master_peaks(), (0.91, 0.88));

    // Stop RT playback and verify live MIDI wake-frame countdown (`DrawPhase::None` wake idiom) settles cleanly to 0 FPS.
    backend.mock_telemetry().set_rt_playing(false);
    let renders_before_wake = harness.read_with(vcx, |h, _| h.render_count);
    arm_mixer_wake_frames(&wake_frames, 1);
    vcx.update(|window, _cx| {
        window.on_next_frame(|w, _| w.refresh());
    });
    vcx.run_until_parked();
    assert_eq!(
        harness.read_with(vcx, |h, _| h.render_count),
        renders_before_wake,
        "arm_mixer_wake_frames + on_next_frame must NOT emit cx.notify()"
    );

    vcx.simulate_resize(size(px(1444.0), px(480.0)));
    vcx.run_until_parked();
    assert_eq!(wake_frames.load(Ordering::Acquire), 0);
    assert!(
        probe.last_requested_animation_frame(),
        "paint pass consuming the positive wake frame must request animation frame"
    );

    // Next idle paint pass sees 0 wake frames and `is_rt_playing == false`, settling to `0` FPS.
    let paints_before_settle = probe.paint_count();
    vcx.simulate_resize(size(px(1440.0), px(480.0)));
    vcx.run_until_parked();
    assert!(probe.paint_count() > paints_before_settle);
    assert!(!probe.last_requested_animation_frame());
}

#[gpui::test]
fn pure_helpers_and_external_plugin_rack_cards_render_cleanly(cx: &mut TestAppContext) {
    // Pure helper edge cases (non-finite inputs, clamping, cycling).
    assert_eq!(isor_mixer_ui::next_hpf_preset_hz(Some(f32::NAN)), None);
    assert_eq!(isor_mixer_ui::step_master_ceiling_dbtp(f32::NAN, 0.0), -0.3);
    assert_eq!(isor_mixer_ui::step_master_ceiling_dbtp(-0.1, 2.0), 0.0);
    assert_eq!(isor_mixer_ui::step_master_ceiling_dbtp(-23.8, -5.0), -24.0);
    assert_eq!(isor_mixer_ui::next_master_ceiling_preset_dbtp(-0.1), -0.3);
    assert_eq!(isor_mixer_ui::next_master_ceiling_preset_dbtp(-0.3), -1.0);
    assert_eq!(isor_mixer_ui::next_master_ceiling_preset_dbtp(-1.0), -2.0);
    assert_eq!(isor_mixer_ui::next_master_ceiling_preset_dbtp(-2.0), -0.1);

    // External plugin instrument + external plugin FX render cleanly without panicking.
    let mut snap = build_three_track_snapshot();
    let trk_a_id = TrackId::new("trk_a").expect("trk_a");
    let ext_inst = isor_protocol::RackInstrumentSpec::new(
        isor_protocol::RackInstrumentKind::parse("clap:com.u-he.diva").expect("clap id"),
        Some(Arc::from("Warm Brass")),
        None,
        std::collections::BTreeMap::new(),
    )
    .expect("valid ext inst");
    let ext_fx = isor_protocol::RackFxSpec::new(
        isor_core::DeviceId::new("fx_ext_1").expect("fx_ext_1"),
        isor_protocol::RackFxKind::parse("vst3:com.valhalla.vintageverb").expect("vst3 id"),
        true,
        std::collections::BTreeMap::new(),
    )
    .expect("valid ext fx");
    let custom_rack =
        isor_protocol::CoreRackSpec::new(ext_inst, vec![ext_fx], Vec::new()).expect("valid rack");

    let mut trk0 = (*snap.tracks[0]).clone();
    trk0.rack = Some(Arc::new(custom_rack));
    let mut tracks = snap.tracks.to_vec();
    tracks[0] = Arc::new(trk0);
    snap.tracks = Arc::from(tracks);

    let backend = MockStudioBackend::new(snap);
    let (_harness, vcx) =
        cx.add_window_view(|_window, cx| MixerTestHarness::new(backend, Some(trk_a_id), false, cx));
    vcx.simulate_resize(size(px(1440.0), px(480.0)));
    vcx.run_until_parked();

    assert!(
        vcx.debug_bounds(isor_mixer_ui::INSTRUMENT_CARD_SELECTOR)
            .is_some()
    );
    assert!(
        vcx.debug_bounds(DRUM_PAD_GRID_SELECTOR).is_none(),
        "external plugin instrument card must not mount the IsorDrum 16-pad grid"
    );
    assert!(
        vcx.debug_bounds(isor_mixer_ui::fx_card_selector(0).expect("fx 0"))
            .is_some()
    );
}

fn assert_snapshot_acoustic_badges(
    cx: &mut TestAppContext,
    snapshot: SessionViewSnapshot,
    expected_master_clip: bool,
    expected_clip_indices: &[usize],
    expected_mask_indices: &[usize],
) {
    let track_count = snapshot.tracks.len();
    let backend = MockStudioBackend::new(snapshot);
    let (_fresh_harness, fresh_vcx) =
        cx.add_window_view(|_window, cx| MixerTestHarness::new(backend, None, true, cx));
    fresh_vcx.simulate_resize(size(px(1440.0), px(480.0)));
    fresh_vcx.run_until_parked();

    assert_eq!(
        fresh_vcx
            .debug_bounds(MIXER_MASTER_CLIP_BADGE_SELECTOR)
            .is_some(),
        expected_master_clip,
        "master acoustic clip badge presence mismatch"
    );
    for idx in 0..track_count {
        let clip_sel = mixer_clip_badge_selector(idx).expect("clip selector");
        let mask_sel = mixer_masking_badge_selector(idx).expect("mask selector");
        assert_eq!(
            fresh_vcx.debug_bounds(clip_sel).is_some(),
            expected_clip_indices.contains(&idx),
            "strip {idx} CLIP badge presence mismatch"
        );
        assert_eq!(
            fresh_vcx.debug_bounds(mask_sel).is_some(),
            expected_mask_indices.contains(&idx),
            "strip {idx} LOW-END badge presence mismatch"
        );
    }
}

#[gpui::test]
fn mixer_acoustic_warning_badges_target_flagged_strips_clear_cleanly_and_keep_zero_notify_meters(
    cx: &mut TestAppContext,
) {
    assert!(mixer_clip_badge_selector(isor_mixer_ui::MAX_SELECTOR_TRACK_STRIPS).is_none());
    assert!(mixer_masking_badge_selector(isor_mixer_ui::MAX_SELECTOR_TRACK_STRIPS).is_none());

    let backend = MockStudioBackend::new(build_three_track_snapshot());
    let trk_a = TrackId::new("trk_a").expect("trk_a");
    let trk_b = TrackId::new("trk_b").expect("trk_b");

    let (harness, vcx) = cx.add_window_view(|_window, cx| {
        MixerTestHarness::new(backend.clone(), Some(trk_a.clone()), true, cx)
    });
    vcx.simulate_resize(size(px(1440.0), px(480.0)));
    vcx.run_until_parked();

    // Baseline: no pending preview -> zero acoustic badges on strips or master.
    assert!(vcx.debug_bounds(MIXER_MASTER_CLIP_BADGE_SELECTOR).is_none());
    for idx in 0..3 {
        assert!(
            vcx.debug_bounds(mixer_clip_badge_selector(idx).expect("clip selector"))
                .is_none()
        );
        assert!(
            vcx.debug_bounds(mixer_masking_badge_selector(idx).expect("mask selector"))
                .is_none()
        );
    }

    // 1. Begin preview and apply flagged acoustic update:
    //    - strip 0 (`trk_a`): CLIP + LOW-END
    //    - strip 1 (`trk_b`): LOW-END only
    //    - strip 2 (`trk_c`): clean (neither badge)
    //    - Master: true_peak_dbtp = -0.1 (> -0.3 dBTP) -> TP! badge shown
    backend
        .send_command(ProjectCommand::BeginPreview {
            summary: "Hot mix pass".to_owned(),
        })
        .expect("begin preview");
    backend
        .set_preview_acoustic_update(PreviewAcousticUpdate {
            integrated_lufs: Some(-11.2),
            true_peak_dbtp: Some(-0.1),
            clipped_samples: 0,
            base_integrated_lufs: Some(-14.0),
            base_true_peak_dbtp: Some(-1.0),
            low_end_masking_count: 1,
            low_end_masking_summary: Some(Arc::from("trk_a/trk_b 60-120 Hz")),
            clipping_tracks: vec![trk_a.clone()],
            masking_tracks: vec![trk_a.clone(), trk_b.clone()],
        })
        .expect("set flagged acoustic update");
    vcx.run_until_parked();

    assert!(
        vcx.debug_bounds(MIXER_MASTER_CLIP_BADGE_SELECTOR).is_some(),
        "master TP! badge must appear when true peak exceeds -0.3 dBTP"
    );
    assert!(
        vcx.debug_bounds(mixer_clip_badge_selector(0).expect("clip 0"))
            .is_some(),
        "strip 0 must show CLIP badge"
    );
    assert!(
        vcx.debug_bounds(mixer_masking_badge_selector(0).expect("mask 0"))
            .is_some(),
        "strip 0 must show LOW-END badge"
    );
    assert!(
        vcx.debug_bounds(mixer_clip_badge_selector(1).expect("clip 1"))
            .is_none(),
        "strip 1 must NOT show CLIP badge"
    );
    assert!(
        vcx.debug_bounds(mixer_masking_badge_selector(1).expect("mask 1"))
            .is_some(),
        "strip 1 must show LOW-END badge"
    );
    assert!(
        vcx.debug_bounds(mixer_clip_badge_selector(2).expect("clip 2"))
            .is_none(),
        "clean strip 2 must NOT show CLIP badge"
    );
    assert!(
        vcx.debug_bounds(mixer_masking_badge_selector(2).expect("mask 2"))
            .is_none(),
        "clean strip 2 must NOT show LOW-END badge"
    );

    // 2. Verify zero 120Hz cx.notify() churn while acoustic warning badges are active.
    let probe = harness.read_with(vcx, |h, _| Arc::clone(&h.meter_probe));
    let renders_before_rt = harness.read_with(vcx, |h, _| h.render_count);
    let paints_before_rt = probe.paint_count();
    backend.mock_telemetry().set_rt_playing(true);
    for step in 1..=120_u32 {
        let level = (step as f32) / 120.0;
        backend.mock_telemetry().set_track_meter(
            0,
            StereoPeakRms {
                peak_l: 0.95 * level,
                peak_r: 0.92 * level,
                rms_l: 0.65 * level,
                rms_r: 0.62 * level,
            },
        );
        backend.mock_telemetry().set_master_meter(StereoPeakRms {
            peak_l: 0.98 * level,
            peak_r: 0.97 * level,
            rms_l: 0.70 * level,
            rms_r: 0.68 * level,
        });
    }
    vcx.run_until_parked();
    assert_eq!(
        harness.read_with(vcx, |h, _| h.render_count),
        renders_before_rt,
        "120Hz telemetry bursts with active acoustic badges must NOT trigger cx.notify()"
    );
    vcx.simulate_resize(size(px(1444.0), px(480.0)));
    vcx.run_until_parked();
    assert!(probe.paint_count() > paints_before_rt);
    assert!(probe.last_requested_animation_frame());
    assert_eq!(probe.last_track_peaks(0), Some((0.95, 0.92)));
    assert_eq!(probe.last_master_peaks(), (0.98, 0.97));
    backend.mock_telemetry().set_rt_playing(false);

    // 3. Clean PreviewAcousticUpdate clears all strip and master badges without leaving preview.
    backend
        .set_preview_acoustic_update(PreviewAcousticUpdate {
            integrated_lufs: Some(-14.1),
            true_peak_dbtp: Some(-1.1),
            clipped_samples: 0,
            base_integrated_lufs: Some(-14.0),
            base_true_peak_dbtp: Some(-1.0),
            low_end_masking_count: 0,
            low_end_masking_summary: None,
            clipping_tracks: Vec::new(),
            masking_tracks: Vec::new(),
        })
        .expect("set clean acoustic update");
    vcx.run_until_parked();
    let clean_snap = harness.read_with(vcx, |h, _| h.snapshot.clone());
    let clean_diff = clean_snap
        .pending_diff
        .as_ref()
        .expect("preview remains active after clean acoustic update");
    assert!(!clean_diff.has_master_peak_warning());
    assert!(clean_diff.clipping_tracks.is_empty());
    assert!(clean_diff.masking_tracks.is_empty());

    // 4. Re-flag master clipped_samples + track 1 clip, then AcceptPreview -> all badges clear.
    backend
        .set_preview_acoustic_update(PreviewAcousticUpdate {
            integrated_lufs: Some(-12.5),
            true_peak_dbtp: Some(-0.8),
            clipped_samples: 3,
            base_integrated_lufs: Some(-14.0),
            base_true_peak_dbtp: Some(-1.0),
            low_end_masking_count: 0,
            low_end_masking_summary: None,
            clipping_tracks: vec![trk_b.clone()],
            masking_tracks: Vec::new(),
        })
        .expect("re-flag acoustic update before accept");
    vcx.run_until_parked();
    let reflagged_snap = harness.read_with(vcx, |h, _| h.snapshot.clone());
    assert!(
        vcx.debug_bounds(mixer_clip_badge_selector(1).expect("clip 1"))
            .is_some(),
        "strip 1 must mount CLIP badge when re-flagged"
    );

    backend
        .send_command(ProjectCommand::AcceptPreview)
        .expect("accept preview");
    vcx.run_until_parked();
    let accepted_snap = harness.read_with(vcx, |h, _| h.snapshot.clone());
    assert!(accepted_snap.pending_diff.is_none());

    // 5. Start a new preview, flag strip 0 + strip 1 + master, then RevertPreview -> all badges clear.
    backend
        .send_command(ProjectCommand::BeginPreview {
            summary: "Hot preview to revert".to_owned(),
        })
        .expect("begin second preview");
    backend
        .set_preview_acoustic_update(PreviewAcousticUpdate {
            integrated_lufs: Some(-10.5),
            true_peak_dbtp: Some(0.2),
            clipped_samples: 9,
            base_integrated_lufs: Some(-14.0),
            base_true_peak_dbtp: Some(-1.0),
            low_end_masking_count: 1,
            low_end_masking_summary: Some(Arc::from("trk_a/trk_b 80 Hz")),
            clipping_tracks: vec![trk_a],
            masking_tracks: vec![trk_b],
        })
        .expect("flag second preview");
    vcx.run_until_parked();

    backend
        .send_command(ProjectCommand::RevertPreview)
        .expect("revert preview");
    vcx.run_until_parked();
    let reverted_snap = harness.read_with(vcx, |h, _| h.snapshot.clone());
    assert!(reverted_snap.pending_diff.is_none());

    // Confirm on fresh windows (free of gpui 0.2.2's retained Frame::debug_bounds map) that
    // clean PreviewAcousticUpdate, AcceptPreview, and RevertPreview mount zero warning badges,
    // while re-flagged snapshot mounts ONLY master CLIP and strip 1 CLIP.
    assert_snapshot_acoustic_badges(cx, clean_snap, false, &[], &[]);
    assert_snapshot_acoustic_badges(cx, reflagged_snap, true, &[1], &[]);
    assert_snapshot_acoustic_badges(cx, accepted_snap, false, &[], &[]);
    assert_snapshot_acoustic_badges(cx, reverted_snap, false, &[], &[]);
}

const TEST_SAMPLE_DRAG_SOURCE_SELECTOR: &str = "test-sample-drag-source";

struct DragChipPreview {
    label: SharedString,
}

impl Render for DragChipPreview {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div().px(px(6.0)).py(px(2.0)).child(self.label.clone())
    }
}

struct DrumPadDropHarness {
    backend: MockStudioBackend,
    snapshot: SessionViewSnapshot,
    selected_track_id: Option<TrackId>,
    drag_payload: SampleDragPayload,
    rack_width: Pixels,
    rack_height: Pixels,
    _events_task: Task<()>,
}

impl DrumPadDropHarness {
    fn new(
        backend: MockStudioBackend,
        selected_track_id: Option<TrackId>,
        drag_payload: SampleDragPayload,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::with_rack_size(
            backend,
            selected_track_id,
            drag_payload,
            px(1440.0),
            px(432.0),
            cx,
        )
    }

    fn with_rack_size(
        backend: MockStudioBackend,
        selected_track_id: Option<TrackId>,
        drag_payload: SampleDragPayload,
        rack_width: Pixels,
        rack_height: Pixels,
        cx: &mut Context<Self>,
    ) -> Self {
        if !cx.has_global::<StudioTheme>() {
            cx.set_global(StudioTheme::dark_metal());
        }
        let snapshot = backend.snapshot();
        let rx = backend.subscribe_events();
        let events_task = cx.spawn(
            async move |weak: WeakEntity<Self>, cx: &mut gpui::AsyncApp| {
                while let Ok(evt) = rx.recv().await {
                    let ok = weak.update(cx, |this, cx| {
                        if let BackendEvent::SnapshotUpdated(next) = evt
                            && next.revision_id >= this.snapshot.revision_id
                        {
                            this.snapshot = next;
                            cx.notify();
                        }
                    });
                    if ok.is_err() {
                        break;
                    }
                }
            },
        );
        Self {
            backend,
            snapshot,
            selected_track_id,
            drag_payload,
            rack_width,
            rack_height,
            _events_task: events_task,
        }
    }

    fn select_track(&mut self, track_id: &TrackId, cx: &mut Context<Self>) {
        self.selected_track_id = Some(track_id.clone());
        cx.notify();
    }

    fn dispatch(&mut self, cmd: &ProjectCommand, cx: &mut Context<Self>) {
        let backend = self.backend.clone();
        let cloned = cmd.clone();
        cx.background_spawn(async move {
            let _ = backend.send_command(cloned);
        })
        .detach();
    }

    fn selected_track(&self) -> Option<Arc<TrackSnapshot>> {
        let target = self.selected_track_id.as_ref()?;
        self.snapshot
            .tracks
            .iter()
            .find(|t| &t.id == target)
            .cloned()
    }
}

impl Render for DrumPadDropHarness {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let payload = self.drag_payload.clone();
        let chip_label = SharedString::from(payload.name.to_string());
        let drag_source = div()
            .id("test-sample-drag-source")
            .debug_selector(|| TEST_SAMPLE_DRAG_SOURCE_SELECTOR.to_owned())
            .h(px(28.0))
            .w(px(220.0))
            .px(px(8.0))
            .flex()
            .items_center()
            .on_drag(payload, move |dragged, _offset, _window, cx| {
                let name = SharedString::from(dragged.name.to_string());
                cx.new(|_| DragChipPreview { label: name })
            })
            .child(chip_label);

        let macro_rack = MacroRackView::new("test-drum-macro-rack", self.selected_track())
            .on_command(cx.listener(|this, cmd: &ProjectCommand, _w, cx| {
                this.dispatch(cmd, cx);
            }));

        div()
            .flex()
            .flex_col()
            .w(self.rack_width)
            .child(drag_source)
            .child(
                div()
                    .w(self.rack_width)
                    .h(self.rack_height)
                    .overflow_hidden()
                    .child(macro_rack),
            )
    }
}

fn simulate_drag_drop(
    vcx: &mut VisualTestContext,
    source_selector: &'static str,
    target_selector: &'static str,
) {
    let source_bounds = vcx
        .debug_bounds(source_selector)
        .unwrap_or_else(|| panic!("expected drag source selector '{source_selector}'"));
    let target_bounds = vcx
        .debug_bounds(target_selector)
        .unwrap_or_else(|| panic!("expected drop target selector '{target_selector}'"));
    let from = center_of(source_bounds);
    let to = center_of(target_bounds);

    vcx.simulate_event(MouseDownEvent {
        position: from,
        button: MouseButton::Left,
        modifiers: Modifiers::none(),
        click_count: 1,
        first_mouse: false,
    });
    vcx.simulate_event(MouseMoveEvent {
        position: to,
        pressed_button: Some(MouseButton::Left),
        modifiers: Modifiers::none(),
    });
    vcx.simulate_event(MouseUpEvent {
        position: to,
        button: MouseButton::Left,
        modifiers: Modifiers::none(),
        click_count: 1,
    });
    vcx.run_until_parked();
}

#[gpui::test]
fn drum_16_pad_grid_renders_accepts_sample_drop_auditions_and_clears(cx: &mut TestAppContext) {
    // Pure helper & selector bounds verification.
    assert_eq!(drum_pad_midi_note_label(0), "01 / C2");
    assert_eq!(drum_pad_midi_note_label(2), "03 / D2");
    assert_eq!(drum_pad_midi_note_label(15), "16 / D#3");
    assert_eq!(drum_pad_cell_selector(DRUM_PAD_COUNT), None);
    assert_eq!(drum_pad_audition_selector(DRUM_PAD_COUNT), None);
    assert_eq!(drum_pad_clear_selector(DRUM_PAD_COUNT), None);

    let backend = MockStudioBackend::new(build_three_track_snapshot());
    let trk_a_id = TrackId::new("trk_a").expect("trk_a");
    let trk_b_id = TrackId::new("trk_b").expect("trk_b");
    let sample_sha = "a".repeat(64);
    let sample_path = PathBuf::from("/samples/warm_vinyl_snare.wav");
    let drag_payload = SampleDragPayload::new(
        "smp_snare_01",
        "Warm Vinyl Snare",
        sample_path.clone(),
        Some(Arc::from(sample_sha.as_str())),
        Some(SampleCategory::Snare),
    )
    .expect("valid sample drag payload");

    // 1. Non-Drum track (`trk_b`, defaults to Poly) MUST NOT mount the 16-pad grid.
    let (harness, vcx) = cx.add_window_view(|_window, cx| {
        DrumPadDropHarness::new(
            backend.clone(),
            Some(trk_b_id.clone()),
            drag_payload.clone(),
            cx,
        )
    });
    vcx.simulate_resize(size(px(1440.0), px(480.0)));
    vcx.run_until_parked();

    assert!(
        vcx.debug_bounds(DRUM_PAD_GRID_SELECTOR).is_none(),
        "drum pad grid must not mount for non-Drum instrument (Poly)"
    );
    for pad in 0..DRUM_PAD_COUNT {
        let cell_sel = drum_pad_cell_selector(pad).expect("cell selector");
        assert!(
            vcx.debug_bounds(cell_sel).is_none(),
            "pad {pad} must not mount for non-Drum instrument"
        );
    }

    // Switch `trk_b` across Keys and Loop: still must not mount the drum pad grid.
    click_selector(vcx, instrument_select_selector(CoreInstrumentKind::Keys));
    assert!(vcx.debug_bounds(DRUM_PAD_GRID_SELECTOR).is_none());
    click_selector(vcx, instrument_select_selector(CoreInstrumentKind::Loop));
    assert!(vcx.debug_bounds(DRUM_PAD_GRID_SELECTOR).is_none());

    // 2. Select `trk_a` (`Drums A`, percussion -> `CoreInstrumentKind::Drum`).
    harness.update(vcx, |this, cx| {
        this.select_track(&trk_a_id, cx);
    });
    vcx.simulate_resize(size(px(1442.0), px(480.0)));
    vcx.run_until_parked();

    assert!(
        vcx.debug_bounds(DRUM_PAD_GRID_SELECTOR).is_some(),
        "drum pad grid must mount for CoreInstrumentKind::Drum track"
    );

    let initial_drum_rack = backend.snapshot().tracks[0].resolved_rack();
    for (pad, expected_label) in DEFAULT_DRUM_PAD_LABELS.iter().enumerate() {
        let cell_sel = drum_pad_cell_selector(pad).expect("cell selector");
        let audition_sel = drum_pad_audition_selector(pad).expect("audition selector");
        let clear_sel = drum_pad_clear_selector(pad).expect("clear selector");
        assert!(
            vcx.debug_bounds(cell_sel).is_some(),
            "pad cell {pad} selector should be laid out"
        );
        assert!(
            vcx.debug_bounds(audition_sel).is_some(),
            "pad audition {pad} selector should be laid out"
        );
        assert!(
            vcx.debug_bounds(clear_sel).is_none(),
            "pad clear {pad} selector must stay hidden until custom sample is bound"
        );
        assert_eq!(
            drum_pad_display_label(&initial_drum_rack, pad),
            *expected_label,
            "unbound pad {pad} should show default studio label"
        );
    }

    // 3. Audition unbound default studio pad 2 (`Snare`, MIDI 38) -> emits `SendLiveMidi` NoteOn.
    let pad_idx: usize = 2;
    let pad_u8: u8 = 2;
    click_selector(
        vcx,
        drum_pad_audition_selector(pad_idx).expect("pad 2 audition"),
    );
    let expected_pitch = Pitch::from_midi(DRUM_PAD_BASE_MIDI_NOTE + pad_u8).expect("MIDI 38");
    let live_midi = backend.recorded_live_midi();
    assert_eq!(live_midi.len(), 1);
    assert_eq!(live_midi[0].target_track_id, Some(trk_a_id.clone()));
    assert_eq!(
        live_midi[0].message,
        LiveMidiMessage::NoteOn {
            channel: MidiChannel::CH1,
            pitch: expected_pitch,
            velocity: DEFAULT_DRUM_PAD_AUDITION_VELOCITY,
        }
    );
    assert_eq!(live_midi[0].source, LiveMidiSource::ComputerKeyboard);
    assert!(
        !backend.sample_audition_state().is_playing,
        "default studio pad audition should send live MIDI rather than file audition"
    );

    // 4. Drag & drop `SampleDragPayload` onto pad 2 -> emits `SetDrumPadSample` & updates UI state.
    simulate_drag_drop(
        vcx,
        TEST_SAMPLE_DRAG_SOURCE_SELECTOR,
        drum_pad_cell_selector(pad_idx).expect("pad 2 cell"),
    );

    let recorded_after_drop = backend.recorded_commands();
    assert!(
        recorded_after_drop.iter().any(|cmd| matches!(
            cmd,
            ProjectCommand::SetDrumPadSample {
                track_id,
                pad_index,
                sample_path: path,
                sample_name,
                sample_sha256,
            } if *track_id == trk_a_id
                && *pad_index == pad_u8
                && *path == sample_path
                && sample_name.as_deref() == Some("Warm Vinyl Snare")
                && sample_sha256.as_deref() == Some(sample_sha.as_str())
        )),
        "dropping SampleDragPayload onto pad 2 must dispatch ProjectCommand::SetDrumPadSample"
    );

    let bound_rack = backend.snapshot().tracks[0].resolved_rack();
    let binding = bound_rack
        .instrument
        .drum_pad_samples
        .get(&pad_u8)
        .expect("pad 2 custom binding persisted in snapshot");
    assert_eq!(binding.display_name(), "Warm Vinyl Snare");
    assert_eq!(
        drum_pad_display_label(&bound_rack, pad_idx),
        "Warm Vinyl Snare"
    );

    vcx.simulate_resize(size(px(1444.0), px(480.0)));
    vcx.run_until_parked();
    assert!(
        vcx.debug_bounds(drum_pad_clear_selector(pad_idx).expect("pad 2 clear"))
            .is_some(),
        "clear button must mount for pad 2 once a custom sample is bound"
    );
    assert!(
        vcx.debug_bounds(drum_pad_clear_selector(0).expect("pad 0 clear"))
            .is_none(),
        "untouched pad 0 must not mount a clear button"
    );

    // 5. Audition custom-bound pad 2 -> emits `ProjectCommand::AuditionSample`.
    let live_midi_before_custom_audition = backend.recorded_live_midi().len();
    click_selector(
        vcx,
        drum_pad_audition_selector(pad_idx).expect("pad 2 audition"),
    );
    assert_eq!(
        backend.recorded_live_midi().len(),
        live_midi_before_custom_audition,
        "custom-bound pad audition should emit AuditionSample rather than SendLiveMidi"
    );
    assert!(
        backend.recorded_commands().iter().any(|cmd| matches!(
            cmd,
            ProjectCommand::AuditionSample {
                sample_id: None,
                path,
                gain_db,
            } if *path == sample_path && (*gain_db - DEFAULT_AUDITION_GAIN_DB).abs() < f32::EPSILON
        )),
        "clicking audition on custom-bound pad 2 must emit ProjectCommand::AuditionSample"
    );
    let audition_state = backend.sample_audition_state();
    assert!(audition_state.is_playing);
    assert_eq!(audition_state.path, Some(sample_path));

    // 6. Click revert-to-default (`x`) on pad 2 -> emits `ClearDrumPadSample` & restores default label.
    click_selector(vcx, drum_pad_clear_selector(pad_idx).expect("pad 2 clear"));
    assert!(
        backend.recorded_commands().iter().any(|cmd| matches!(
            cmd,
            ProjectCommand::ClearDrumPadSample {
                track_id,
                pad_index,
            } if *track_id == trk_a_id && *pad_index == pad_u8
        )),
        "clicking revert on pad 2 must emit ProjectCommand::ClearDrumPadSample"
    );

    let cleared_snap = backend.snapshot();
    let cleared_rack = cleared_snap.tracks[0].resolved_rack();
    assert!(
        !cleared_rack
            .instrument
            .drum_pad_samples
            .contains_key(&pad_u8),
        "pad 2 binding should be cleared from snapshot"
    );
    assert_eq!(
        drum_pad_display_label(&cleared_rack, pad_idx),
        DEFAULT_DRUM_PAD_LABELS[pad_idx],
        "cleared pad 2 should revert to default studio label 'Snare'"
    );

    // Verify in a fresh window (free of gpui 0.2.2's retained debug_bounds map) that the clear
    // button is unmounted again after revert, while clicking audition emits live MIDI again.
    let fresh_backend = MockStudioBackend::new(cleared_snap);
    let (_fresh_harness, fresh_vcx) = cx.add_window_view(|_window, cx| {
        DrumPadDropHarness::new(
            fresh_backend.clone(),
            Some(trk_a_id.clone()),
            drag_payload,
            cx,
        )
    });
    fresh_vcx.simulate_resize(size(px(1440.0), px(480.0)));
    fresh_vcx.run_until_parked();
    assert!(
        fresh_vcx
            .debug_bounds(drum_pad_clear_selector(pad_idx).expect("pad 2 clear"))
            .is_none(),
        "clear button must unmount once pad 2 reverts to default"
    );
    click_selector(
        fresh_vcx,
        drum_pad_audition_selector(pad_idx).expect("pad 2 audition"),
    );
    assert_eq!(fresh_backend.recorded_live_midi().len(), 1);
    assert!(!fresh_backend.sample_audition_state().is_playing);
}

fn assert_bounds_within_viewport(child: Bounds<Pixels>, viewport: Bounds<Pixels>, label: &str) {
    assert!(
        child.origin.x >= viewport.origin.x
            && child.origin.y >= viewport.origin.y
            && child.right() <= viewport.right()
            && child.bottom() <= viewport.bottom(),
        "expected {label} ({child:?}) to fit strictly inside clipped viewport ({viewport:?})"
    );
}

#[gpui::test]
fn drum_16_pad_bottom_row_pad_15_fits_zone3_default_height_and_scrolls_when_constrained(
    cx: &mut TestAppContext,
) {
    let trk_a_id = TrackId::new("trk_a").expect("trk_a");
    let sample_sha = "b".repeat(64);
    let sample_path = PathBuf::from("/samples/crisp_ride_cymbal.wav");
    let drag_payload = SampleDragPayload::new(
        "smp_ride_15",
        "Crisp Ride Cymbal",
        sample_path.clone(),
        Some(Arc::from(sample_sha.as_str())),
        Some(SampleCategory::HiHat),
    )
    .expect("valid ride sample drag payload");

    let pad_idx: usize = 15;
    let pad_u8: u8 = 15;
    let pad15_cell_sel = drum_pad_cell_selector(pad_idx).expect("pad 15 cell");
    let pad15_audition_sel = drum_pad_audition_selector(pad_idx).expect("pad 15 audition");
    let pad15_clear_sel = drum_pad_clear_selector(pad_idx).expect("pad 15 clear");

    // 1. Realistic Zone 3 default height: 280px drawer - 1px border - 34px tab bar - 8px padding = 236px.
    let backend = MockStudioBackend::new(build_three_track_snapshot());
    let (_harness, vcx) = cx.add_window_view(|_window, cx| {
        DrumPadDropHarness::with_rack_size(
            backend.clone(),
            Some(trk_a_id.clone()),
            drag_payload.clone(),
            px(1440.0),
            px(236.0),
            cx,
        )
    });
    vcx.simulate_resize(size(px(1440.0), px(300.0)));
    vcx.run_until_parked();

    let root_bounds = vcx
        .debug_bounds(MACRO_RACK_ROOT_SELECTOR)
        .expect("macro rack root bounds");
    assert!(
        (f32::from(root_bounds.size.height) - 236.0).abs() <= 1.0,
        "expected realistic 236px Zone 3 MacroRackView height, got {:?}",
        root_bounds.size.height
    );

    // Every pad cell (0..15), including bottom-row pads 12..15, must stay inside the clipped viewport
    // with zero scrolling required before dragging a sample onto pad 15.
    for pad in 0..DRUM_PAD_COUNT {
        let cell_sel = drum_pad_cell_selector(pad).expect("pad cell selector");
        let pad_bounds = vcx
            .debug_bounds(cell_sel)
            .unwrap_or_else(|| panic!("expected pad {pad} bounds"));
        assert_bounds_within_viewport(pad_bounds, root_bounds, cell_sel);
    }

    // Audition unbound bottom-row pad 15 (`Ride`, MIDI 51) -> emits SendLiveMidi NoteOn.
    click_selector(vcx, pad15_audition_sel);
    let expected_pitch = Pitch::from_midi(DRUM_PAD_BASE_MIDI_NOTE + pad_u8).expect("MIDI 51");
    let live_midi = backend.recorded_live_midi();
    assert_eq!(live_midi.len(), 1);
    assert_eq!(live_midi[0].target_track_id, Some(trk_a_id.clone()));
    assert_eq!(
        live_midi[0].message,
        LiveMidiMessage::NoteOn {
            channel: MidiChannel::CH1,
            pitch: expected_pitch,
            velocity: DEFAULT_DRUM_PAD_AUDITION_VELOCITY,
        }
    );

    // Drag & drop `SampleDragPayload` onto bottom-row pad 15 inside the 236px Zone 3 viewport.
    simulate_drag_drop(vcx, TEST_SAMPLE_DRAG_SOURCE_SELECTOR, pad15_cell_sel);
    assert!(
        backend.recorded_commands().iter().any(|cmd| matches!(
            cmd,
            ProjectCommand::SetDrumPadSample {
                track_id,
                pad_index: 15,
                sample_path: path,
                sample_name,
                sample_sha256,
            } if *track_id == trk_a_id
                && *path == sample_path
                && sample_name.as_deref() == Some("Crisp Ride Cymbal")
                && sample_sha256.as_deref() == Some(sample_sha.as_str())
        )),
        "dropping SampleDragPayload onto pad 15 at 236px height must dispatch SetDrumPadSample"
    );

    // Refresh layout so clear button bounds are registered, then verify audition & clear on pad 15.
    vcx.simulate_resize(size(px(1442.0), px(300.0)));
    vcx.run_until_parked();
    let clear_bounds = vcx
        .debug_bounds(pad15_clear_sel)
        .expect("pad 15 clear button must mount after drop");
    assert_bounds_within_viewport(clear_bounds, root_bounds, pad15_clear_sel);

    click_selector(vcx, pad15_audition_sel);
    assert!(
        backend.recorded_commands().iter().any(|cmd| matches!(
            cmd,
            ProjectCommand::AuditionSample {
                sample_id: None,
                path,
                gain_db,
            } if *path == sample_path && (*gain_db - DEFAULT_AUDITION_GAIN_DB).abs() < f32::EPSILON
        )),
        "auditioning custom-bound pad 15 must emit AuditionSample"
    );
    assert!(backend.sample_audition_state().is_playing);

    click_selector(vcx, pad15_clear_sel);
    assert!(
        backend.recorded_commands().iter().any(|cmd| matches!(
            cmd,
            ProjectCommand::ClearDrumPadSample {
                track_id,
                pad_index: 15,
            } if *track_id == trk_a_id
        )),
        "clicking clear on pad 15 must emit ClearDrumPadSample"
    );
    assert_eq!(
        drum_pad_display_label(&backend.snapshot().tracks[0].resolved_rack(), pad_idx),
        DEFAULT_DRUM_PAD_LABELS[pad_idx]
    );

    // 2. Constrained / wrapped-header Zone 3 (e.g. narrow 780px width with both Sample Browser
    //    and Crew Dock open, at default 236px height where the header wraps onto 2 rows):
    //    device chain MUST scroll vertically so bottom-row pad 15 becomes reachable for drop/audition/clear.
    let compact_backend = MockStudioBackend::new(build_three_track_snapshot());
    let (_compact_harness, compact_vcx) = cx.add_window_view(|_window, cx| {
        DrumPadDropHarness::with_rack_size(
            compact_backend.clone(),
            Some(trk_a_id.clone()),
            drag_payload,
            px(780.0),
            px(236.0),
            cx,
        )
    });
    compact_vcx.simulate_resize(size(px(800.0), px(300.0)));
    compact_vcx.run_until_parked();

    let compact_root = compact_vcx
        .debug_bounds(MACRO_RACK_ROOT_SELECTOR)
        .expect("compact macro rack root bounds");
    let pad15_before_scroll = compact_vcx
        .debug_bounds(pad15_cell_sel)
        .expect("pad 15 bounds before scroll");
    assert!(
        pad15_before_scroll.bottom() > compact_root.bottom(),
        "sanity check: wrapped-header 780x236 viewport should initially overflow pad 15 ({pad15_before_scroll:?}) past root ({compact_root:?})"
    );

    // Scroll vertically inside the visible portion of the device chain (`pad 0` is visible near the top).
    let pad0_bounds = compact_vcx
        .debug_bounds(drum_pad_cell_selector(0).expect("pad 0 cell"))
        .expect("pad 0 bounds");
    assert_bounds_within_viewport(pad0_bounds, compact_root, "pad 0 before scroll");
    let scroll_pos = center_of(pad0_bounds);
    compact_vcx.simulate_event(ScrollWheelEvent {
        position: scroll_pos,
        delta: ScrollDelta::Pixels(point(px(0.0), px(-36.0))),
        modifiers: Modifiers::none(),
        touch_phase: TouchPhase::Moved,
    });
    compact_vcx.simulate_event(ScrollWheelEvent {
        position: scroll_pos,
        delta: ScrollDelta::Pixels(point(px(0.0), px(0.0))),
        modifiers: Modifiers::none(),
        touch_phase: TouchPhase::Ended,
    });
    compact_vcx.run_until_parked();

    let pad15_after_scroll = compact_vcx
        .debug_bounds(pad15_cell_sel)
        .expect("pad 15 bounds after scroll");
    assert!(
        pad15_after_scroll.origin.y < pad15_before_scroll.origin.y,
        "vertical scroll wheel must shift pad 15 upward ({pad15_before_scroll:?} -> {pad15_after_scroll:?})"
    );
    assert_bounds_within_viewport(pad15_after_scroll, compact_root, pad15_cell_sel);

    // Drag-drop, audition, and clear on scrolled pad 15 must all succeed inside the clipped viewport.
    simulate_drag_drop(
        compact_vcx,
        TEST_SAMPLE_DRAG_SOURCE_SELECTOR,
        pad15_cell_sel,
    );
    let recorded_compact = compact_backend.recorded_commands();
    assert!(
        compact_backend.snapshot().tracks[0]
            .resolved_rack()
            .instrument
            .drum_pad_samples
            .contains_key(&pad_u8),
        "scrolled pad 15 must accept SampleDragPayload drop (root={compact_root:?}, pad0={pad0_bounds:?}, before={pad15_before_scroll:?}, after={pad15_after_scroll:?}, cmds={recorded_compact:?})"
    );
    compact_vcx.simulate_resize(size(px(802.0), px(300.0)));
    compact_vcx.run_until_parked();
    click_selector(compact_vcx, pad15_audition_sel);
    assert!(compact_backend.sample_audition_state().is_playing);
    click_selector(compact_vcx, pad15_clear_sel);
    assert!(
        !compact_backend.snapshot().tracks[0]
            .resolved_rack()
            .instrument
            .drum_pad_samples
            .contains_key(&pad_u8),
        "scrolled pad 15 clear button must revert custom binding"
    );
}
