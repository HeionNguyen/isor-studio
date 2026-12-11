use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};

use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext, px, size};
use isor_core::{
    BarBeat, ClipId, PitchClass, RevisionId, SamplePos, Scale, ScaleMode, SectionId, TrackId,
};
use isor_mixer_ui::{
    MIXER_CONSOLE_ROOT_SELECTOR, MIXER_MASTER_CLIP_BADGE_SELECTOR, MIXER_MASTER_STRIP_SELECTOR,
    mixer_clip_badge_selector, mixer_masking_badge_selector, mixer_strip_selector,
};
use isor_protocol::{
    AbSlot, AcousticMetricsReport, AcpHarnessKind, ActionPill, ActionPillId, ActionPillTarget,
    BackendEvent, CompiledMidiClip, CrewChatRequest, CrewRole, CrewRoutingMode, CrewTurnEvent,
    ExportFormat, LoopRange, LowEndMaskingAlert, McpToolId, MockStudioBackend, ProjectCommand,
    ProtocolError, QuickChoiceOption, QuickChoicePrompt, RealtimeTelemetryReader,
    SessionViewSnapshot, SongSection, StereoPeakRms, StudioBackendHandle, TrackKind,
    TrackPeakMetric, TrackSnapshot, TurnId, WavBitDepth, async_channel,
};
use isor_workspace::{
    AB_ACCEPT_BTN_SELECTOR, AB_ACOUSTIC_METRICS_SELECTOR, AB_MASKING_WARNING_BADGE_SELECTOR,
    AB_PEAK_WARNING_BADGE_SELECTOR, AB_REVERT_BTN_SELECTOR, AB_SLOT_A_BTN_SELECTOR,
    AB_SLOT_B_BTN_SELECTOR, AB_UNDO_LOCK_BADGE_SELECTOR, CREW_CANCEL_TURN_BTN_SELECTOR,
    CREW_CHAT_INPUT_SELECTOR, CREW_CHAT_SEND_SELECTOR, CREW_HARNESS_MENU_SELECTOR,
    CREW_HARNESS_SELECTOR, CREW_MENTION_AUTOCOMPLETE_SELECTOR, CREW_ROUTING_BADGE_SELECTOR,
    CREW_STREAM_FEED_SELECTOR, ChatEntry, InspectorTab, IsorWorkspace, STICKY_AB_BAR_SELECTOR,
    ZONE_4_CREW_DOCK_SELECTOR, action_pill_selector, crew_harness_option_selector,
    crew_role_chip_selector, format_diff_acoustic_metrics, format_masking_warning_badge,
    format_peak_warning_badge, mention_autocomplete_item_selector, quick_choice_option_selector,
};

fn build_crew_workspace_snapshot() -> SessionViewSnapshot {
    let mut snap = SessionViewSnapshot::default();
    snap.transport.title = Arc::from("Sieve Groove");
    snap.transport.bpm = 120.0;
    snap.transport.scale = Scale::new(PitchClass::F, ScaleMode::Aeolian, true);
    snap.transport.loop_range = Some(LoopRange::new(1, 5, false).unwrap_or_else(|e| panic!("{e}")));

    let verse = SongSection::new(
        SectionId::new("sec_verse").unwrap_or_else(|e| panic!("{e}")),
        "Verse 1",
        1,
        8,
        "#4ea1ff",
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let chorus = SongSection::new(
        SectionId::new("sec_chorus").unwrap_or_else(|e| panic!("{e}")),
        "Chorus 1",
        9,
        8,
        "#34d399",
    )
    .unwrap_or_else(|e| panic!("{e}"));
    snap.sections = Arc::from([verse, chorus]);

    let drums = TrackSnapshot::new(
        TrackId::new("trk_drums").unwrap_or_else(|e| panic!("{e}")),
        "BoomBap Kit",
        TrackKind::Midi,
    )
    .unwrap_or_else(|e| panic!("{e}"));

    let mut rhodes = TrackSnapshot::new(
        TrackId::new("trk_rhodes").unwrap_or_else(|e| panic!("{e}")),
        "Warm Rhodes",
        TrackKind::Midi,
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let verse_clip = CompiledMidiClip::empty_notes_clip(
        ClipId::new("clip_rhodes_verse").unwrap_or_else(|e| panic!("{e}")),
        "Verse Voicings",
        1,
        8,
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let chorus_clip = CompiledMidiClip::empty_notes_clip(
        ClipId::new("clip_rhodes_chorus").unwrap_or_else(|e| panic!("{e}")),
        "Chorus Lift",
        9,
        8,
    )
    .unwrap_or_else(|e| panic!("{e}"));
    rhodes.clips = Arc::from([Arc::new(verse_clip), Arc::new(chorus_clip)]);

    snap.tracks = Arc::from([Arc::new(drums), Arc::new(rhodes)]);
    snap
}

#[gpui::test]
fn workspace_zone4_action_pill_click_selects_track_clip_moves_loop_seeks_and_switches_to_preview_b(
    cx: &mut TestAppContext,
) {
    let snap = build_crew_workspace_snapshot();
    let backend = Arc::new(MockStudioBackend::new(snap.clone()));

    let (view, vcx): (Entity<IsorWorkspace>, &mut VisualTestContext) =
        cx.add_window_view(|window, cx| {
            IsorWorkspace::from_arc(Arc::clone(&backend), snap, window, cx)
        });
    vcx.run_until_parked();

    let drums_id = TrackId::new("trk_drums").unwrap_or_else(|e| panic!("{e}"));
    let rhodes_id = TrackId::new("trk_rhodes").unwrap_or_else(|e| panic!("{e}"));
    let chorus_clip_id = ClipId::new("clip_rhodes_chorus").unwrap_or_else(|e| panic!("{e}"));
    let lead_id = TrackId::new("trk_lead").unwrap_or_else(|e| panic!("{e}"));
    let lead_clip_id = ClipId::new("clip_lead_hook").unwrap_or_else(|e| panic!("{e}"));

    // Initially first track (`trk_drums`) is selected.
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.selected_track_id().cloned()),
        Some(drums_id)
    );

    // Fork a preview branch, add a new track `trk_lead` + clip `clip_lead_hook` ONLY on PreviewB,
    // then toggle to `OriginalA` before clicking the ActionPill!
    backend
        .send_command(ProjectCommand::BeginPreview {
            summary: "Chorus Rhodes + Synth Lead".to_owned(),
        })
        .unwrap_or_else(|e| panic!("{e}"));
    backend
        .send_command(ProjectCommand::AddTrack {
            track_id: lead_id.clone(),
            name: "Analog Lead".to_owned(),
            kind: TrackKind::Midi,
            register_hint: Some("C4-C6".to_owned()),
        })
        .unwrap_or_else(|e| panic!("{e}"));
    let lead_clip = CompiledMidiClip::empty_notes_clip(lead_clip_id.clone(), "Chorus Hook", 9, 8)
        .unwrap_or_else(|e| panic!("{e}"));
    backend
        .send_command(ProjectCommand::UpsertMidiClip {
            track_id: lead_id.clone(),
            clip: lead_clip,
        })
        .unwrap_or_else(|e| panic!("{e}"));
    backend
        .send_command(ProjectCommand::SetAbSlot(AbSlot::OriginalA))
        .unwrap_or_else(|e| panic!("{e}"));

    let pill_rhodes = ActionPill::new(
        ActionPillId::FIRST,
        Some(TurnId::new(1)),
        CrewRole::Composer,
        McpToolId::ScoreWriteClip,
        "Wrote 8 bars Chorus Rhodes (Bars 9-16)",
        ActionPillTarget::new(
            Some(LoopRange::new(9, 17, false).unwrap_or_else(|e| panic!("{e}"))),
            Some(rhodes_id.clone()),
            Some(chorus_clip_id.clone()),
        )
        .unwrap_or_else(|e| panic!("{e}")),
        Some(RevisionId::new(3)),
    )
    .unwrap_or_else(|e| panic!("{e}"));

    let pill_lead_id = ActionPillId::FIRST.next();
    let pill_lead = ActionPill::new(
        pill_lead_id,
        Some(TurnId::new(1)),
        CrewRole::Composer,
        McpToolId::ScoreWriteClip,
        "Added Chorus Lead Hook (Bars 13-16)",
        ActionPillTarget::new(
            Some(LoopRange::new(13, 17, false).unwrap_or_else(|e| panic!("{e}"))),
            Some(lead_id.clone()),
            Some(lead_clip_id.clone()),
        )
        .unwrap_or_else(|e| panic!("{e}")),
        Some(RevisionId::new(4)),
    )
    .unwrap_or_else(|e| panic!("{e}"));

    assert_eq!(action_pill_selector(pill_rhodes.id), "action-pill-1");
    assert_eq!(action_pill_selector(pill_lead.id), "action-pill-2");

    backend.emit_action_pill(pill_rhodes);
    backend.emit_action_pill(pill_lead);
    vcx.run_until_parked();

    assert_eq!(
        view.read_with(vcx, |ws, _| ws.active_ab_slot()),
        AbSlot::OriginalA
    );

    // 1. Click `action-pill-2` (targeting `trk_lead` + `clip_lead_hook` at Bars 13..17 while currently on `OriginalA`!).
    let pill2_bounds = vcx
        .debug_bounds("action-pill-2")
        .unwrap_or_else(|| panic!("missing action-pill-2"));
    vcx.simulate_click(pill2_bounds.center(), Modifiers::none());
    vcx.run_until_parked();

    // Workspace MUST switch back to `PreviewB`, select `trk_lead` & `clip_lead_hook` (including PianoRollState),
    // enable `LoopRange(13..17, true)`, and seek playhead to Bar 13 Beat 1!
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.active_ab_slot()),
        AbSlot::PreviewB
    );
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.selected_track_id().cloned()),
        Some(lead_id)
    );
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.selected_clip_id().cloned()),
        Some(lead_clip_id.clone())
    );
    assert_eq!(
        view.read_with(vcx, |ws, app| {
            ws.piano_roll_state().read(app).selected_clip_id().cloned()
        }),
        Some(lead_clip_id)
    );
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.chat_feed().active_audition_pill_id()),
        Some(pill_lead_id)
    );
    let expected_loop_13_17 = LoopRange::new(13, 17, true).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.loop_range),
        Some(expected_loop_13_17)
    );

    let expected_seek_13 = view.read_with(vcx, |ws, _| {
        ws.current_tempo_map()
            .bar_beat_to_sample(BarBeat::new(13, 1, 0))
            .unwrap_or(SamplePos::ZERO)
    });
    assert_eq!(
        SamplePos(backend.mock_telemetry().playhead_samples()),
        expected_seek_13
    );

    // 2. Click `action-pill-1` -> jumps to `trk_rhodes` / `clip_rhodes_chorus`, `LoopRange(9..17, true)`, and Bar 9 Beat 1.
    let pill1_bounds = vcx
        .debug_bounds("action-pill-1")
        .unwrap_or_else(|| panic!("missing action-pill-1"));
    vcx.simulate_click(pill1_bounds.center(), Modifiers::none());
    vcx.run_until_parked();

    assert_eq!(
        view.read_with(vcx, |ws, _| ws.selected_track_id().cloned()),
        Some(rhodes_id)
    );
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.selected_clip_id().cloned()),
        Some(chorus_clip_id)
    );
    let expected_loop_9_17 = LoopRange::new(9, 17, true).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.loop_range),
        Some(expected_loop_9_17)
    );
    let expected_seek_9 = view.read_with(vcx, |ws, _| {
        ws.current_tempo_map()
            .bar_beat_to_sample(BarBeat::new(9, 1, 0))
            .unwrap_or(SamplePos::ZERO)
    });
    assert_eq!(
        SamplePos(backend.mock_telemetry().playhead_samples()),
        expected_seek_9
    );
}

