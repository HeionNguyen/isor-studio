use std::sync::Arc;

use gpui::{
    Entity, KeyDownEvent, KeyUpEvent, Keystroke, Modifiers, TestAppContext, VisualTestContext, px,
    size,
};
use isor_core::{
    DEFAULT_PPQ, DEFAULT_SAMPLE_RATE, Pitch, PitchClass, SamplePos, Scale, ScaleMode, SectionId,
    TimeSignature, TrackId,
};
use isor_protocol::{
    LiveMidiMessage, LiveMidiRecord, LiveMidiSource, LoopRange, MasterTelemetryMeterView,
    MidiChannel, MockStudioBackend, ProjectCommand, RealtimeTelemetryReader, SessionViewSnapshot,
    SongSection, StereoPeakRms, StudioBackendHandle, TrackKind, TrackSnapshot,
};
use isor_ui_kit::PeakMeter;
use isor_workspace::{
    ComputerMidiController, ComputerMidiKeyOutcome, DEFAULT_BASE_MIDI,
    DEFAULT_COMPUTER_MIDI_VELOCITY, DEFAULT_MIDI_WAKE_FRAMES, IsorWorkspace, MAX_BASE_MIDI,
    MIN_BASE_MIDI, QWERTY_CHROMATIC_KEYS, Zone1TelemetryPaintState, clamp_transport_bpm,
    cycle_scale_mode, cycle_scale_root, cycle_time_signature, format_rt_cpu_percent,
};