#[gpui::test]
fn workspace_zone4_mention_autocomplete_quick_choices_and_diff_peak_warnings(
    cx: &mut TestAppContext,
) {
    let snap = build_crew_workspace_snapshot();
    let backend = Arc::new(MockStudioBackend::new(snap.clone()));

    let (view, vcx): (Entity<IsorWorkspace>, &mut VisualTestContext) =
        cx.add_window_view(|window, cx| {
            IsorWorkspace::from_arc(Arc::clone(&backend), snap, window, cx)
        });
    vcx.run_until_parked();

    assert!(vcx.debug_bounds(STICKY_AB_BAR_SELECTOR).is_none());
    assert!(vcx.debug_bounds(AB_PEAK_WARNING_BADGE_SELECTOR).is_none());

    // 1. Focus chat input (`Cmd+Shift+J`), type `@`, navigate autocomplete to `@sound`, accept with `Tab`, and submit.
    vcx.simulate_keystrokes("cmd-shift-j");
    vcx.run_until_parked();
    assert!(vcx.update(|window, app| view.read(app).is_chat_input_focused(window)));

    vcx.simulate_keystrokes("@");
    vcx.run_until_parked();
    assert!(
        vcx.debug_bounds(CREW_MENTION_AUTOCOMPLETE_SELECTOR)
            .is_some()
    );
    assert!(
        vcx.debug_bounds(mention_autocomplete_item_selector(CrewRole::Sound))
            .is_some()
    );

    vcx.simulate_keystrokes("down down tab");
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.chat_draft().to_owned()),
        "@sound "
    );

    vcx.simulate_keystrokes("l u s h space t a p e space r h o d e s");
    vcx.run_until_parked();
    let send_bounds = vcx
        .debug_bounds(CREW_CHAT_SEND_SELECTOR)
        .unwrap_or_else(|| panic!("missing crew-chat-send"));
    vcx.simulate_click(send_bounds.center(), Modifiers::none());
    vcx.run_until_parked();

    assert_eq!(backend.recorded_chat_turns().len(), 1);
    assert_eq!(
        backend.recorded_chat_turns()[0].1.explicit_target,
        Some(CrewRole::Sound)
    );
    assert_eq!(
        backend.recorded_chat_turns()[0].1.prompt,
        "lush tape rhodes"
    );

    // Also test explicit role routing pill (`crew-role-mixer`) + plain prompt.
    let mixer_role_chip = vcx
        .debug_bounds(crew_role_chip_selector(Some(CrewRole::Mixer)))
        .unwrap_or_else(|| panic!("missing crew-role-mixer"));
    vcx.simulate_click(mixer_role_chip.center(), Modifiers::none());
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.explicit_crew_target()),
        Some(CrewRole::Mixer)
    );

    // Blur chat input (`Escape`) so global preview shortcuts work.
    let input_bounds = vcx
        .debug_bounds(CREW_CHAT_INPUT_SELECTOR)
        .unwrap_or_else(|| panic!("missing crew-chat-input"));
    vcx.simulate_click(input_bounds.center(), Modifiers::none());
    vcx.run_until_parked();
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    assert!(!vcx.update(|window, app| view.read(app).is_chat_input_focused(window)));

    // 2. Backend emits `QuickChoicesReported` -> clicking a Quick-Choice chip dispatches non-blocking `SelectQuickChoice`!
    let opt_clean = QuickChoiceOption::new(
        "clean_sub",
        "Clean Sine Sub",
        Some(Arc::from("Tight low-end")),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let opt_grit = QuickChoiceOption::new(
        "tape_808",
        "Saturated Tape 808",
        Some(Arc::from("Warm upper harmonics")),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        quick_choice_option_selector(&opt_grit),
        "quick-choice-option-tape_808"
    );
    let qc_prompt = QuickChoicePrompt::new(
        Some(TurnId::new(1)),
        CrewRole::Sound,
        "Choose sub-bass character for Chorus 1:",
        vec![opt_clean, opt_grit],
    )
    .unwrap_or_else(|e| panic!("{e}"));
    backend.emit_quick_choices(qc_prompt);
    vcx.run_until_parked();

    let chip_bounds = vcx
        .debug_bounds("quick-choice-option-tape_808")
        .unwrap_or_else(|| panic!("missing quick-choice-option-tape_808"));
    vcx.simulate_click(chip_bounds.center(), Modifiers::none());
    vcx.run_until_parked();

    assert_eq!(
        backend.recorded_chat_turns().len(),
        1,
        "Quick-Choice selection dispatches ProjectCommand::SelectQuickChoice without fabricating an extra chat turn"
    );
    let qc_replies = backend.recorded_quick_choice_replies();
    assert_eq!(qc_replies.len(), 1);
    assert_eq!(qc_replies[0].turn_id, Some(TurnId::new(1)));
    assert_eq!(qc_replies[0].role, CrewRole::Sound);
    assert_eq!(qc_replies[0].option_id.as_ref(), "tape_808");
    assert_eq!(qc_replies[0].option_label.as_ref(), "Saturated Tape 808");
    assert!(view.read_with(vcx, |ws, _| {
        ws.chat_log().iter().any(|entry| {
            matches!(
                entry,
                ChatEntry::QuickChoice {
                    selected_option_id: Some(sel),
                    ..
                } if sel.as_ref() == "tape_808"
            )
        })
    }));

    // 3. Begin preview branch, verify Undo/Redo lock + acoustic metrics + peak warning badge + Cmd+Enter accept.
    backend
        .send_command(ProjectCommand::SetBpm(126.0))
        .unwrap_or_else(|e| panic!("{e}"));
    backend
        .send_command(ProjectCommand::BeginPreview {
            summary: "Hot 808 bus saturation".to_owned(),
        })
        .unwrap_or_else(|e| panic!("{e}"));
    backend
        .send_command(ProjectCommand::SetBpm(128.0))
        .unwrap_or_else(|e| panic!("{e}"));
    backend
        .set_preview_acoustic_metrics(Some(-14.1), Some(-1.0), 0)
        .unwrap_or_else(|e| panic!("{e}"));
    vcx.run_until_parked();

    assert!(vcx.debug_bounds(STICKY_AB_BAR_SELECTOR).is_some());
    assert!(vcx.debug_bounds(AB_UNDO_LOCK_BADGE_SELECTOR).is_some());
    assert!(vcx.debug_bounds(AB_ACOUSTIC_METRICS_SELECTOR).is_some());
    assert!(vcx.debug_bounds(AB_SLOT_A_BTN_SELECTOR).is_some());
    assert!(vcx.debug_bounds(AB_SLOT_B_BTN_SELECTOR).is_some());
    assert!(vcx.debug_bounds(AB_REVERT_BTN_SELECTOR).is_some());
    assert!(vcx.debug_bounds(AB_ACCEPT_BTN_SELECTOR).is_some());
    assert!(vcx.debug_bounds(AB_PEAK_WARNING_BADGE_SELECTOR).is_none());

    // Push hot clipping metrics (+0.9 dBTP, 24 clipped samples) -> mounts `ab-peak-warning-badge`.
    backend
        .set_preview_acoustic_metrics(Some(-9.8), Some(0.9), 24)
        .unwrap_or_else(|e| panic!("{e}"));
    vcx.run_until_parked();
    assert!(vcx.debug_bounds(AB_PEAK_WARNING_BADGE_SELECTOR).is_some());
    assert!(view.read_with(vcx, |ws, _| ws.diff_bar_state().has_peak_warning));

    // `Cmd+Z` is locked while preview is pending; `Cmd+Enter` accepts preview and unlocks 1-step `Cmd+Z` Undo!
    vcx.simulate_keystrokes("cmd-z");
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.bpm),
        128.0
    );

    vcx.simulate_keystrokes("cmd-enter");
    vcx.run_until_parked();
    assert!(!view.read_with(vcx, |ws, _| ws.has_sticky_ab_bar()));
    assert!(view.read_with(vcx, |ws, _| ws.snapshot().can_undo));

    vcx.simulate_keystrokes("cmd-z");
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.bpm),
        126.0
    );
}