fn build_transport_midi_fixture() -> SessionViewSnapshot {
    let mut snap = SessionViewSnapshot::default();
    snap.transport.title = Arc::from("Midnight Transit");
    snap.transport.bpm = 120.0;
    snap.transport.time_signature = TimeSignature::COMMON_4_4;
    snap.transport.ppq = DEFAULT_PPQ;
    snap.transport.scale = Scale::new(PitchClass::C, ScaleMode::Ionian, true);
    snap.transport.loop_range = None;

    let intro = SongSection::new(
        SectionId::new("sec_intro").unwrap_or_else(|e| panic!("{e}")),
        "Intro",
        1,
        4,
        "#4ea1ff",
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let groove = SongSection::new(
        SectionId::new("sec_groove").unwrap_or_else(|e| panic!("{e}")),
        "Groove",
        5,
        8,
        "#34d399",
    )
    .unwrap_or_else(|e| panic!("{e}"));
    snap.sections = Arc::from([intro, groove]);

    let synth = TrackSnapshot::new(
        TrackId::new("trk_synth").unwrap_or_else(|e| panic!("{e}")),
        "Lead Synth",
        TrackKind::Midi,
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let bass = TrackSnapshot::new(
        TrackId::new("trk_bass").unwrap_or_else(|e| panic!("{e}")),
        "Mono Bass",
        TrackKind::Midi,
    )
    .unwrap_or_else(|e| panic!("{e}"));
    snap.tracks = Arc::from([Arc::new(synth), Arc::new(bass)]);
    snap
}

fn key_down(vcx: &mut VisualTestContext, key_spec: &str, is_held: bool) {
    let keystroke = Keystroke::parse(key_spec).unwrap_or_else(|e| panic!("bad keystroke: {e}"));
    vcx.simulate_event(KeyDownEvent { keystroke, is_held });
}

fn key_up(vcx: &mut VisualTestContext, key_spec: &str) {
    let keystroke = Keystroke::parse(key_spec).unwrap_or_else(|e| panic!("bad keystroke: {e}"));
    vcx.simulate_event(KeyUpEvent { keystroke });
}

fn drive_paint_frame(vcx: &mut VisualTestContext, frame_step: u32) {
    let width = if frame_step.is_multiple_of(2) {
        1280.0
    } else {
        1281.0
    };
    vcx.simulate_resize(size(px(width), px(760.0)));
    vcx.run_until_parked();
}

#[test]
fn computer_midi_and_transport_helpers_respect_all_bounds() {
    // BPM clamping (`1.0..=999.0`, NaN -> 120.0)
    assert_eq!(clamp_transport_bpm(-25.0), 1.0);
    assert_eq!(clamp_transport_bpm(0.0), 1.0);
    assert_eq!(clamp_transport_bpm(128.5), 128.5);
    assert_eq!(clamp_transport_bpm(1500.0), 999.0);
    assert_eq!(clamp_transport_bpm(f64::NAN), 120.0);

    // TimeSignature 4-step cycle (`4/4 -> 3/4 -> 6/8 -> 5/4 -> 4/4`)
    let ts0 = TimeSignature::COMMON_4_4;
    let ts1 = cycle_time_signature(ts0);
    let ts2 = cycle_time_signature(ts1);
    let ts3 = cycle_time_signature(ts2);
    let ts4 = cycle_time_signature(ts3);
    assert_eq!((ts1.numerator(), ts1.denominator()), (3, 4));
    assert_eq!((ts2.numerator(), ts2.denominator()), (6, 8));
    assert_eq!((ts3.numerator(), ts3.denominator()), (5, 4));
    assert_eq!(ts4, ts0);

    // Scale root 12-semitone cycle & ScaleMode 13-mode cycle
    let mut root = PitchClass::C;
    for _ in 0..12 {
        root = cycle_scale_root(root);
    }
    assert_eq!(root, PitchClass::C);

    let mut mode = ScaleMode::Ionian;
    for _ in 0..13 {
        mode = cycle_scale_mode(mode);
    }
    assert_eq!(mode, ScaleMode::Ionian);

    assert_eq!(format_rt_cpu_percent(0), "0.0%");
    assert_eq!(format_rt_cpu_percent(125), "12.5%");

    // All 18 chromatic QWERTY keys map `+0..=+17` semitones from `C4 = 60`
    let mut ctrl = ComputerMidiController::new();
    assert_eq!(ctrl.base_midi(), DEFAULT_BASE_MIDI);
    assert_eq!(ctrl.velocity(), DEFAULT_COMPUTER_MIDI_VELOCITY);
    ctrl.set_armed(true);

    for (expected_offset, (key, offset)) in QWERTY_CHROMATIC_KEYS.iter().enumerate() {
        assert_eq!(usize::from(*offset), expected_offset);
        let expected_pitch =
            Pitch::from_midi(DEFAULT_BASE_MIDI + *offset).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(
            ctrl.handle_key_down(key, false, false),
            ComputerMidiKeyOutcome::EmitMidi(LiveMidiMessage::NoteOn {
                channel: MidiChannel::CH1,
                pitch: expected_pitch,
                velocity: DEFAULT_COMPUTER_MIDI_VELOCITY,
            })
        );
        // Repeat while held must be suppressed
        assert_eq!(
            ctrl.handle_key_down(key, true, false),
            ComputerMidiKeyOutcome::ConsumedNoMidi
        );
        assert_eq!(
            ctrl.handle_key_down(key, false, false),
            ComputerMidiKeyOutcome::ConsumedNoMidi
        );
        assert_eq!(
            ctrl.handle_key_up(key),
            Some(LiveMidiMessage::NoteOff {
                channel: MidiChannel::CH1,
                pitch: expected_pitch,
                release_velocity: 0,
            })
        );
    }

    // Octave bounds `MIN_BASE_MIDI..=MAX_BASE_MIDI` (`0..=108`)
    for _ in 0..12 {
        let _ = ctrl.handle_key_down("z", false, false);
    }
    assert_eq!(ctrl.base_midi(), MIN_BASE_MIDI);
    for _ in 0..20 {
        let _ = ctrl.handle_key_down("x", false, false);
    }
    assert_eq!(ctrl.base_midi(), MAX_BASE_MIDI);

    // Lock-free MIDI wake countdown (`fetch_max` extension + atomic decrement to 0)
    let wake_probe = Zone1TelemetryPaintState::new();
    assert_eq!(wake_probe.midi_wake_frames_remaining(), 0);
    assert!(!wake_probe.consume_midi_wake_frame());
    wake_probe.kick_midi_wake(8);
    assert_eq!(wake_probe.midi_wake_frames_remaining(), 8);
    wake_probe.kick_midi_wake(4);
    assert_eq!(
        wake_probe.midi_wake_frames_remaining(),
        8,
        "smaller kick must never shorten an active larger wake window"
    );
    wake_probe.kick_midi_wake(DEFAULT_MIDI_WAKE_FRAMES);
    assert_eq!(
        wake_probe.midi_wake_frames_remaining(),
        DEFAULT_MIDI_WAKE_FRAMES
    );
    for expected_after in (0..DEFAULT_MIDI_WAKE_FRAMES).rev() {
        assert!(wake_probe.consume_midi_wake_frame());
        assert_eq!(wake_probe.midi_wake_frames_remaining(), expected_after);
    }
    assert!(!wake_probe.consume_midi_wake_frame());
}

#[gpui::test]
fn zone1_interactive_transport_controls_dispatch_protocol_commands(cx: &mut TestAppContext) {
    let snap = build_transport_midi_fixture();
    let backend = Arc::new(MockStudioBackend::new(snap.clone()));

    let (view, vcx): (Entity<IsorWorkspace>, &mut VisualTestContext) =
        cx.add_window_view(|window, cx| {
            IsorWorkspace::from_arc(Arc::clone(&backend), snap, window, cx)
        });
    vcx.run_until_parked();

    // 1. Play / Stop via `Space` and via `"transport-play-toggle"` button.
    vcx.simulate_keystrokes("space");
    vcx.run_until_parked();
    assert!(view.read_with(vcx, |ws, _| ws.is_playing()));

    let play_btn = vcx
        .debug_bounds("transport-play-toggle")
        .unwrap_or_else(|| panic!("missing transport-play-toggle"));
    vcx.simulate_click(play_btn.center(), Modifiers::none());
    vcx.run_until_parked();
    assert!(!view.read_with(vcx, |ws, _| ws.is_playing()));

    // 2. Return to Start (`Seek(SamplePos::ZERO)`) via button AND `Home` keybinding.
    backend.mock_telemetry().set_playhead_samples(192_000);
    let rewind_btn = vcx
        .debug_bounds("transport-return-to-start")
        .unwrap_or_else(|| panic!("missing transport-return-to-start"));
    vcx.simulate_click(rewind_btn.center(), Modifiers::none());
    vcx.run_until_parked();
    assert_eq!(backend.mock_telemetry().playhead_samples(), 0);
    assert_eq!(
        backend.recorded_commands().last(),
        Some(&ProjectCommand::Seek(SamplePos::ZERO))
    );

    backend.mock_telemetry().set_playhead_samples(96_000);
    vcx.simulate_keystrokes("home");
    vcx.run_until_parked();
    assert_eq!(backend.mock_telemetry().playhead_samples(), 0);

    backend.mock_telemetry().set_playhead_samples(48_000);
    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();
    assert_eq!(backend.mock_telemetry().playhead_samples(), 0);

    // 3. Loop Toggle (`L` key when `!ChatInput && !ComputerKeyboard` + `[Loop]` button):
    //    Initializes from first SongSection (`1..5`, enabled=true) when `loop_range == None`,
    //    then `[Loop]` button toggles `enabled` to `false`.
    assert!(view.read_with(vcx, |ws, _| ws.snapshot().transport.loop_range.is_none()));
    vcx.simulate_keystrokes("l");
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.loop_range),
        LoopRange::new(1, 5, true).ok()
    );

    let loop_btn = vcx
        .debug_bounds("transport-loop-toggle")
        .unwrap_or_else(|| panic!("missing transport-loop-toggle"));
    vcx.simulate_click(loop_btn.center(), Modifiers::none());
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.loop_range),
        LoopRange::new(1, 5, false).ok()
    );

    // 4. Interactive BPM `-` / `+` buttons + strict `1.0..=999.0` clamping.
    let bpm_inc = vcx
        .debug_bounds("transport-bpm-inc")
        .unwrap_or_else(|| panic!("missing transport-bpm-inc"));
    let bpm_dec = vcx
        .debug_bounds("transport-bpm-dec")
        .unwrap_or_else(|| panic!("missing transport-bpm-dec"));
    vcx.simulate_click(bpm_inc.center(), Modifiers::none());
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.bpm),
        121.0
    );

    vcx.simulate_click(bpm_dec.center(), Modifiers::none());
    vcx.simulate_click(bpm_dec.center(), Modifiers::none());
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.bpm),
        119.0
    );

    view.update(vcx, |ws, cx| ws.set_bpm_clamped(0.2, cx));
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.bpm),
        1.0
    );
    vcx.simulate_click(bpm_dec.center(), Modifiers::none());
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.bpm),
        1.0
    );

    view.update(vcx, |ws, cx| ws.set_bpm_clamped(1_200.0, cx));
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.bpm),
        999.0
    );
    vcx.simulate_click(bpm_inc.center(), Modifiers::none());
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.bpm),
        999.0
    );

    // 5. Interactive Time Signature selector (`4/4 -> 3/4 -> 6/8 -> 5/4 -> 4/4`).
    let ts_btn = vcx
        .debug_bounds("transport-timesig-cycle")
        .unwrap_or_else(|| panic!("missing transport-timesig-cycle"));
    vcx.simulate_click(ts_btn.center(), Modifiers::none());
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.time_signature),
        TimeSignature::new(3, 4).unwrap_or_else(|e| panic!("{e}"))
    );
    vcx.simulate_click(ts_btn.center(), Modifiers::none());
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.time_signature),
        TimeSignature::new(6, 8).unwrap_or_else(|e| panic!("{e}"))
    );

    // 6. Global Key Root, Scale Mode, and Scale-Lock toggle controls (`ProjectCommand::SetScale`).
    let root_btn = vcx
        .debug_bounds("transport-scale-root-btn")
        .unwrap_or_else(|| panic!("missing transport-scale-root-btn"));
    let mode_btn = vcx
        .debug_bounds("transport-scale-mode-btn")
        .unwrap_or_else(|| panic!("missing transport-scale-mode-btn"));
    let lock_btn = vcx
        .debug_bounds("transport-scale-lock-btn")
        .unwrap_or_else(|| panic!("missing transport-scale-lock-btn"));

    vcx.simulate_click(root_btn.center(), Modifiers::none());
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.scale),
        Scale::new(PitchClass::Cs, ScaleMode::Ionian, true)
    );

    vcx.simulate_click(mode_btn.center(), Modifiers::none());
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.scale),
        Scale::new(PitchClass::Cs, ScaleMode::Aeolian, true)
    );

    vcx.simulate_click(lock_btn.center(), Modifiers::none());
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.scale),
        Scale::new(PitchClass::Cs, ScaleMode::Aeolian, false)
    );
}