#[gpui::test]
fn workspace_slice07_harness_switch_parallel_crew_stream_quick_choice_and_ab_accept_revert(
    cx: &mut TestAppContext,
) {
    let snap = build_crew_workspace_snapshot();
    let backend = Arc::new(MockStudioBackend::new(snap.clone()));

    let (view, vcx): (Entity<IsorWorkspace>, &mut VisualTestContext) =
        cx.add_window_view(|window, cx| {
            IsorWorkspace::from_arc(Arc::clone(&backend), snap, window, cx)
        });
    vcx.run_until_parked();

    // 1. Switch ACP CLI Harness (`AgyAcp` -> `Codex`) via Zone 4 dropdown, and verify backend event sync (`ClaudeCode` -> `Codex`).
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.selected_harness()),
        AcpHarnessKind::AgyAcp
    );
    assert!(!view.read_with(vcx, |ws, _| ws.is_harness_menu_open()));
    assert!(vcx.debug_bounds(CREW_HARNESS_SELECTOR).is_some());
    assert!(vcx.debug_bounds(CREW_STREAM_FEED_SELECTOR).is_some());
    assert!(vcx.debug_bounds(CREW_HARNESS_MENU_SELECTOR).is_none());

    assert_eq!(
        crew_harness_option_selector(AcpHarnessKind::Codex),
        "crew-harness-opt-codex"
    );
    let harness_trigger = vcx
        .debug_bounds(CREW_HARNESS_SELECTOR)
        .unwrap_or_else(|| panic!("missing crew-harness-selector"));
    vcx.simulate_click(harness_trigger.center(), Modifiers::none());
    vcx.run_until_parked();

    assert!(view.read_with(vcx, |ws, _| ws.is_harness_menu_open()));
    assert!(vcx.debug_bounds(CREW_HARNESS_MENU_SELECTOR).is_some());
    let codex_opt = vcx
        .debug_bounds("crew-harness-opt-codex")
        .unwrap_or_else(|| panic!("missing crew-harness-opt-codex"));
    vcx.simulate_click(codex_opt.center(), Modifiers::none());
    vcx.run_until_parked();

    assert!(!view.read_with(vcx, |ws, _| ws.is_harness_menu_open()));
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.selected_harness()),
        AcpHarnessKind::Codex
    );
    assert_eq!(backend.selected_harness(), AcpHarnessKind::Codex);
    assert!(
        backend
            .recorded_commands()
            .contains(&ProjectCommand::SetAcpHarness(AcpHarnessKind::Codex))
    );

    // Backend-pushed `HarnessSelected` also updates workspace state and closes an open menu.
    let harness_trigger = vcx
        .debug_bounds(CREW_HARNESS_SELECTOR)
        .unwrap_or_else(|| panic!("missing crew-harness-selector"));
    vcx.simulate_click(harness_trigger.center(), Modifiers::none());
    vcx.run_until_parked();
    assert!(view.read_with(vcx, |ws, _| ws.is_harness_menu_open()));
    backend.emit_harness_selected(AcpHarnessKind::ClaudeCode);
    vcx.run_until_parked();
    assert!(!view.read_with(vcx, |ws, _| ws.is_harness_menu_open()));
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.selected_harness()),
        AcpHarnessKind::ClaudeCode
    );

    // 2. Submit user prompt and stream a full Parallel Crew turn (`@producer` -> `@composer + @sound` -> `@mixer`)
    //    with a non-blocking Quick-Choice prompt answered mid-turn while typing a follow-up draft.
    vcx.update(|_, app| {
        view.update(app, |ws, cx| {
            let req = CrewChatRequest::new("Build an 8-bar neo-soul chorus with warm bass", None)
                .unwrap_or_else(|e| panic!("{e}"));
            ws.submit_chat_request(req, cx);
        });
    });
    vcx.run_until_parked();
    assert_eq!(backend.recorded_chat_turns().len(), 1);

    let turn_id = TurnId::new(11);
    backend.emit_crew_turn_event(CrewTurnEvent::TurnRouted {
        turn_id,
        mode: CrewRoutingMode::ParallelCrew,
        initial_role: CrewRole::Producer,
        harness: AcpHarnessKind::Codex,
    });
    backend.emit_crew_turn_event(CrewTurnEvent::RoleSpawned {
        turn_id,
        role: CrewRole::Producer,
        reused_warm: true,
    });
    backend.emit_crew_turn_event(CrewTurnEvent::RoleMessageChunk {
        turn_id,
        role: CrewRole::Producer,
        text: Arc::from("Locking Chorus 1 arrangement "),
        is_thought: false,
    });
    backend.emit_crew_turn_event(CrewTurnEvent::RoleMessageChunk {
        turn_id,
        role: CrewRole::Producer,
        text: Arc::from("at 124 BPM..."),
        is_thought: false,
    });
    backend.emit_crew_turn_event(CrewTurnEvent::RoleToolActivity {
        turn_id,
        role: CrewRole::Producer,
        tool_name: Arc::from("session.set_globals"),
        status: Arc::from("completed"),
    });
    vcx.run_until_parked();

    assert_eq!(
        view.read_with(vcx, |ws, _| ws.active_crew_turn_id()),
        Some(turn_id)
    );
    assert!(vcx.debug_bounds(CREW_ROUTING_BADGE_SELECTOR).is_some());
    assert!(vcx.debug_bounds(CREW_CANCEL_TURN_BTN_SELECTOR).is_some());

    // Parallel handoff to `@composer` + `@sound` + mid-turn non-blocking Quick-Choice prompt.
    backend.emit_crew_turn_event(CrewTurnEvent::RoleCompleted {
        turn_id,
        role: CrewRole::Producer,
        summary: Arc::from("Set 124 BPM and added Bass track"),
    });
    backend.emit_crew_turn_event(CrewTurnEvent::HandoffTriggered {
        turn_id,
        from: CrewRole::Producer,
        targets: Arc::from([CrewRole::Composer, CrewRole::Sound]),
        parallel: true,
        hop: 1,
    });
    backend.emit_crew_turn_event(CrewTurnEvent::RoleSpawned {
        turn_id,
        role: CrewRole::Composer,
        reused_warm: false,
    });
    backend.emit_crew_turn_event(CrewTurnEvent::RoleSpawned {
        turn_id,
        role: CrewRole::Sound,
        reused_warm: true,
    });
    backend.emit_crew_turn_event(CrewTurnEvent::RoleMessageChunk {
        turn_id,
        role: CrewRole::Composer,
        text: Arc::from("Writing syncopated F minor bassline."),
        is_thought: false,
    });

    let opt_moog = QuickChoiceOption::new(
        "moog_sub",
        "Moog Ladder Sub",
        Some(Arc::from("Fat 24dB low-pass punch")),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let opt_fm = QuickChoiceOption::new(
        "fm_pluck_bass",
        "FM Electric Bass",
        Some(Arc::from("Crisp woody attack")),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        quick_choice_option_selector(&opt_moog),
        "quick-choice-option-moog_sub"
    );
    let qc_prompt = QuickChoicePrompt::new(
        Some(turn_id),
        CrewRole::Sound,
        "Pick bass synth voicing for Chorus 1:",
        vec![opt_moog, opt_fm],
    )
    .unwrap_or_else(|e| panic!("{e}"));
    backend.emit_crew_turn_event(CrewTurnEvent::QuickChoiceRequested(qc_prompt));
    vcx.run_until_parked();

    // Focus chat input and type an in-progress draft BEFORE clicking the Quick-Choice chip (100% non-blocking).
    let input_bounds = vcx
        .debug_bounds(CREW_CHAT_INPUT_SELECTOR)
        .unwrap_or_else(|| panic!("missing crew-chat-input"));
    vcx.simulate_click(input_bounds.center(), Modifiers::none());
    vcx.run_until_parked();
    vcx.simulate_keystrokes("n e x t");
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.chat_draft().to_owned()),
        "next"
    );

    let moog_chip = vcx
        .debug_bounds("quick-choice-option-moog_sub")
        .unwrap_or_else(|| panic!("missing quick-choice-option-moog_sub"));
    vcx.simulate_click(moog_chip.center(), Modifiers::none());
    vcx.run_until_parked();

    let qc_replies = backend.recorded_quick_choice_replies();
    assert_eq!(qc_replies.len(), 1);
    assert_eq!(qc_replies[0].turn_id, Some(turn_id));
    assert_eq!(qc_replies[0].role, CrewRole::Sound);
    assert_eq!(qc_replies[0].option_id.as_ref(), "moog_sub");
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.chat_draft().to_owned()),
        "next",
        "Clicking Quick-Choice chip must never clobber the user's active chat draft"
    );

    // Clear draft & blur chat input back to workspace so global A/B & Undo shortcuts apply.
    vcx.update(|window, app| {
        view.update(app, |ws, cx| {
            ws.set_chat_draft("", cx);
            ws.focus_workspace(window, cx);
        });
    });
    vcx.run_until_parked();

    // Stage preview mutations on `MockStudioBackend` (`base_state` has committed 121 BPM -> `PreviewB` has 124 BPM + `trk_bass`).
    backend
        .send_command(ProjectCommand::SetBpm(121.0))
        .unwrap_or_else(|e| panic!("{e}"));
    backend
        .send_command(ProjectCommand::BeginPreview {
            summary: "Parallel Crew Chorus 1 + Moog Bass".to_owned(),
        })
        .unwrap_or_else(|e| panic!("{e}"));
    let bass_id = TrackId::new("trk_bass").unwrap_or_else(|e| panic!("{e}"));
    backend
        .send_command(ProjectCommand::AddTrack {
            track_id: bass_id.clone(),
            name: "Moog Sub".to_owned(),
            kind: TrackKind::Midi,
            register_hint: Some("C1-C3".to_owned()),
        })
        .unwrap_or_else(|e| panic!("{e}"));
    backend
        .send_command(ProjectCommand::SetBpm(124.0))
        .unwrap_or_else(|e| panic!("{e}"));

    // Complete `@composer`, `@sound`, handoff to `@mixer`, and finish turn with `has_pending_preview: true`.
    backend.emit_crew_turn_event(CrewTurnEvent::RoleCompleted {
        turn_id,
        role: CrewRole::Composer,
        summary: Arc::from("Wrote 8-bar Chorus bass clip"),
    });
    backend.emit_crew_turn_event(CrewTurnEvent::RoleCompleted {
        turn_id,
        role: CrewRole::Sound,
        summary: Arc::from("Configured Moog Ladder Sub + Tape Saturator"),
    });
    backend.emit_crew_turn_event(CrewTurnEvent::HandoffTriggered {
        turn_id,
        from: CrewRole::Producer,
        targets: Arc::from([CrewRole::Mixer]),
        parallel: false,
        hop: 2,
    });
    backend.emit_crew_turn_event(CrewTurnEvent::RoleSpawned {
        turn_id,
        role: CrewRole::Mixer,
        reused_warm: true,
    });
    backend.emit_crew_turn_event(CrewTurnEvent::RoleCompleted {
        turn_id,
        role: CrewRole::Mixer,
        summary: Arc::from("Balanced bass at -3.5 dB with 35 Hz HPF"),
    });
    backend.emit_crew_turn_event(CrewTurnEvent::TurnFinished {
        turn_id,
        mode: CrewRoutingMode::ParallelCrew,
        completed_roles: Arc::from([
            CrewRole::Producer,
            CrewRole::Composer,
            CrewRole::Sound,
            CrewRole::Mixer,
        ]),
        has_pending_preview: true,
    });
    vcx.run_until_parked();

    assert_eq!(view.read_with(vcx, |ws, _| ws.active_crew_turn_id()), None);
    assert!(view.read_with(vcx, |ws, _| {
        let mut saw_coalesced_producer = false;
        let mut saw_parallel_handoff = false;
        let mut saw_summary = false;
        for entry in ws.chat_log() {
            match entry {
                ChatEntry::CrewTurn {
                    turn_id: tid,
                    role: CrewRole::Producer,
                    completed: true,
                    message,
                    tool_activities,
                    ..
                } if *tid == turn_id => {
                    saw_coalesced_producer = message
                        == "Locking Chorus 1 arrangement at 124 BPM..."
                        && tool_activities.len() == 1;
                }
                ChatEntry::CrewHandoff {
                    turn_id: tid,
                    parallel: true,
                    targets,
                    ..
                } if *tid == turn_id => {
                    saw_parallel_handoff =
                        targets.as_ref() == [CrewRole::Composer, CrewRole::Sound];
                }
                ChatEntry::CrewTurnSummary {
                    turn_id: tid,
                    mode: CrewRoutingMode::ParallelCrew,
                    has_pending_preview: true,
                    ..
                } if *tid == turn_id => {
                    saw_summary = true;
                }
                _ => {}
            }
        }
        saw_coalesced_producer && saw_parallel_handoff && saw_summary
    }));

    // Verify 120Hz lock-free telemetry updates do NOT trigger entity re-render thrashing (`render_count` unchanged).
    let renders_before_telemetry = view.read_with(vcx, |ws, _| ws.render_count());
    backend.mock_telemetry().set_playhead_samples(24_000);
    backend.mock_telemetry().set_master_meter(StereoPeakRms {
        peak_l: 0.42,
        peak_r: 0.40,
        rms_l: 0.21,
        rms_r: 0.20,
    });
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.render_count()),
        renders_before_telemetry,
        "120Hz telemetry atomics must never emit cx.notify() churn on IsorWorkspace"
    );

    // 3. Toggle A/B Diff Bar (`PreviewB` <-> `OriginalA`) while Undo is locked (`can_undo == false`), then click `[Accept]`.
    assert!(view.read_with(vcx, |ws, _| ws.has_sticky_ab_bar()));
    assert!(!view.read_with(vcx, |ws, _| ws.snapshot().can_undo));
    assert!(view.read_with(vcx, |ws, _| ws.diff_bar_state().undo_redo_locked));
    assert_eq!(view.read_with(vcx, |ws, _| ws.snapshot().tracks.len()), 3);

    let slot_a_btn = vcx
        .debug_bounds(AB_SLOT_A_BTN_SELECTOR)
        .unwrap_or_else(|| panic!("missing ab-slot-a-btn"));
    vcx.simulate_click(slot_a_btn.center(), Modifiers::none());
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.active_ab_slot()),
        AbSlot::OriginalA
    );
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.bpm),
        121.0
    );
    assert_eq!(view.read_with(vcx, |ws, _| ws.snapshot().tracks.len()), 2);

    // `Option+Tab` (`alt-tab`) toggles back to `PreviewB`.
    vcx.simulate_keystrokes("alt-tab");
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.active_ab_slot()),
        AbSlot::PreviewB
    );
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.bpm),
        124.0
    );

    // `Cmd+Z` is rejected/locked while preview is pending.
    vcx.simulate_keystrokes("cmd-z");
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.bpm),
        124.0
    );

    // Click `[Accept]` (`AB_ACCEPT_BTN_SELECTOR`) -> commits `PreviewB` (`124.0` BPM, 3 tracks) and unlocks `can_undo`.
    let accept_btn = vcx
        .debug_bounds(AB_ACCEPT_BTN_SELECTOR)
        .unwrap_or_else(|| panic!("missing ab-accept-btn"));
    vcx.simulate_click(accept_btn.center(), Modifiers::none());
    vcx.run_until_parked();

    assert!(!view.read_with(vcx, |ws, _| ws.has_sticky_ab_bar()));
    assert!(!view.read_with(vcx, |ws, _| ws.snapshot().has_pending_preview));
    assert!(view.read_with(vcx, |ws, _| ws.snapshot().can_undo));
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.bpm),
        124.0
    );
    assert!(view.read_with(vcx, |ws, _| {
        ws.snapshot().tracks.iter().any(|t| t.id == bass_id)
    }));

    // 4. Second preview cycle -> click `[Revert]` (`AB_REVERT_BTN_SELECTOR`) -> rolls back 100% to committed `124.0` BPM / 3 tracks!
    let pad_id = TrackId::new("trk_pad").unwrap_or_else(|e| panic!("{e}"));
    backend
        .send_command(ProjectCommand::BeginPreview {
            summary: "Experimental 132 BPM Pad".to_owned(),
        })
        .unwrap_or_else(|e| panic!("{e}"));
    backend
        .send_command(ProjectCommand::SetBpm(132.0))
        .unwrap_or_else(|e| panic!("{e}"));
    backend
        .send_command(ProjectCommand::AddTrack {
            track_id: pad_id.clone(),
            name: "Glass Pad".to_owned(),
            kind: TrackKind::Midi,
            register_hint: None,
        })
        .unwrap_or_else(|e| panic!("{e}"));
    vcx.run_until_parked();

    assert!(view.read_with(vcx, |ws, _| ws.has_sticky_ab_bar()));
    assert!(!view.read_with(vcx, |ws, _| ws.snapshot().can_undo));
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.bpm),
        132.0
    );
    assert_eq!(view.read_with(vcx, |ws, _| ws.snapshot().tracks.len()), 4);

    let revert_btn = vcx
        .debug_bounds(AB_REVERT_BTN_SELECTOR)
        .unwrap_or_else(|| panic!("missing ab-revert-btn"));
    vcx.simulate_click(revert_btn.center(), Modifiers::none());
    vcx.run_until_parked();

    assert!(!view.read_with(vcx, |ws, _| ws.has_sticky_ab_bar()));
    assert!(!view.read_with(vcx, |ws, _| ws.snapshot().has_pending_preview));
    assert!(view.read_with(vcx, |ws, _| ws.snapshot().can_undo));
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.bpm),
        124.0
    );
    assert_eq!(view.read_with(vcx, |ws, _| ws.snapshot().tracks.len()), 3);
    assert!(!view.read_with(vcx, |ws, _| {
        ws.snapshot().tracks.iter().any(|t| t.id == pad_id)
    }));

    // And 1-step `Cmd+Z` Undo now reverts the earlier accepted preview cleanly back to `121.0` BPM / 2 tracks!
    vcx.simulate_keystrokes("cmd-z");
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.bpm),
        121.0
    );
    assert_eq!(view.read_with(vcx, |ws, _| ws.snapshot().tracks.len()), 2);
}

#[derive(Default)]
struct ExportGateState {
    entered_export: bool,
    release_export: bool,
}

#[derive(Clone)]
struct GatedMediaCrewBackend {
    inner: Arc<MockStudioBackend>,
    gate: Arc<(Mutex<ExportGateState>, Condvar)>,
}

impl GatedMediaCrewBackend {
    fn new(inner: Arc<MockStudioBackend>) -> Self {
        Self {
            inner,
            gate: Arc::new((Mutex::new(ExportGateState::default()), Condvar::new())),
        }
    }

    fn wait_until_export_entered(&self) {
        let (lock, cvar) = &*self.gate;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        while !guard.entered_export {
            guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn release_export(&self) {
        let (lock, cvar) = &*self.gate;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.release_export = true;
        cvar.notify_all();
    }
}

impl StudioBackendHandle for GatedMediaCrewBackend {
    fn telemetry(&self) -> Arc<dyn RealtimeTelemetryReader> {
        self.inner.telemetry()
    }

    fn send_command(&self, cmd: ProjectCommand) -> Result<(), ProtocolError> {
        if matches!(cmd, ProjectCommand::ExportMedia(_)) {
            let (lock, cvar) = &*self.gate;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.entered_export = true;
            cvar.notify_all();
            while !guard.release_export {
                guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
        }
        self.inner.send_command(cmd)
    }

    fn submit_chat_turn(&self, req: CrewChatRequest) -> Result<TurnId, ProtocolError> {
        self.inner.submit_chat_turn(req)
    }

    fn subscribe_events(&self) -> async_channel::Receiver<BackendEvent> {
        self.inner.subscribe_events()
    }
}

#[gpui::test]
fn workspace_slice07_cancel_crew_turn_routes_out_of_band_while_media_export_is_blocked(
    cx: &mut TestAppContext,
) {
    let snap = build_crew_workspace_snapshot();
    let mock = Arc::new(MockStudioBackend::new(snap.clone()));
    let gated = GatedMediaCrewBackend::new(Arc::clone(&mock));

    let (view, vcx): (Entity<IsorWorkspace>, &mut VisualTestContext) =
        cx.add_window_view(|window, cx| IsorWorkspace::new(gated.clone(), snap, window, cx));
    vcx.run_until_parked();

    // 1. Start a blocking ExportMedia job on the dedicated `"isor-workspace-media"` OS worker thread.
    vcx.update(|_, app| {
        view.update(app, |ws, cx| {
            ws.set_export_format(
                ExportFormat::MasterWav {
                    bit_depth: WavBitDepth::Pcm24,
                },
                cx,
            );
            ws.set_export_output_path(PathBuf::from("exports/cancel_lane_probe.wav"), cx);
            let _ = ws.start_export(cx);
        });
    });
    gated.wait_until_export_entered();
    assert!(view.read_with(vcx, |ws, _| ws.has_in_flight_media_dispatch()));

    // 2. While media thread is blocked inside `send_command(ExportMedia)`, stream an active Crew turn
    //    and click `[Cancel]` (`CREW_CANCEL_TURN_BTN_SELECTOR`).
    let turn_id = TurnId::new(42);
    mock.emit_crew_turn_event(CrewTurnEvent::TurnRouted {
        turn_id,
        mode: CrewRoutingMode::FastPath,
        initial_role: CrewRole::Producer,
        harness: AcpHarnessKind::AgyAcp,
    });
    mock.emit_crew_turn_event(CrewTurnEvent::RoleSpawned {
        turn_id,
        role: CrewRole::Producer,
        reused_warm: true,
    });
    vcx.run_until_parked();

    assert_eq!(
        view.read_with(vcx, |ws, _| ws.active_crew_turn_id()),
        Some(turn_id)
    );
    let cancel_btn = vcx
        .debug_bounds(CREW_CANCEL_TURN_BTN_SELECTOR)
        .unwrap_or_else(|| panic!("missing crew-cancel-turn-btn"));
    vcx.simulate_click(cancel_btn.center(), Modifiers::none());
    vcx.run_until_parked();

    // `CancelCrewTurn` MUST reach `MockStudioBackend` immediately via the out-of-band cancellation lane!
    assert_eq!(view.read_with(vcx, |ws, _| ws.active_crew_turn_id()), None);
    assert_eq!(mock.cancelled_turn_ids(), vec![Some(turn_id)]);

    // Release the blocked media export worker cleanly before test teardown.
    gated.release_export();
    while view.read_with(vcx, |ws, _| ws.has_in_flight_media_dispatch()) {
        std::thread::yield_now();
    }
    vcx.run_until_parked();
}

#[gpui::test]
fn workspace_zone4_escape_dismisses_mention_autocomplete_before_blurring_chat_and_deduplicates_cancelled_or_dual_events(
    cx: &mut TestAppContext,
) {
    let snap = build_crew_workspace_snapshot();
    let backend = Arc::new(MockStudioBackend::new(snap.clone()));

    let (view, vcx): (Entity<IsorWorkspace>, &mut VisualTestContext) =
        cx.add_window_view(|window, cx| {
            IsorWorkspace::from_arc(Arc::clone(&backend), snap, window, cx)
        });
    vcx.run_until_parked();

    // 1. Focus chat input (`Cmd+Shift+J`) and type `@` to open the `@bot` autocomplete popup.
    vcx.simulate_keystrokes("cmd-shift-j");
    vcx.run_until_parked();
    assert!(vcx.update(|window, app| view.read(app).is_chat_input_focused(window)));

    vcx.simulate_keystrokes("@");
    vcx.run_until_parked();
    assert!(view.read_with(vcx, |ws, _| ws.chat_feed().is_autocomplete_open()));
    assert!(
        vcx.debug_bounds(CREW_MENTION_AUTOCOMPLETE_SELECTOR)
            .is_some()
    );

    // First `Escape` MUST dismiss `@bot` autocomplete while keeping `ChatInput` focused.
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    assert!(!view.read_with(vcx, |ws, _| ws.chat_feed().is_autocomplete_open()));
    assert!(
        vcx.debug_bounds(CREW_MENTION_AUTOCOMPLETE_SELECTOR)
            .is_none()
    );
    assert!(vcx.update(|window, app| view.read(app).is_chat_input_focused(window)));

    // Typing another character (`p` -> `@p`) while still focused reopens autocomplete;
    // pressing `Escape` dismisses it again, and a second `Escape` blurs chat back to workspace.
    vcx.simulate_keystrokes("p");
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.chat_draft().to_owned()),
        "@p"
    );
    assert!(view.read_with(vcx, |ws, _| ws.chat_feed().is_autocomplete_open()));
    assert!(
        vcx.debug_bounds(CREW_MENTION_AUTOCOMPLETE_SELECTOR)
            .is_some()
    );

    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    assert!(!view.read_with(vcx, |ws, _| ws.chat_feed().is_autocomplete_open()));
    assert!(
        vcx.debug_bounds(CREW_MENTION_AUTOCOMPLETE_SELECTOR)
            .is_none()
    );
    assert!(vcx.update(|window, app| view.read(app).is_chat_input_focused(window)));

    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    assert!(!vcx.update(|window, app| view.read(app).is_chat_input_focused(window)));
    assert!(vcx.update(|window, app| view.read(app).workspace_focus_handle().is_focused(window)));

    // 2. Dual-event QuickChoice (`QuickChoicesReported` -> chip click -> mirrored `QuickChoiceRequested`)
    //    must not mount a duplicate unanswered QuickChoice card in `IsorWorkspace`.
    let active_turn = TurnId::new(77);
    let opt_tight =
        QuickChoiceOption::new("tight_room", "Tight Room", None).unwrap_or_else(|e| panic!("{e}"));
    let opt_plate = QuickChoiceOption::new("vintage_plate", "Vintage Plate", None)
        .unwrap_or_else(|e| panic!("{e}"));
    let dual_prompt = QuickChoicePrompt::new(
        Some(active_turn),
        CrewRole::Mixer,
        "Select vocal reverb character:",
        vec![opt_tight, opt_plate],
    )
    .unwrap_or_else(|e| panic!("{e}"));

    backend.emit_quick_choices(dual_prompt.clone());
    vcx.run_until_parked();

    let plate_chip = vcx
        .debug_bounds("quick-choice-option-vintage_plate")
        .unwrap_or_else(|| panic!("missing quick-choice-option-vintage_plate"));
    vcx.simulate_click(plate_chip.center(), Modifiers::none());
    vcx.run_until_parked();

    backend.emit_crew_turn_event(CrewTurnEvent::QuickChoiceRequested(dual_prompt));
    vcx.run_until_parked();

    let qc_card_count = view.read_with(vcx, |ws, _| {
        ws.chat_log()
            .iter()
            .filter(|entry| matches!(entry, ChatEntry::QuickChoice { .. }))
            .count()
    });
    assert_eq!(qc_card_count, 1);

    // 3. Clicking `[Cancel]` followed by backend `TurnFailed` and a buffered `QuickChoiceRequested`
    //    for the cancelled turn keeps a single settled `"Cancelled"` card with zero duplicate error/choice cards.
    let cancelled_turn = TurnId::new(78);
    backend.emit_crew_turn_event(CrewTurnEvent::TurnRouted {
        turn_id: cancelled_turn,
        mode: CrewRoutingMode::FastPath,
        initial_role: CrewRole::Producer,
        harness: AcpHarnessKind::AgyAcp,
    });
    backend.emit_crew_turn_event(CrewTurnEvent::RoleSpawned {
        turn_id: cancelled_turn,
        role: CrewRole::Producer,
        reused_warm: true,
    });
    vcx.run_until_parked();

    let cancel_btn = vcx
        .debug_bounds(CREW_CANCEL_TURN_BTN_SELECTOR)
        .unwrap_or_else(|| panic!("missing crew-cancel-turn-btn"));
    vcx.simulate_click(cancel_btn.center(), Modifiers::none());
    vcx.run_until_parked();

    let stale_opt =
        QuickChoiceOption::new("stale_opt", "Stale Option", None).unwrap_or_else(|e| panic!("{e}"));
    let stale_prompt = QuickChoicePrompt::new(
        Some(cancelled_turn),
        CrewRole::Producer,
        "Stale prompt from cancelled turn:",
        vec![stale_opt],
    )
    .unwrap_or_else(|e| panic!("{e}"));
    backend.emit_crew_turn_event(CrewTurnEvent::QuickChoiceRequested(stale_prompt));
    backend.emit_crew_turn_event(CrewTurnEvent::TurnFailed {
        turn_id: cancelled_turn,
        role: Some(CrewRole::Producer),
        message: Arc::from("turn 78 cancelled"),
    });
    vcx.run_until_parked();

    let cancelled_cards: Vec<(bool, bool, Option<String>)> = view.read_with(vcx, |ws, _| {
        ws.chat_log()
            .iter()
            .filter_map(|entry| match entry {
                ChatEntry::CrewTurn {
                    turn_id,
                    completed,
                    failed,
                    summary,
                    ..
                } if *turn_id == cancelled_turn => {
                    Some((*completed, *failed, summary.as_ref().map(|s| s.to_string())))
                }
                _ => None,
            })
            .collect()
    });
    assert_eq!(
        cancelled_cards,
        vec![(true, false, Some("Cancelled".to_owned()))]
    );
    let total_qc_cards = view.read_with(vcx, |ws, _| {
        ws.chat_log()
            .iter()
            .filter(|entry| matches!(entry, ChatEntry::QuickChoice { .. }))
            .count()
    });
    assert_eq!(total_qc_cards, 1);
}

fn build_acoustic_closed_loop_snapshot() -> SessionViewSnapshot {
    let mut snap = SessionViewSnapshot::default();
    snap.transport.title = Arc::from("Acoustic Closed Loop");
    snap.transport.bpm = 124.0;

    let kick = TrackSnapshot::new(
        TrackId::new("trk_kick").unwrap_or_else(|e| panic!("{e}")),
        "Kick",
        TrackKind::Midi,
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let bass = TrackSnapshot::new(
        TrackId::new("trk_bass").unwrap_or_else(|e| panic!("{e}")),
        "Sub Bass",
        TrackKind::Midi,
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let keys = TrackSnapshot::new(
        TrackId::new("trk_keys").unwrap_or_else(|e| panic!("{e}")),
        "Keys",
        TrackKind::Midi,
    )
    .unwrap_or_else(|e| panic!("{e}"));

    snap.tracks = Arc::from([Arc::new(kick), Arc::new(bass), Arc::new(keys)]);
    snap
}

#[gpui::test]
fn workspace_simultaneous_zone3_mixer_and_zone4_diff_acoustic_badges_clear_on_accept_and_revert(
    cx: &mut TestAppContext,
) {
    let snap = build_acoustic_closed_loop_snapshot();
    let backend = Arc::new(MockStudioBackend::new(snap.clone()));

    let (view, vcx): (Entity<IsorWorkspace>, &mut VisualTestContext) =
        cx.add_window_view(|window, cx| {
            IsorWorkspace::from_arc(Arc::clone(&backend), snap, window, cx)
        });
    vcx.simulate_resize(size(px(1440.0), px(900.0)));
    vcx.run_until_parked();

    // Switch Zone 3 bottom drawer to Tab 3 (`Mixer`) while keeping Zone 4 Crew Dock open.
    let mixer_tab_bounds = vcx
        .debug_bounds("tab-mixer")
        .unwrap_or_else(|| panic!("missing tab-mixer selector"));
    vcx.simulate_click(mixer_tab_bounds.center(), Modifiers::none());
    vcx.run_until_parked();

    assert_eq!(
        view.read_with(vcx, |ws, _| ws.active_inspector_tab()),
        InspectorTab::Mixer
    );
    assert!(view.read_with(vcx, |ws, _| ws.is_bottom_drawer_open()));
    assert!(view.read_with(vcx, |ws, _| ws.is_crew_dock_open()));

    let clip_0 = mixer_clip_badge_selector(0).unwrap_or_else(|| panic!("strip 0 clip selector"));
    let clip_1 = mixer_clip_badge_selector(1).unwrap_or_else(|| panic!("strip 1 clip selector"));
    let clip_2 = mixer_clip_badge_selector(2).unwrap_or_else(|| panic!("strip 2 clip selector"));
    let mask_0 =
        mixer_masking_badge_selector(0).unwrap_or_else(|| panic!("strip 0 masking selector"));
    let mask_1 =
        mixer_masking_badge_selector(1).unwrap_or_else(|| panic!("strip 1 masking selector"));
    let mask_2 =
        mixer_masking_badge_selector(2).unwrap_or_else(|| panic!("strip 2 masking selector"));

    // Baseline clean state: both Zone 3 Mixer and Zone 4 Crew Dock are mounted, with zero acoustic badges.
    assert!(vcx.debug_bounds(MIXER_CONSOLE_ROOT_SELECTOR).is_some());
    assert!(
        vcx.debug_bounds(mixer_strip_selector(0).unwrap_or_else(|| panic!("strip 0")))
            .is_some()
    );
    assert!(
        vcx.debug_bounds(mixer_strip_selector(1).unwrap_or_else(|| panic!("strip 1")))
            .is_some()
    );
    assert!(
        vcx.debug_bounds(mixer_strip_selector(2).unwrap_or_else(|| panic!("strip 2")))
            .is_some()
    );
    assert!(vcx.debug_bounds(MIXER_MASTER_STRIP_SELECTOR).is_some());
    assert!(vcx.debug_bounds(ZONE_4_CREW_DOCK_SELECTOR).is_some());
    assert!(vcx.debug_bounds(STICKY_AB_BAR_SELECTOR).is_none());
    assert!(vcx.debug_bounds(AB_PEAK_WARNING_BADGE_SELECTOR).is_none());
    assert!(
        vcx.debug_bounds(AB_MASKING_WARNING_BADGE_SELECTOR)
            .is_none()
    );
    assert!(vcx.debug_bounds(clip_0).is_none());
    assert!(vcx.debug_bounds(clip_1).is_none());
    assert!(vcx.debug_bounds(clip_2).is_none());
    assert!(vcx.debug_bounds(mask_0).is_none());
    assert!(vcx.debug_bounds(mask_1).is_none());
    assert!(vcx.debug_bounds(mask_2).is_none());
    assert!(vcx.debug_bounds(MIXER_MASTER_CLIP_BADGE_SELECTOR).is_none());

    let kick_id = TrackId::new("trk_kick").unwrap_or_else(|e| panic!("{e}"));
    let bass_id = TrackId::new("trk_bass").unwrap_or_else(|e| panic!("{e}"));
    let keys_id = TrackId::new("trk_keys").unwrap_or_else(|e| panic!("{e}"));

    let base_report = AcousticMetricsReport::new(
        1,
        9,
        -15.5,
        -13.2,
        -1.2,
        0,
        vec![
            TrackPeakMetric::new_detailed(kick_id.clone(), -3.0, -12.0, Some(-2.6), 0)
                .unwrap_or_else(|e| panic!("{e}")),
            TrackPeakMetric::new_detailed(bass_id.clone(), -4.5, -13.0, Some(-4.1), 0)
                .unwrap_or_else(|e| panic!("{e}")),
            TrackPeakMetric::new_detailed(keys_id.clone(), -8.0, -18.0, Some(-7.5), 0)
                .unwrap_or_else(|e| panic!("{e}")),
        ],
        Vec::new(),
    )
    .unwrap_or_else(|e| panic!("{e}"));

    let hot_masked_report = AcousticMetricsReport::new(
        1,
        9,
        -12.3,
        -10.1,
        0.6,
        14,
        vec![
            TrackPeakMetric::new_detailed(kick_id.clone(), 0.4, -9.0, Some(0.6), 14)
                .unwrap_or_else(|e| panic!("{e}")),
            TrackPeakMetric::new_detailed(bass_id.clone(), -4.2, -12.0, Some(-3.8), 0)
                .unwrap_or_else(|e| panic!("{e}")),
            TrackPeakMetric::new_detailed(keys_id.clone(), -8.0, -18.0, Some(-7.5), 0)
                .unwrap_or_else(|e| panic!("{e}")),
        ],
        vec![
            LowEndMaskingAlert::new(
                kick_id.clone(),
                bass_id.clone(),
                (40, 160),
                1,
                9,
                "HPF sub bass or duck 80 Hz against kick",
            )
            .unwrap_or_else(|e| panic!("{e}"))
            .with_spectral_details(Some(80.0), Some(-12.5))
            .unwrap_or_else(|e| panic!("{e}")),
        ],
    )
    .unwrap_or_else(|e| panic!("{e}"));

    let remediated_report = AcousticMetricsReport::new(
        1,
        9,
        -14.1,
        -12.0,
        -1.0,
        0,
        vec![
            TrackPeakMetric::new_detailed(kick_id.clone(), -2.1, -11.0, Some(-1.8), 0)
                .unwrap_or_else(|e| panic!("{e}")),
            TrackPeakMetric::new_detailed(bass_id.clone(), -5.0, -13.5, Some(-4.6), 0)
                .unwrap_or_else(|e| panic!("{e}")),
            TrackPeakMetric::new_detailed(keys_id.clone(), -8.0, -18.0, Some(-7.5), 0)
                .unwrap_or_else(|e| panic!("{e}")),
        ],
        Vec::new(),
    )
    .unwrap_or_else(|e| panic!("{e}"));

    // 1. Begin preview branch and push hot+masked acoustic diff reports.
    backend
        .send_command(ProjectCommand::BeginPreview {
            summary: "@mixer bus drive + low-end lift".to_owned(),
        })
        .unwrap_or_else(|e| panic!("{e}"));
    vcx.run_until_parked();

    let renders_before_acoustic = view.read_with(vcx, |ws, _| ws.render_count());
    backend
        .set_preview_acoustic_reports(&hot_masked_report, Some(&base_report))
        .unwrap_or_else(|e| panic!("{e}"));
    vcx.run_until_parked();

    // Single immutable SessionViewSnapshot drives both Zone 3 and Zone 4 with zero extra cx.notify() churn.
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.render_count()),
        renders_before_acoustic + 1,
        "one acoustic SnapshotUpdated must trigger exactly one IsorWorkspace render for both Zone 3 and Zone 4"
    );

    // Verify Zone 4 Sticky A/B Diff Bar Δ LUFS / Δ dBTP + peak and masking warning badges.
    assert!(vcx.debug_bounds(STICKY_AB_BAR_SELECTOR).is_some());
    assert!(vcx.debug_bounds(AB_ACOUSTIC_METRICS_SELECTOR).is_some());
    assert!(vcx.debug_bounds(AB_PEAK_WARNING_BADGE_SELECTOR).is_some());
    assert!(
        vcx.debug_bounds(AB_MASKING_WARNING_BADGE_SELECTOR)
            .is_some()
    );

    let diff_state = view.read_with(vcx, |ws, _| ws.diff_bar_state());
    assert!(diff_state.visible);
    assert!(diff_state.has_peak_warning);
    assert!(diff_state.has_low_end_masking_warning);
    assert_eq!(diff_state.low_end_masking_count, 1);
    assert_eq!(diff_state.clipping_tracks, vec![kick_id.clone()]);
    assert_eq!(
        diff_state.masking_tracks,
        vec![kick_id.clone(), bass_id.clone()]
    );
    assert!(
        diff_state
            .lufs_delta
            .is_some_and(|delta| (delta - 3.2).abs() < 0.05),
        "expected Δ LUFS ~= +3.2 LU, got {:?}",
        diff_state.lufs_delta
    );
    assert!(
        diff_state
            .true_peak_delta_dbtp
            .is_some_and(|delta| (delta - 1.8).abs() < 0.05),
        "expected Δ dBTP ~= +1.8 dB, got {:?}",
        diff_state.true_peak_delta_dbtp
    );
    assert_eq!(
        format_diff_acoustic_metrics(&diff_state),
        "-12.3 LUFS (+3.2 LU) · Peak 0.6 dBTP (+1.8 dB) · 14 Clips"
    );
    assert_eq!(
        format_peak_warning_badge(&diff_state).as_deref(),
        Some("CLIPPING WARN: +0.6 dBTP · 14 clipped")
    );
    assert_eq!(
        format_masking_warning_badge(&diff_state).as_deref(),
        Some("LOW-END MASKING (40-160Hz): trk_kick <-> trk_bass @ 80Hz")
    );

    // Verify Zone 3 Mixer Console per-strip CLIP/LOW-END badges and Master strip clip badge simultaneously.
    assert!(vcx.debug_bounds(clip_0).is_some());
    assert!(vcx.debug_bounds(mask_0).is_some());
    assert!(vcx.debug_bounds(clip_1).is_none());
    assert!(vcx.debug_bounds(mask_1).is_some());
    assert!(vcx.debug_bounds(clip_2).is_none());
    assert!(vcx.debug_bounds(mask_2).is_none());
    assert!(vcx.debug_bounds(MIXER_MASTER_CLIP_BADGE_SELECTOR).is_some());

    // 120Hz lock-free RT telemetry updates while acoustic badges are visible MUST cause zero cx.notify() churn.
    let renders_before_rt_burst = view.read_with(vcx, |ws, _| ws.render_count());
    for step in 1..=60_u32 {
        let ratio = (step as f32) / 60.0;
        backend.mock_telemetry().set_rt_playing(true);
        backend.mock_telemetry().set_track_meter(
            0,
            StereoPeakRms {
                peak_l: 0.9 * ratio,
                peak_r: 0.85 * ratio,
                rms_l: 0.5 * ratio,
                rms_r: 0.48 * ratio,
            },
        );
        backend.mock_telemetry().set_master_meter(StereoPeakRms {
            peak_l: 0.92 * ratio,
            peak_r: 0.88 * ratio,
            rms_l: 0.55 * ratio,
            rms_r: 0.52 * ratio,
        });
    }
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.render_count()),
        renders_before_rt_burst,
        "RT telemetry updates must never emit cx.notify() while acoustic diff badges are active"
    );

    // 2. Closed-loop remediation report clears all warning badges in-place while preview stays open.
    let renders_before_remediation = view.read_with(vcx, |ws, _| ws.render_count());
    backend
        .set_preview_acoustic_reports(&remediated_report, Some(&base_report))
        .unwrap_or_else(|e| panic!("{e}"));
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.render_count()),
        renders_before_remediation + 1
    );

    let clean_diff = view.read_with(vcx, |ws, _| ws.diff_bar_state());
    assert!(clean_diff.visible);
    assert!(!clean_diff.has_peak_warning);
    assert!(!clean_diff.has_low_end_masking_warning);
    assert_eq!(clean_diff.low_end_masking_count, 0);
    assert!(clean_diff.clipping_tracks.is_empty());
    assert!(clean_diff.masking_tracks.is_empty());
    assert_eq!(
        format_diff_acoustic_metrics(&clean_diff),
        "-14.1 LUFS (+1.4 LU) · Peak -1.0 dBTP (+0.2 dB) · 0 Clips"
    );
    assert_eq!(format_peak_warning_badge(&clean_diff), None);
    assert_eq!(format_masking_warning_badge(&clean_diff), None);
    let remediated_snap = view.read_with(vcx, |ws, _| ws.snapshot().clone());

    // 3. Re-populate hot+masked warnings, then AcceptPreview -> both Zone 3 and Zone 4 clear cleanly.
    backend
        .set_preview_acoustic_reports(&hot_masked_report, Some(&base_report))
        .unwrap_or_else(|e| panic!("{e}"));
    vcx.run_until_parked();
    assert!(view.read_with(vcx, |ws, _| ws.diff_bar_state().has_peak_warning));
    assert!(view.read_with(vcx, |ws, _| {
        ws.diff_bar_state().has_low_end_masking_warning
    }));

    let accept_bounds = vcx
        .debug_bounds(AB_ACCEPT_BTN_SELECTOR)
        .unwrap_or_else(|| panic!("missing ab-accept-btn"));
    vcx.simulate_click(accept_bounds.center(), Modifiers::none());
    vcx.run_until_parked();

    assert!(!view.read_with(vcx, |ws, _| ws.has_sticky_ab_bar()));
    assert!(view.read_with(vcx, |ws, _| ws.snapshot().pending_diff.is_none()));
    let accepted_diff = view.read_with(vcx, |ws, _| ws.diff_bar_state());
    assert!(!accepted_diff.visible);
    assert!(!accepted_diff.has_peak_warning);
    assert!(!accepted_diff.has_low_end_masking_warning);
    assert!(accepted_diff.clipping_tracks.is_empty());
    assert!(accepted_diff.masking_tracks.is_empty());
    let accepted_snap = view.read_with(vcx, |ws, _| ws.snapshot().clone());

    // 4. Begin a second preview branch with hot+masked warnings, then RevertPreview -> both zones clear cleanly.
    backend
        .send_command(ProjectCommand::BeginPreview {
            summary: "@mixer second pass to revert".to_owned(),
        })
        .unwrap_or_else(|e| panic!("{e}"));
    backend
        .set_preview_acoustic_reports(&hot_masked_report, Some(&base_report))
        .unwrap_or_else(|e| panic!("{e}"));
    vcx.run_until_parked();

    assert!(view.read_with(vcx, |ws, _| ws.has_sticky_ab_bar()));
    assert!(view.read_with(vcx, |ws, _| ws.diff_bar_state().has_peak_warning));
    assert!(view.read_with(vcx, |ws, _| {
        ws.diff_bar_state().has_low_end_masking_warning
    }));

    let revert_bounds = vcx
        .debug_bounds(AB_REVERT_BTN_SELECTOR)
        .unwrap_or_else(|| panic!("missing ab-revert-btn"));
    vcx.simulate_click(revert_bounds.center(), Modifiers::none());
    vcx.run_until_parked();

    assert!(!view.read_with(vcx, |ws, _| ws.has_sticky_ab_bar()));
    assert!(view.read_with(vcx, |ws, _| ws.snapshot().pending_diff.is_none()));
    let reverted_diff = view.read_with(vcx, |ws, _| ws.diff_bar_state());
    assert!(!reverted_diff.visible);
    assert!(!reverted_diff.has_peak_warning);
    assert!(!reverted_diff.has_low_end_masking_warning);
    assert!(reverted_diff.clipping_tracks.is_empty());
    assert!(reverted_diff.masking_tracks.is_empty());
    let reverted_snap = view.read_with(vcx, |ws, _| ws.snapshot().clone());

    // 5. Confirm on fresh windows (free of gpui 0.2.2's retained Frame::debug_bounds map) that
    // remediated, post-Accept, and post-Revert snapshots unmount every Zone 3 & Zone 4 warning badge.
    let assert_fresh_workspace_cleared =
        |cx: &mut TestAppContext, snapshot: SessionViewSnapshot, expect_diff_bar: bool| {
            let fresh_backend = Arc::new(MockStudioBackend::new(snapshot.clone()));
            let (_fresh_view, fresh_vcx): (Entity<IsorWorkspace>, &mut VisualTestContext) = cx
                .add_window_view(|window, cx| {
                    IsorWorkspace::from_arc(Arc::clone(&fresh_backend), snapshot, window, cx)
                });
            fresh_vcx.simulate_resize(size(px(1440.0), px(900.0)));
            fresh_vcx.run_until_parked();

            let tab_bounds = fresh_vcx
                .debug_bounds("tab-mixer")
                .unwrap_or_else(|| panic!("missing tab-mixer on fresh window"));
            fresh_vcx.simulate_click(tab_bounds.center(), Modifiers::none());
            fresh_vcx.run_until_parked();

            assert!(
                fresh_vcx
                    .debug_bounds(MIXER_CONSOLE_ROOT_SELECTOR)
                    .is_some()
            );
            assert!(fresh_vcx.debug_bounds(ZONE_4_CREW_DOCK_SELECTOR).is_some());
            assert_eq!(
                fresh_vcx.debug_bounds(STICKY_AB_BAR_SELECTOR).is_some(),
                expect_diff_bar
            );
            assert_eq!(
                fresh_vcx
                    .debug_bounds(AB_ACOUSTIC_METRICS_SELECTOR)
                    .is_some(),
                expect_diff_bar
            );
            assert!(
                fresh_vcx
                    .debug_bounds(AB_PEAK_WARNING_BADGE_SELECTOR)
                    .is_none()
            );
            assert!(
                fresh_vcx
                    .debug_bounds(AB_MASKING_WARNING_BADGE_SELECTOR)
                    .is_none()
            );
            assert!(fresh_vcx.debug_bounds(clip_0).is_none());
            assert!(fresh_vcx.debug_bounds(clip_1).is_none());
            assert!(fresh_vcx.debug_bounds(clip_2).is_none());
            assert!(fresh_vcx.debug_bounds(mask_0).is_none());
            assert!(fresh_vcx.debug_bounds(mask_1).is_none());
            assert!(fresh_vcx.debug_bounds(mask_2).is_none());
            assert!(
                fresh_vcx
                    .debug_bounds(MIXER_MASTER_CLIP_BADGE_SELECTOR)
                    .is_none()
            );
        };

    assert_fresh_workspace_cleared(cx, remediated_snap, true);
    assert_fresh_workspace_cleared(cx, accepted_snap, false);
    assert_fresh_workspace_cleared(cx, reverted_snap, false);
}