#[gpui::test]
fn cmd_k_computer_midi_repeat_suppression_octave_velocity_and_chat_focus_yield(
    cx: &mut TestAppContext,
) {
    let snap = build_transport_midi_fixture();
    let backend = Arc::new(MockStudioBackend::new(snap.clone()));

    let (view, vcx): (Entity<IsorWorkspace>, &mut VisualTestContext) =
        cx.add_window_view(|window, cx| {
            IsorWorkspace::from_arc(Arc::clone(&backend), snap, window, cx)
        });
    vcx.run_until_parked();

    let trk_synth = TrackId::new("trk_synth").unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.selected_track_id().cloned()),
        Some(trk_synth.clone())
    );

    // Arm `Cmd+K` via keyboard shortcut `cmd-k`.
    vcx.simulate_keystrokes("cmd-k");
    vcx.run_until_parked();
    assert!(view.read_with(vcx, |ws, _| ws.is_computer_keyboard_armed()));

    let rev_before_midi = view.read_with(vcx, |ws, _| ws.snapshot().revision_id);
    let can_undo_before_midi = view.read_with(vcx, |ws, _| ws.snapshot().can_undo);

    // 1. Key-repeat suppression: press `a` (`C4 = 60`), send two `is_held: true` repeats, then release `a`.
    key_down(vcx, "a", false);
    key_down(vcx, "a", true);
    key_down(vcx, "a", true);
    vcx.run_until_parked();
    assert_eq!(
        backend.recorded_live_midi(),
        vec![LiveMidiRecord {
            target_track_id: Some(trk_synth.clone()),
            message: LiveMidiMessage::NoteOn {
                channel: MidiChannel::CH1,
                pitch: Pitch::from_midi(60).unwrap_or_else(|e| panic!("{e}")),
                velocity: 100,
            },
            source: LiveMidiSource::ComputerKeyboard,
        }]
    );

    key_up(vcx, "a");
    vcx.run_until_parked();
    assert_eq!(backend.recorded_live_midi().len(), 2);
    assert_eq!(
        backend.recorded_live_midi()[1].message,
        LiveMidiMessage::NoteOff {
            channel: MidiChannel::CH1,
            pitch: Pitch::from_midi(60).unwrap_or_else(|e| panic!("{e}")),
            release_velocity: 0,
        }
    );

    // 2. While `Cmd+K` is armed, pressing `l` plays `D5` (`+14 = 74`) instead of toggling `LoopRange`!
    key_down(vcx, "l", false);
    key_up(vcx, "l");
    vcx.run_until_parked();
    assert!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.loop_range.is_none()),
        "L must play D5 (+14 semitones) rather than ToggleLoop while Cmd+K is armed"
    );
    assert_eq!(backend.recorded_live_midi().len(), 4);
    assert_eq!(
        backend.recorded_live_midi()[2].message,
        LiveMidiMessage::NoteOn {
            channel: MidiChannel::CH1,
            pitch: Pitch::from_midi(74).unwrap_or_else(|e| panic!("{e}")),
            velocity: 100,
        }
    );
    assert_eq!(
        backend.recorded_live_midi()[3].message,
        LiveMidiMessage::NoteOff {
            channel: MidiChannel::CH1,
            pitch: Pitch::from_midi(74).unwrap_or_else(|e| panic!("{e}")),
            release_velocity: 0,
        }
    );

    // 3. Velocity clamping (`V` up to 127, `C` down) + Octave shift (`X`) while holding a note flushes `AllNotesOff`!
    key_down(vcx, "v", false);
    key_up(vcx, "v");
    key_down(vcx, "v", false);
    key_up(vcx, "v");
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.computer_keyboard_velocity()),
        127
    );

    // Hold `a` (`C4 = 60` @ vel 127), then shift octave UP (`x`) while `a` is still held:
    key_down(vcx, "a", false);
    key_down(vcx, "x", false);
    key_up(vcx, "x");
    // Releasing physical `a` after `AllNotesOff` must NOT emit a stale NoteOff:
    key_up(vcx, "a");
    vcx.run_until_parked();

    assert_eq!(
        view.read_with(vcx, |ws, _| ws.computer_keyboard_base_midi()),
        72
    );
    assert_eq!(backend.recorded_live_midi().len(), 6);
    assert_eq!(
        backend.recorded_live_midi()[4].message,
        LiveMidiMessage::NoteOn {
            channel: MidiChannel::CH1,
            pitch: Pitch::from_midi(60).unwrap_or_else(|e| panic!("{e}")),
            velocity: 127,
        }
    );
    assert_eq!(
        backend.recorded_live_midi()[5].message,
        LiveMidiMessage::AllNotesOff { channel: None }
    );

    // 4. Focus-yield stuck-note safety: hold `k` (`C6 = 84`), then focus `ChatInput` by clicking `"crew-chat-input"`.
    //    MUST immediately dispatch `AllNotesOff` and let `Space`, `L`, `a`, `k` type into `ChatInput`!
    key_down(vcx, "k", false);
    vcx.run_until_parked();
    assert_eq!(backend.recorded_live_midi().len(), 7);
    assert!(backend.mock_telemetry().midi_in_active());

    let chat_input_bounds = vcx
        .debug_bounds("crew-chat-input")
        .unwrap_or_else(|| panic!("missing crew-chat-input"));
    vcx.simulate_click(chat_input_bounds.center(), Modifiers::none());
    key_up(vcx, "k");
    vcx.run_until_parked();

    assert!(vcx.update(|window, app| view.read(app).is_chat_input_focused(window)));
    assert_eq!(backend.recorded_live_midi().len(), 8);
    assert_eq!(
        backend.recorded_live_midi()[7].message,
        LiveMidiMessage::AllNotesOff { channel: None }
    );
    assert!(!backend.mock_telemetry().midi_in_active());

    let cmds_before_typing = backend.recorded_commands().len();
    let midi_before_typing = backend.recorded_live_midi().len();

    vcx.simulate_keystrokes("space l a k");
    vcx.run_until_parked();

    assert_eq!(
        view.read_with(vcx, |ws, _| ws.chat_draft().to_owned()),
        " lak"
    );
    assert_eq!(
        backend.recorded_commands().len(),
        cmds_before_typing,
        "typing Space, L, a, k in ChatInput must fire zero transport or MIDI commands"
    );
    assert_eq!(backend.recorded_live_midi().len(), midi_before_typing);

    // 5. Blur ChatInput (`Escape`), hold `s`, then focus ChatInput via `Cmd+Shift+J` (and also test disarm via button).
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    assert!(!vcx.update(|window, app| view.read(app).is_chat_input_focused(window)));

    key_down(vcx, "s", false);
    vcx.run_until_parked();
    assert_eq!(backend.recorded_live_midi().len(), 9);

    vcx.simulate_keystrokes("cmd-shift-j");
    key_up(vcx, "s");
    vcx.run_until_parked();
    assert_eq!(backend.recorded_live_midi().len(), 10);
    assert_eq!(
        backend.recorded_live_midi()[9].message,
        LiveMidiMessage::AllNotesOff { channel: None }
    );

    // Blur ChatInput, hold `d`, then disarm `Cmd+K` via Zone 1 `[Cmd+K]` toggle button -> `AllNotesOff`!
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    key_down(vcx, "d", false);
    vcx.run_until_parked();
    assert_eq!(backend.recorded_live_midi().len(), 11);

    let cmd_k_btn = vcx
        .debug_bounds("transport-cmd-k-toggle")
        .unwrap_or_else(|| panic!("missing transport-cmd-k-toggle"));
    vcx.simulate_click(cmd_k_btn.center(), Modifiers::none());
    key_up(vcx, "d");
    vcx.run_until_parked();

    assert!(!view.read_with(vcx, |ws, _| ws.is_computer_keyboard_armed()));
    assert_eq!(backend.recorded_live_midi().len(), 12);
    assert_eq!(
        backend.recorded_live_midi()[11].message,
        LiveMidiMessage::AllNotesOff { channel: None }
    );

    // Ephemeral `SendLiveMidi` guarantee: ZERO snapshot revision or undo-stack churn!
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().revision_id),
        rev_before_midi
    );
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().can_undo),
        can_undo_before_midi
    );
}

#[gpui::test]
fn telemetry_120hz_updates_produce_zero_entity_rerenders_and_paint_accurately(
    cx: &mut TestAppContext,
) {
    let snap = build_transport_midi_fixture();
    let backend = Arc::new(MockStudioBackend::new(snap.clone()));

    let (view, vcx): (Entity<IsorWorkspace>, &mut VisualTestContext) =
        cx.add_window_view(|window, cx| {
            IsorWorkspace::from_arc(Arc::clone(&backend), snap, window, cx)
        });
    vcx.run_until_parked();

    assert!(vcx.debug_bounds("transport-dual-clock").is_some());
    assert!(vcx.debug_bounds("transport-midi-in-led").is_some());
    assert!(vcx.debug_bounds("transport-rt-cpu").is_some());
    assert!(vcx.debug_bounds("zone1-master-meter").is_some());

    let paint_state = view.read_with(vcx, |ws, _| Arc::clone(ws.telemetry_paint_state()));
    let timeline_probe = view.read_with(vcx, |ws, _| Arc::clone(ws.timeline_playhead_probe()));
    let tempo_map = view.read_with(vcx, |ws, _| ws.current_tempo_map());

    // Initially at rest: zero animation frames requested.
    assert!(!paint_state.last_clock_requested_frame());
    assert!(!paint_state.last_midi_requested_frame());
    assert!(!paint_state.last_cpu_requested_frame());
    assert!(!timeline_probe.last_requested_animation_frame());

    // 1. Mutate all high-rate lock-free telemetry channels across 120 simulated buffers + `SendLiveMidi`,
    //    then drive `vcx.run_until_parked()`: `workspace.render_count()` MUST NOT increment!
    let renders_before = view.read_with(vcx, |ws, _| ws.render_count());
    let tel = backend.mock_telemetry();

    for frame in 1..=120_u64 {
        tel.set_playhead_samples(frame * 3_200); // 120 * 3,200 = 384,000 samples = Bar 5.1.000 (8.0s)
        tel.set_rt_playing(true);
        tel.set_rt_cpu_load_permille(125); // 12.5%
        tel.set_master_meter(StereoPeakRms {
            peak_l: 0.72,
            peak_r: 0.68,
            rms_l: 0.41,
            rms_r: 0.39,
        });
        tel.set_track_meters(&[
            StereoPeakRms {
                peak_l: 0.64,
                peak_r: 0.60,
                rms_l: 0.35,
                rms_r: 0.33,
            },
            StereoPeakRms {
                peak_l: 0.51,
                peak_r: 0.49,
                rms_l: 0.28,
                rms_r: 0.27,
            },
        ]);
    }
    tel.record_midi_message(LiveMidiMessage::NoteOn {
        channel: MidiChannel::CH1,
        pitch: Pitch::MIDDLE_C,
        velocity: 108,
    });

    vcx.run_until_parked();

    let renders_after_telemetry = view.read_with(vcx, |ws, _| ws.render_count());
    assert_eq!(
        renders_after_telemetry, renders_before,
        "high-rate telemetry mutations must NEVER trigger cx.notify() or increment IsorWorkspace::render_count()"
    );

    // Verify PeakMeter adapter (`MasterTelemetryMeterView`) and track meters sample atomic values directly.
    let master_view = PeakMeter::from_telemetry(
        "verify-master",
        Arc::new(MasterTelemetryMeterView(backend.telemetry())),
        0,
    );
    assert!((master_view.sample_frame().peak_l - 0.72).abs() < 1e-5);
    let trk0_view = PeakMeter::from_telemetry("verify-trk0", backend.telemetry(), 0);
    assert!((trk0_view.sample_frame().peak_l - 0.64).abs() < 1e-5);

    // 2. Drive a window frame redraw and verify all custom `Element::paint` passes read the new telemetry.
    let clock_paints_before = paint_state.clock_paint_count();
    vcx.simulate_resize(size(px(1280.0), px(760.0)));
    vcx.run_until_parked();

    assert!(paint_state.clock_paint_count() > clock_paints_before);
    assert_eq!(paint_state.last_playhead_samples(), 384_000);
    assert_eq!(paint_state.last_sample_rate(), DEFAULT_SAMPLE_RATE);
    assert_eq!(
        paint_state.last_formatted_clocks(&tempo_map),
        ("005.1.000".to_owned(), "00:08.000".to_owned())
    );
    assert_eq!(paint_state.last_rt_cpu_permille(), 125);
    assert_eq!(paint_state.last_formatted_cpu_percent(), "12.5%");
    assert!((paint_state.last_master_peaks().0 - 0.72).abs() < 1e-5);
    assert!(paint_state.last_midi_active());
    assert_eq!(paint_state.last_midi_event_count(), 1);
    assert!(paint_state.last_clock_requested_frame());
    assert!(paint_state.last_midi_requested_frame());
    assert!(paint_state.last_cpu_requested_frame());

    // Zone 2 TimelinePlayheadOverlay painted at `4 bars * 48.0 px/bar = 192.0 px`.
    assert_eq!(timeline_probe.last_playhead_samples(), 384_000);
    assert!((timeline_probe.last_x_px() - 192.0).abs() < 1e-3);
    assert!(timeline_probe.last_requested_animation_frame());

    // 3. Return engine to idle silence -> next paint pass stops requesting animation frames.
    tel.set_rt_playing(false);
    tel.set_master_meter(StereoPeakRms::SILENCE);
    tel.clear_midi_activity();
    vcx.simulate_resize(size(px(1260.0), px(760.0)));
    vcx.run_until_parked();

    assert!(!paint_state.last_clock_requested_frame());
    assert!(!paint_state.last_midi_requested_frame());
    assert!(!paint_state.last_cpu_requested_frame());
    assert!(!timeline_probe.last_requested_animation_frame());
}

#[gpui::test]
fn stopped_cmd_k_live_midi_wakes_120hz_paint_loop_without_entity_rerenders_and_settles_to_idle(
    cx: &mut TestAppContext,
) {
    let snap = build_transport_midi_fixture();
    let backend = Arc::new(MockStudioBackend::new(snap.clone()));

    let (view, vcx): (Entity<IsorWorkspace>, &mut VisualTestContext) =
        cx.add_window_view(|window, cx| {
            IsorWorkspace::from_arc(Arc::clone(&backend), snap, window, cx)
        });
    vcx.run_until_parked();

    let paint_state = view.read_with(vcx, |ws, _| Arc::clone(ws.telemetry_paint_state()));
    let mut resize_step = 0_u32;

    // Transport is stopped and silent -> 0 idle animation frames requested.
    assert!(!view.read_with(vcx, |ws, _| ws.is_playing()));
    assert!(!backend.mock_telemetry().is_rt_playing());
    assert_eq!(paint_state.midi_wake_frames_remaining(), 0);
    assert!(!paint_state.last_midi_active());
    assert!(!paint_state.last_midi_requested_frame());

    // Arm `Cmd+K` while transport remains stopped.
    vcx.simulate_keystrokes("cmd-k");
    vcx.run_until_parked();
    assert!(view.read_with(vcx, |ws, _| ws.is_computer_keyboard_armed()));
    assert!(!view.read_with(vcx, |ws, _| ws.is_playing()));
    assert_eq!(paint_state.midi_wake_frames_remaining(), 0);
    assert!(!paint_state.last_midi_requested_frame());

    // 1. Fire `KeyDown` (+ held key-repeat) while stopped:
    //    MUST arm `midi_wake_frames`, schedule a next-frame wake, and dispatch `SendLiveMidi`
    //    with ZERO `IsorWorkspace::render_count()` increment!
    assert_eq!(paint_state.input_wake_schedule_count(), 0);
    let renders_before_keydown = view.read_with(vcx, |ws, _| ws.render_count());
    key_down(vcx, "a", false);
    key_down(vcx, "a", true);
    vcx.run_until_parked();

    assert_eq!(
        view.read_with(vcx, |ws, _| ws.render_count()),
        renders_before_keydown,
        "Cmd+K KeyDown note press must NEVER emit cx.notify() or increment IsorWorkspace::render_count()"
    );
    assert_eq!(paint_state.input_wake_schedule_count(), 1);
    assert_eq!(
        paint_state.midi_wake_frames_remaining(),
        DEFAULT_MIDI_WAKE_FRAMES
    );
    assert_eq!(backend.recorded_live_midi().len(), 1);
    assert!(backend.mock_telemetry().midi_in_active());

    // 2. Subsequent paint passes while `midi_in_active == true` observe `last_midi_active() == true`,
    //    sustain `request_animation_frame()`, and preserve the post-release wake window.
    for _ in 0..3 {
        let midi_paints_before = paint_state.midi_paint_count();
        resize_step += 1;
        drive_paint_frame(vcx, resize_step);
        assert!(paint_state.midi_paint_count() > midi_paints_before);
        assert!(paint_state.last_midi_active());
        assert!(paint_state.last_midi_requested_frame());
        assert_eq!(
            paint_state.midi_wake_frames_remaining(),
            DEFAULT_MIDI_WAKE_FRAMES
        );
    }

    // Partially consume 2 wake frames so we also verify `KeyUp` refreshes the full wake window,
    // and assert `render_count()` invariance across `KeyUp` + another `KeyDown`/`KeyUp` tap!
    assert!(paint_state.consume_midi_wake_frame());
    assert!(paint_state.consume_midi_wake_frame());
    assert_eq!(
        paint_state.midi_wake_frames_remaining(),
        DEFAULT_MIDI_WAKE_FRAMES - 2
    );

    let renders_before_keyup_and_tap = view.read_with(vcx, |ws, _| ws.render_count());
    let wakes_before_keyup_and_tap = paint_state.input_wake_schedule_count();
    key_up(vcx, "a");
    key_down(vcx, "w", false);
    key_up(vcx, "w");
    vcx.run_until_parked();

    assert_eq!(
        view.read_with(vcx, |ws, _| ws.render_count()),
        renders_before_keyup_and_tap,
        "Cmd+K KeyUp and note tap must NEVER emit cx.notify() or increment IsorWorkspace::render_count()"
    );
    assert_eq!(
        paint_state.input_wake_schedule_count(),
        wakes_before_keyup_and_tap + 3
    );
    assert_eq!(backend.recorded_live_midi().len(), 4);
    assert!(!backend.mock_telemetry().midi_in_active());
    assert_eq!(
        paint_state.midi_wake_frames_remaining(),
        DEFAULT_MIDI_WAKE_FRAMES
    );

    // Sustain `request_animation_frame()` across the entire `midi_wake_frames` post-release decay window.
    for consumed in 1..=DEFAULT_MIDI_WAKE_FRAMES {
        let midi_paints_before = paint_state.midi_paint_count();
        resize_step += 1;
        drive_paint_frame(vcx, resize_step);
        assert!(paint_state.midi_paint_count() > midi_paints_before);
        assert!(!paint_state.last_midi_active());
        assert!(
            paint_state.last_midi_requested_frame(),
            "wake frame {consumed}/{DEFAULT_MIDI_WAKE_FRAMES} must continue requesting animation frames"
        );
        assert_eq!(
            paint_state.midi_wake_frames_remaining(),
            DEFAULT_MIDI_WAKE_FRAMES - consumed
        );
    }
    assert_eq!(paint_state.midi_wake_frames_remaining(), 0);

    // 3. Once `midi_in_active == false` and `midi_wake_frames_remaining() == 0`,
    //    the very next paint pass requests `0` animation frames (clean idle return).
    let midi_paints_before_idle = paint_state.midi_paint_count();
    resize_step += 1;
    drive_paint_frame(vcx, resize_step);
    assert!(paint_state.midi_paint_count() > midi_paints_before_idle);
    assert!(!paint_state.last_midi_active());
    assert_eq!(paint_state.midi_wake_frames_remaining(), 0);
    assert!(
        !paint_state.last_midi_requested_frame(),
        "MidiInLedElement must return to 0 idle FPS once active MIDI and wake countdown drain"
    );
    assert!(!paint_state.last_clock_requested_frame());
    assert!(!paint_state.last_cpu_requested_frame());

    // 4. Focusing `ChatInput` while holding a `Cmd+K` note while stopped emits `AllNotesOff`
    //    and kicks `midi_wake_frames` (`> 0`).
    key_down(vcx, "e", false);
    vcx.run_until_parked();
    assert!(backend.mock_telemetry().midi_in_active());

    // Drain wake frames to 0 while the note is still held so we isolate the `AllNotesOff` kick on ChatInput focus.
    while paint_state.consume_midi_wake_frame() {}
    assert_eq!(paint_state.midi_wake_frames_remaining(), 0);
    let wakes_before_chat_focus = paint_state.input_wake_schedule_count();

    let chat_input_bounds = vcx
        .debug_bounds("crew-chat-input")
        .unwrap_or_else(|| panic!("missing crew-chat-input"));
    vcx.simulate_click(chat_input_bounds.center(), Modifiers::none());
    key_up(vcx, "e");
    vcx.run_until_parked();

    assert!(vcx.update(|window, app| view.read(app).is_chat_input_focused(window)));
    assert_eq!(
        backend.recorded_live_midi().last().map(|r| r.message),
        Some(LiveMidiMessage::AllNotesOff { channel: None })
    );
    assert!(!backend.mock_telemetry().midi_in_active());
    assert!(paint_state.input_wake_schedule_count() > wakes_before_chat_focus);
    assert!(
        paint_state.midi_wake_frames_remaining() > 0,
        "focusing ChatInput while holding a Cmd+K note must flush AllNotesOff and kick midi_wake_frames (> 0)"
    );
}
