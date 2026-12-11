use std::sync::Arc;

use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext};
use isor_chat_ui::{
    CREW_CANCEL_TURN_BTN_SELECTOR, CREW_CHAT_INPUT_SELECTOR, CREW_CHAT_SEND_SELECTOR,
    CREW_HARNESS_MENU_SELECTOR, CREW_HARNESS_SELECTOR, CREW_MENTION_AUTOCOMPLETE_SELECTOR,
    CREW_ROUTING_BADGE_SELECTOR, CREW_STREAM_FEED_SELECTOR, ChatEntry, ChatFeedState,
    CrewChatDockView, QuickChoiceSelection, crew_harness_option_selector, crew_role_domain_hint,
    crew_role_title, format_completed_roles_chain, format_crew_handoff,
    format_routing_pipeline_hint, quick_choice_option_selector,
};
use isor_core::TrackId;
use isor_protocol::{
    AcpHarnessKind, CrewRole, CrewRoutingMode, CrewTurnEvent, MockStudioBackend, ProjectCommand,
    QuickChoiceOption, QuickChoicePrompt, SessionViewSnapshot, TrackKind, TrackSnapshot, TurnId,
};

fn demo_slice07_snapshot() -> SessionViewSnapshot {
    let mut snap = SessionViewSnapshot::default();
    snap.transport.title = Arc::from("Slice 07 Studio Crew");
    snap.transport.bpm = 122.0;

    let drums_id = TrackId::new("trk_drums").unwrap_or_else(|e| panic!("{e}"));
    let keys_id = TrackId::new("trk_keys").unwrap_or_else(|e| panic!("{e}"));
    let drums =
        TrackSnapshot::new(drums_id, "Drums", TrackKind::Midi).unwrap_or_else(|e| panic!("{e}"));
    let keys =
        TrackSnapshot::new(keys_id, "Keys", TrackKind::Midi).unwrap_or_else(|e| panic!("{e}"));
    snap.tracks = Arc::from([Arc::new(drums), Arc::new(keys)]);
    snap
}

#[test]
fn crew_routing_handoff_and_failure_state_machine_invariants() {
    assert_eq!(
        crew_harness_option_selector(AcpHarnessKind::AgyAcp),
        "crew-harness-opt-agy"
    );
    assert_eq!(
        crew_harness_option_selector(AcpHarnessKind::Codex),
        "crew-harness-opt-codex"
    );
    assert_eq!(
        crew_harness_option_selector(AcpHarnessKind::ClaudeCode),
        "crew-harness-opt-claude"
    );

    assert_eq!(crew_role_title(CrewRole::Producer), "Producer");
    assert_eq!(crew_role_title(CrewRole::Sound), "Sound Designer");
    assert!(crew_role_domain_hint(CrewRole::Composer).contains("scores/*.score"));
    assert!(crew_role_domain_hint(CrewRole::Mixer).contains("mixer.toml"));

    assert_eq!(
        format_crew_handoff(
            CrewRole::Producer,
            &[CrewRole::Composer, CrewRole::Sound],
            true
        ),
        "@producer -> @composer + @sound"
    );
    assert_eq!(
        format_crew_handoff(
            CrewRole::Producer,
            &[CrewRole::Composer, CrewRole::Mixer],
            false
        ),
        "@producer -> @composer -> @mixer"
    );
    assert_eq!(
        format_completed_roles_chain(
            CrewRoutingMode::ParallelCrew,
            &[
                CrewRole::Producer,
                CrewRole::Composer,
                CrewRole::Sound,
                CrewRole::Mixer
            ]
        ),
        "@producer -> @composer + @sound -> @mixer"
    );
    assert_eq!(
        format_routing_pipeline_hint(CrewRoutingMode::FastPath, &[]),
        "@producer · 1-Hop Fast-Path"
    );
    assert_eq!(
        format_routing_pipeline_hint(CrewRoutingMode::ParallelCrew, &[]),
        "@producer -> @composer + @sound -> @mixer"
    );
    assert_eq!(
        format_routing_pipeline_hint(CrewRoutingMode::DirectBypass, &[]),
        "Direct @bot 1-Hop"
    );
    assert_eq!(
        format_routing_pipeline_hint(
            CrewRoutingMode::ParallelCrew,
            &[CrewRole::Composer, CrewRole::Sound]
        ),
        "Active: @composer + @sound"
    );

    // QuickChoiceSelection preserves both typed non-blocking reply and chat-request helpers.
    let option = QuickChoiceOption::new("warm_rhodes", "Warm Suitcase Rhodes", None)
        .unwrap_or_else(|e| panic!("{e}"));
    let selection = QuickChoiceSelection {
        card_index: 0,
        role: CrewRole::Sound,
        turn_id: Some(TurnId::new(4)),
        option,
    };
    let reply = selection.to_reply();
    assert_eq!(reply.turn_id, Some(TurnId::new(4)));
    assert_eq!(reply.role, CrewRole::Sound);
    assert_eq!(reply.option_id.as_ref(), "warm_rhodes");
    assert_eq!(reply.option_label.as_ref(), "Warm Suitcase Rhodes");
    let chat_req = selection.to_chat_request();
    assert_eq!(chat_req.explicit_target, Some(CrewRole::Sound));
    assert_eq!(chat_req.prompt, "Warm Suitcase Rhodes");

    // Fast-Path + TurnFailed settlement marks failed role without leaving active_turn_id stuck.
    let mut feed = ChatFeedState::new();
    let tid = TurnId::new(9);
    feed.apply_crew_turn_event(CrewTurnEvent::TurnRouted {
        turn_id: tid,
        mode: CrewRoutingMode::FastPath,
        initial_role: CrewRole::Producer,
        harness: AcpHarnessKind::ClaudeCode,
    });
    assert_eq!(feed.selected_harness(), AcpHarnessKind::ClaudeCode);
    assert_eq!(feed.active_routing_mode(), Some(CrewRoutingMode::FastPath));
    assert_eq!(feed.active_turn_id(), Some(tid));

    feed.apply_crew_turn_event(CrewTurnEvent::TurnFailed {
        turn_id: tid,
        role: Some(CrewRole::Producer),
        message: Arc::from("ACP subprocess exited unexpectedly"),
    });
    assert!(!feed.has_active_turn());
    assert!(feed.active_roles().is_empty());
    assert!(feed.entries().iter().any(|entry| {
        matches!(
            entry,
            ChatEntry::CrewTurn {
                turn_id,
                role: CrewRole::Producer,
                failed: true,
                summary: Some(msg),
                ..
            } if *turn_id == tid && msg.as_ref() == "ACP subprocess exited unexpectedly"
        )
    }));
}

#[gpui::test]
fn harness_dropdown_toggles_dispatches_set_acp_harness_and_syncs_backend_events(
    cx: &mut TestAppContext,
) {
    let snap = demo_slice07_snapshot();
    let backend = Arc::new(MockStudioBackend::new(snap.clone()));

    let (view, vcx): (Entity<CrewChatDockView>, &mut VisualTestContext) =
        cx.add_window_view(|window, cx| {
            CrewChatDockView::from_arc(Arc::clone(&backend), snap, window, cx)
        });
    vcx.run_until_parked();

    assert_eq!(
        view.read_with(vcx, |dock, _| dock.selected_harness()),
        AcpHarnessKind::AgyAcp
    );
    assert!(!view.read_with(vcx, |dock, _| dock.feed().is_harness_menu_open()));
    assert!(vcx.debug_bounds(CREW_HARNESS_SELECTOR).is_some());
    assert!(vcx.debug_bounds(CREW_STREAM_FEED_SELECTOR).is_some());
    assert!(vcx.debug_bounds(CREW_HARNESS_MENU_SELECTOR).is_none());

    // 1. Open harness dropdown menu -> mounts all 3 ACP CLI harness options.
    let trigger = vcx
        .debug_bounds(CREW_HARNESS_SELECTOR)
        .unwrap_or_else(|| panic!("missing crew-harness-selector"));
    vcx.simulate_click(trigger.center(), Modifiers::none());
    vcx.run_until_parked();

    assert!(view.read_with(vcx, |dock, _| dock.feed().is_harness_menu_open()));
    assert!(vcx.debug_bounds(CREW_HARNESS_MENU_SELECTOR).is_some());
    assert!(vcx.debug_bounds("crew-harness-opt-agy").is_some());
    assert!(vcx.debug_bounds("crew-harness-opt-codex").is_some());
    assert!(vcx.debug_bounds("crew-harness-opt-claude").is_some());

    // 2. Click `codex` -> closes menu, updates dock state, and dispatches `ProjectCommand::SetAcpHarness(Codex)`.
    let codex_opt = vcx
        .debug_bounds("crew-harness-opt-codex")
        .unwrap_or_else(|| panic!("missing crew-harness-opt-codex"));
    vcx.simulate_click(codex_opt.center(), Modifiers::none());
    vcx.run_until_parked();

    assert!(!view.read_with(vcx, |dock, _| dock.feed().is_harness_menu_open()));
    assert_eq!(
        view.read_with(vcx, |dock, _| dock.selected_harness()),
        AcpHarnessKind::Codex
    );
    assert_eq!(backend.selected_harness(), AcpHarnessKind::Codex);
    assert!(
        backend
            .recorded_commands()
            .contains(&ProjectCommand::SetAcpHarness(AcpHarnessKind::Codex))
    );

    // 3. Re-open dropdown and broadcast `BackendEvent::HarnessSelected(ClaudeCode)` -> syncs UI and closes menu.
    let trigger = vcx
        .debug_bounds(CREW_HARNESS_SELECTOR)
        .unwrap_or_else(|| panic!("missing crew-harness-selector"));
    vcx.simulate_click(trigger.center(), Modifiers::none());
    vcx.run_until_parked();
    assert!(view.read_with(vcx, |dock, _| dock.feed().is_harness_menu_open()));

    backend.emit_harness_selected(AcpHarnessKind::ClaudeCode);
    vcx.run_until_parked();

    assert!(!view.read_with(vcx, |dock, _| dock.feed().is_harness_menu_open()));
    assert_eq!(
        view.read_with(vcx, |dock, _| dock.selected_harness()),
        AcpHarnessKind::ClaudeCode
    );
}

#[gpui::test]
fn live_streaming_parallel_crew_turn_coalesces_chunks_renders_handoffs_and_routing_badges(
    cx: &mut TestAppContext,
) {
    let snap = demo_slice07_snapshot();
    let backend = Arc::new(MockStudioBackend::new(snap.clone()));

    let (view, vcx): (Entity<CrewChatDockView>, &mut VisualTestContext) =
        cx.add_window_view(|window, cx| {
            CrewChatDockView::from_arc(Arc::clone(&backend), snap, window, cx)
        });
    vcx.run_until_parked();

    assert!(vcx.debug_bounds(CREW_ROUTING_BADGE_SELECTOR).is_none());
    assert!(vcx.debug_bounds(CREW_CANCEL_TURN_BTN_SELECTOR).is_none());

    let turn_id = TurnId::new(7);

    // 1. TurnRouted + RoleSpawned + incremental RoleMessageChunk + RoleToolActivity for `@producer`.
    backend.emit_crew_turn_event(CrewTurnEvent::TurnRouted {
        turn_id,
        mode: CrewRoutingMode::ParallelCrew,
        initial_role: CrewRole::Producer,
        harness: AcpHarnessKind::AgyAcp,
    });
    backend.emit_crew_turn_event(CrewTurnEvent::RoleSpawned {
        turn_id,
        role: CrewRole::Producer,
        reused_warm: false,
    });
    backend.emit_crew_turn_event(CrewTurnEvent::RoleMessageChunk {
        turn_id,
        role: CrewRole::Producer,
        text: Arc::from("Planning 8-bar F Dorian section..."),
        is_thought: true,
    });
    backend.emit_crew_turn_event(CrewTurnEvent::RoleMessageChunk {
        turn_id,
        role: CrewRole::Producer,
        text: Arc::from("Locking "),
        is_thought: false,
    });
    backend.emit_crew_turn_event(CrewTurnEvent::RoleMessageChunk {
        turn_id,
        role: CrewRole::Producer,
        text: Arc::from("122 BPM "),
        is_thought: false,
    });
    backend.emit_crew_turn_event(CrewTurnEvent::RoleMessageChunk {
        turn_id,
        role: CrewRole::Producer,
        text: Arc::from("F Dorian groove."),
        is_thought: false,
    });
    backend.emit_crew_turn_event(CrewTurnEvent::RoleToolActivity {
        turn_id,
        role: CrewRole::Producer,
        tool_name: Arc::from("session.set_globals"),
        status: Arc::from("running"),
    });
    backend.emit_crew_turn_event(CrewTurnEvent::RoleToolActivity {
        turn_id,
        role: CrewRole::Producer,
        tool_name: Arc::from("session.set_globals"),
        status: Arc::from("ok"),
    });
    vcx.run_until_parked();

    assert!(vcx.debug_bounds(CREW_ROUTING_BADGE_SELECTOR).is_some());
    assert!(vcx.debug_bounds(CREW_CANCEL_TURN_BTN_SELECTOR).is_some());

    view.read_with(vcx, |dock, _| {
        let feed = dock.feed();
        assert_eq!(feed.active_turn_id(), Some(turn_id));
        assert_eq!(
            feed.active_routing_mode(),
            Some(CrewRoutingMode::ParallelCrew)
        );
        assert_eq!(feed.active_roles(), &[CrewRole::Producer]);
        assert_eq!(
            feed.entries().len(),
            1,
            "incremental RoleMessageChunk events must coalesce into a single CrewTurn entry"
        );
        match &feed.entries()[0] {
            ChatEntry::CrewTurn {
                role,
                completed,
                failed,
                reused_warm,
                routing_mode,
                message,
                thought,
                tool_activities,
                ..
            } => {
                assert_eq!(*role, CrewRole::Producer);
                assert!(!*completed);
                assert!(!*failed);
                assert_eq!(*reused_warm, Some(false));
                assert_eq!(*routing_mode, Some(CrewRoutingMode::ParallelCrew));
                assert_eq!(message, "Locking 122 BPM F Dorian groove.");
                assert_eq!(thought, "Planning 8-bar F Dorian section...");
                assert_eq!(tool_activities.len(), 1);
                assert_eq!(tool_activities[0].tool_name.as_ref(), "session.set_globals");
                assert_eq!(tool_activities[0].status.as_ref(), "ok");
            }
            other => panic!("expected coalesced CrewTurn entry, got {other:?}"),
        }
    });

    // 2. `@producer` completes and triggers parallel handoff to `@composer + @sound`.
    backend.emit_crew_turn_event(CrewTurnEvent::RoleCompleted {
        turn_id,
        role: CrewRole::Producer,
        summary: Arc::from("Configured 122 BPM F Dorian globals"),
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
        reused_warm: true,
    });
    backend.emit_crew_turn_event(CrewTurnEvent::RoleSpawned {
        turn_id,
        role: CrewRole::Sound,
        reused_warm: false,
    });
    // Interleaved chunks across `@composer` and `@sound`.
    backend.emit_crew_turn_event(CrewTurnEvent::RoleMessageChunk {
        turn_id,
        role: CrewRole::Composer,
        text: Arc::from("Writing "),
        is_thought: false,
    });
    backend.emit_crew_turn_event(CrewTurnEvent::RoleMessageChunk {
        turn_id,
        role: CrewRole::Sound,
        text: Arc::from("Dialing "),
        is_thought: false,
    });
    backend.emit_crew_turn_event(CrewTurnEvent::RoleMessageChunk {
        turn_id,
        role: CrewRole::Composer,
        text: Arc::from("Rhodes voicings."),
        is_thought: false,
    });
    backend.emit_crew_turn_event(CrewTurnEvent::RoleMessageChunk {
        turn_id,
        role: CrewRole::Sound,
        text: Arc::from("chorus tape saturation."),
        is_thought: false,
    });
    vcx.run_until_parked();

    view.read_with(vcx, |dock, _| {
        let feed = dock.feed();
        assert_eq!(
            feed.active_roles(),
            &[CrewRole::Composer, CrewRole::Sound],
            "parallel handoff must track both @composer and @sound active simultaneously"
        );
        // Expected entries so far: Producer CrewTurn, Parallel CrewHandoff, Composer CrewTurn, Sound CrewTurn.
        assert_eq!(feed.entries().len(), 4);
        assert!(matches!(
            &feed.entries()[1],
            ChatEntry::CrewHandoff {
                from: CrewRole::Producer,
                parallel: true,
                hop: 1,
                ..
            }
        ));
    });

    // 3. Complete `@composer` + `@sound`, hand off to `@mixer`, and finish turn with pending Preview B.
    backend.emit_crew_turn_event(CrewTurnEvent::RoleCompleted {
        turn_id,
        role: CrewRole::Composer,
        summary: Arc::from("Compiled 8-bar Rhodes clip"),
    });
    backend.emit_crew_turn_event(CrewTurnEvent::RoleCompleted {
        turn_id,
        role: CrewRole::Sound,
        summary: Arc::from("Configured Keys + TapeSaturator rack"),
    });
    backend.emit_crew_turn_event(CrewTurnEvent::HandoffTriggered {
        turn_id,
        from: CrewRole::Sound,
        targets: Arc::from([CrewRole::Mixer]),
        parallel: false,
        hop: 2,
    });
    backend.emit_crew_turn_event(CrewTurnEvent::RoleSpawned {
        turn_id,
        role: CrewRole::Mixer,
        reused_warm: true,
    });
    backend.emit_crew_turn_event(CrewTurnEvent::RoleMessageChunk {
        turn_id,
        role: CrewRole::Mixer,
        text: Arc::from("Balanced headroom at -14.0 LUFS."),
        is_thought: false,
    });
    backend.emit_crew_turn_event(CrewTurnEvent::RoleCompleted {
        turn_id,
        role: CrewRole::Mixer,
        summary: Arc::from("Balanced stems (-14.0 LUFS, -1.1 dBTP)"),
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

    view.read_with(vcx, |dock, _| {
        let feed = dock.feed();
        assert!(!feed.has_active_turn());
        assert!(feed.active_roles().is_empty());
        assert_eq!(
            feed.active_routing_mode(),
            Some(CrewRoutingMode::ParallelCrew)
        );
        // 4 role CrewTurn cards + 2 CrewHandoff rows + 1 CrewTurnSummary row = 7 entries.
        assert_eq!(feed.entries().len(), 7);
        assert!(matches!(
            feed.entries().last(),
            Some(ChatEntry::CrewTurnSummary {
                turn_id: id,
                mode: CrewRoutingMode::ParallelCrew,
                has_pending_preview: true,
                ..
            }) if *id == turn_id
        ));
    });
}

#[gpui::test]
fn non_blocking_quick_choice_chip_dispatches_select_quick_choice_while_allowing_input_editing(
    cx: &mut TestAppContext,
) {
    let snap = demo_slice07_snapshot();
    let backend = Arc::new(MockStudioBackend::new(snap.clone()));

    let (view, vcx): (Entity<CrewChatDockView>, &mut VisualTestContext) =
        cx.add_window_view(|window, cx| {
            CrewChatDockView::from_arc(Arc::clone(&backend), snap, window, cx)
        });
    vcx.run_until_parked();

    // Focus chat input and begin typing a draft BEFORE QuickChoice arrives.
    let input_bounds = vcx
        .debug_bounds(CREW_CHAT_INPUT_SELECTOR)
        .unwrap_or_else(|| panic!("missing crew-chat-input"));
    vcx.simulate_click(input_bounds.center(), Modifiers::none());
    vcx.run_until_parked();
    vcx.simulate_keystrokes("a d d space");
    vcx.run_until_parked();

    // Emit `CrewTurnEvent::QuickChoiceRequested` during Turn #3.
    let opt_arp = QuickChoiceOption::new(
        "juno_arp",
        "16th Juno Arpeggio",
        Some(Arc::from("Syncopated stereo chorus pluck")),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let opt_pad = QuickChoiceOption::new(
        "glass_pad",
        "Sustained Lush Pad",
        Some(Arc::from("Wide 9th voicings with long tail")),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        quick_choice_option_selector(&opt_arp),
        "quick-choice-option-juno_arp"
    );

    let prompt = QuickChoicePrompt::new(
        Some(TurnId::new(3)),
        CrewRole::Producer,
        "Choose synth texture for Bridge:",
        vec![opt_arp, opt_pad],
    )
    .unwrap_or_else(|e| panic!("{e}"));
    backend.emit_crew_turn_event(CrewTurnEvent::QuickChoiceRequested(prompt));
    vcx.run_until_parked();

    // User continues typing while QuickChoiceCard is pending (100% non-blocking!).
    vcx.simulate_keystrokes("s u b");
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |dock, _| dock.feed().draft().to_owned()),
        "add sub"
    );

    // Click `quick-choice-option-juno_arp` -> dispatches `ProjectCommand::SelectQuickChoice` without clearing draft!
    let chip_bounds = vcx
        .debug_bounds("quick-choice-option-juno_arp")
        .unwrap_or_else(|| panic!("missing quick-choice-option-juno_arp"));
    vcx.simulate_click(chip_bounds.center(), Modifiers::none());
    vcx.run_until_parked();

    let replies = backend.recorded_quick_choice_replies();
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].turn_id, Some(TurnId::new(3)));
    assert_eq!(replies[0].role, CrewRole::Producer);
    assert_eq!(replies[0].option_id.as_ref(), "juno_arp");
    assert_eq!(replies[0].option_label.as_ref(), "16th Juno Arpeggio");

    // In-progress draft is still intact and can be edited & submitted immediately.
    assert_eq!(
        view.read_with(vcx, |dock, _| dock.feed().draft().to_owned()),
        "add sub"
    );
    vcx.simulate_click(input_bounds.center(), Modifiers::none());
    vcx.simulate_keystrokes("space b a s s enter");
    vcx.run_until_parked();

    let chat_turns = backend.recorded_chat_turns();
    assert_eq!(chat_turns.len(), 1);
    assert_eq!(chat_turns[0].1.prompt, "add sub bass");
    assert_eq!(chat_turns[0].1.explicit_target, None);
}

#[gpui::test]
fn mention_autocomplete_escape_enter_direct_bypass_and_non_blocking_cancel_turn(
    cx: &mut TestAppContext,
) {
    let snap = demo_slice07_snapshot();
    let backend = Arc::new(MockStudioBackend::new(snap.clone()));

    let (view, vcx): (Entity<CrewChatDockView>, &mut VisualTestContext) =
        cx.add_window_view(|window, cx| {
            CrewChatDockView::from_arc(Arc::clone(&backend), snap, window, cx)
        });
    vcx.run_until_parked();

    let input_bounds = vcx
        .debug_bounds(CREW_CHAT_INPUT_SELECTOR)
        .unwrap_or_else(|| panic!("missing crew-chat-input"));
    vcx.simulate_click(input_bounds.center(), Modifiers::none());
    vcx.run_until_parked();

    // 1. Type `@`, wrap Up (`@producer` -> `@mixer`), then dismiss via `Escape` without losing draft.
    vcx.simulate_keystrokes("@");
    vcx.run_until_parked();
    assert!(
        vcx.debug_bounds(CREW_MENTION_AUTOCOMPLETE_SELECTOR)
            .is_some()
    );

    vcx.simulate_keystrokes("up");
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |dock, _| dock.feed().selected_autocomplete_role()),
        Some(CrewRole::Mixer)
    );

    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    assert!(!view.read_with(vcx, |dock, _| dock.feed().is_autocomplete_open()));
    assert_eq!(
        view.read_with(vcx, |dock, _| dock.feed().draft().to_owned()),
        "@"
    );

    // 2. Typing `m i` reopens autocomplete filtered to `@mixer`; pressing `Enter` accepts `"@mixer "`.
    vcx.simulate_keystrokes("m i");
    vcx.run_until_parked();
    assert!(view.read_with(vcx, |dock, _| dock.feed().is_autocomplete_open()));
    assert_eq!(
        view.read_with(vcx, |dock, _| dock.feed().mention_candidates()),
        vec![CrewRole::Mixer]
    );

    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |dock, _| dock.feed().draft().to_owned()),
        "@mixer "
    );
    assert!(!view.read_with(vcx, |dock, _| dock.feed().is_autocomplete_open()));

    // 3. Submit Direct 1-Hop prompt to `@mixer`.
    vcx.simulate_keystrokes("t i g h t e n space s u b");
    vcx.run_until_parked();
    let send_bounds = vcx
        .debug_bounds(CREW_CHAT_SEND_SELECTOR)
        .unwrap_or_else(|| panic!("missing crew-chat-send"));
    vcx.simulate_click(send_bounds.center(), Modifiers::none());
    vcx.run_until_parked();

    let turns = backend.recorded_chat_turns();
    assert_eq!(turns.len(), 1);
    let submitted_turn_id = turns[0].0;
    assert_eq!(turns[0].1.explicit_target, Some(CrewRole::Mixer));
    assert_eq!(turns[0].1.prompt, "tighten sub");
    assert_eq!(
        view.read_with(vcx, |dock, _| dock.feed().active_routing_mode()),
        Some(CrewRoutingMode::DirectBypass)
    );

    // 4. Stream Direct 1-Hop turn events -> mounts Cancel button -> click Cancel dispatches `CancelCrewTurn`.
    backend.emit_crew_turn_event(CrewTurnEvent::TurnRouted {
        turn_id: submitted_turn_id,
        mode: CrewRoutingMode::DirectBypass,
        initial_role: CrewRole::Mixer,
        harness: AcpHarnessKind::AgyAcp,
    });
    backend.emit_crew_turn_event(CrewTurnEvent::RoleMessageChunk {
        turn_id: submitted_turn_id,
        role: CrewRole::Mixer,
        text: Arc::from("Analyzing low-end masking..."),
        is_thought: false,
    });
    vcx.run_until_parked();

    assert!(view.read_with(vcx, |dock, _| dock.feed().has_active_turn()));
    assert!(vcx.debug_bounds(CREW_ROUTING_BADGE_SELECTOR).is_some());
    let cancel_bounds = vcx
        .debug_bounds(CREW_CANCEL_TURN_BTN_SELECTOR)
        .unwrap_or_else(|| panic!("missing crew-cancel-turn-btn"));
    vcx.simulate_click(cancel_bounds.center(), Modifiers::none());
    vcx.run_until_parked();

    assert!(!view.read_with(vcx, |dock, _| dock.feed().has_active_turn()));
    assert_eq!(backend.cancelled_turn_ids(), vec![Some(submitted_turn_id)]);

    // Late buffered chunk, TurnFailed, TurnRouted, and QuickChoiceRequested for the cancelled turn
    // must NOT reopen an active streaming card, append duplicate Failed/QuickChoice cards, or mutate harness state.
    let entry_count_after_cancel = view.read_with(vcx, |dock, _| dock.feed().entries().len());
    backend.emit_crew_turn_event(CrewTurnEvent::RoleMessageChunk {
        turn_id: submitted_turn_id,
        role: CrewRole::Mixer,
        text: Arc::from("late trailing chunk"),
        is_thought: false,
    });
    backend.emit_crew_turn_event(CrewTurnEvent::TurnFailed {
        turn_id: submitted_turn_id,
        role: Some(CrewRole::Mixer),
        message: Arc::from("turn cancelled"),
    });
    vcx.run_until_parked();
    assert!(!view.read_with(vcx, |dock, _| dock.feed().has_active_turn()));
    assert_eq!(
        view.read_with(vcx, |dock, _| dock.feed().entries().len()),
        entry_count_after_cancel
    );
    view.read_with(vcx, |dock, _| {
        let crew_turns: Vec<_> = dock
            .feed()
            .entries()
            .iter()
            .filter(|entry| matches!(entry, ChatEntry::CrewTurn { .. }))
            .collect();
        assert_eq!(crew_turns.len(), 1);
        assert!(matches!(
            crew_turns[0],
            ChatEntry::CrewTurn {
                turn_id,
                role: CrewRole::Mixer,
                completed: true,
                failed: false,
                summary: Some(summary),
                ..
            } if *turn_id == submitted_turn_id && summary.as_ref() == "Cancelled"
        ));
    });
}

#[gpui::test]
fn cancelled_turn_settlement_and_dual_quick_choice_deduplication_prevent_duplicate_cards(
    cx: &mut TestAppContext,
) {
    // 1. State-machine invariants:
    // - `TurnRouted` for an already-cancelled turn preserves `selected_harness` and `harness_menu_open`.
    // - Non-cancelled `TurnFailed { role: Some(r), .. }` after `RoleCompleted` updates the existing
    //   `(turn_id, r)` card in place instead of appending a second `CrewTurn` card.
    // - `turn_id: None` QuickChoice deduplicates while unanswered and allows re-prompting once answered.
    let mut state_feed = ChatFeedState::new();
    let cancelled_tid = TurnId::new(41);
    state_feed.set_selected_harness(AcpHarnessKind::Codex);
    state_feed.set_harness_menu_open(true);
    state_feed.record_turn_cancelled(Some(cancelled_tid));
    state_feed.apply_crew_turn_event(CrewTurnEvent::TurnRouted {
        turn_id: cancelled_tid,
        mode: CrewRoutingMode::FastPath,
        initial_role: CrewRole::Producer,
        harness: AcpHarnessKind::ClaudeCode,
    });
    assert_eq!(state_feed.selected_harness(), AcpHarnessKind::Codex);
    assert!(state_feed.is_harness_menu_open());

    let post_complete_fail_tid = TurnId::new(42);
    state_feed.apply_crew_turn_event(CrewTurnEvent::TurnRouted {
        turn_id: post_complete_fail_tid,
        mode: CrewRoutingMode::FastPath,
        initial_role: CrewRole::Producer,
        harness: AcpHarnessKind::AgyAcp,
    });
    state_feed.apply_crew_turn_event(CrewTurnEvent::RoleCompleted {
        turn_id: post_complete_fail_tid,
        role: CrewRole::Producer,
        summary: Arc::from("Drafted globals"),
    });
    state_feed.apply_crew_turn_event(CrewTurnEvent::TurnFailed {
        turn_id: post_complete_fail_tid,
        role: Some(CrewRole::Producer),
        message: Arc::from("Preview staging commit failed"),
    });
    assert_eq!(state_feed.entries().len(), 1);
    assert!(matches!(
        &state_feed.entries()[0],
        ChatEntry::CrewTurn {
            turn_id,
            role: CrewRole::Producer,
            completed: false,
            failed: true,
            summary: Some(summary),
            ..
        } if *turn_id == post_complete_fail_tid && summary.as_ref() == "Preview staging commit failed"
    ));

    let opt_yes =
        QuickChoiceOption::new("allow_once", "Allow Once", None).unwrap_or_else(|e| panic!("{e}"));
    let opt_no = QuickChoiceOption::new("reject", "Reject", None).unwrap_or_else(|e| panic!("{e}"));
    let turnless_prompt = QuickChoicePrompt::new(
        None,
        CrewRole::Producer,
        "Approve external rack scan?",
        vec![opt_yes.clone(), opt_no.clone()],
    )
    .unwrap_or_else(|e| panic!("{e}"));
    state_feed.record_quick_choices(turnless_prompt.clone());
    state_feed.record_quick_choices(turnless_prompt.clone());
    assert_eq!(
        state_feed
            .entries()
            .iter()
            .filter(|e| matches!(e, ChatEntry::QuickChoice { .. }))
            .count(),
        1
    );
    assert!(state_feed.mark_quick_choice_selected(1, "allow_once"));
    state_feed.record_quick_choices(turnless_prompt);
    assert_eq!(
        state_feed
            .entries()
            .iter()
            .filter(|e| matches!(e, ChatEntry::QuickChoice { .. }))
            .count(),
        2
    );

    // 2. Headless GPUI regression:
    // - `QuickChoicesReported` -> user clicks chip -> mirrored `QuickChoiceRequested` does NOT duplicate card.
    // - `cancel_active_turn` followed by `TurnFailed { turn_id, role: Some(initial_role), .. }`,
    //   `TurnFailed { turn_id, role: None, .. }`, and `QuickChoiceRequested` appends ZERO duplicate/stale cards.
    let snap = demo_slice07_snapshot();
    let backend = Arc::new(MockStudioBackend::new(snap.clone()));

    let (view, vcx): (Entity<CrewChatDockView>, &mut VisualTestContext) =
        cx.add_window_view(|window, cx| {
            CrewChatDockView::from_arc(Arc::clone(&backend), snap, window, cx)
        });
    vcx.run_until_parked();

    let active_tid = TurnId::new(50);
    backend.emit_crew_turn_event(CrewTurnEvent::TurnRouted {
        turn_id: active_tid,
        mode: CrewRoutingMode::FastPath,
        initial_role: CrewRole::Producer,
        harness: AcpHarnessKind::AgyAcp,
    });
    vcx.run_until_parked();

    let prompt = QuickChoicePrompt::new(
        Some(active_tid),
        CrewRole::Producer,
        "Apply swing quantization to Bars 1-8?",
        vec![opt_yes, opt_no],
    )
    .unwrap_or_else(|e| panic!("{e}"));

    // First half of dual-event broadcast arrives (`BackendEvent::QuickChoicesReported`).
    backend.emit_quick_choices(prompt.clone());
    vcx.run_until_parked();

    // User clicks chip BEFORE mirrored `CrewTurnEvent::QuickChoiceRequested` is processed.
    let chip_bounds = vcx
        .debug_bounds("quick-choice-option-allow_once")
        .unwrap_or_else(|| panic!("missing quick-choice-option-allow_once"));
    vcx.simulate_click(chip_bounds.center(), Modifiers::none());
    vcx.run_until_parked();

    // Mirrored second event arrives (`CrewTurnEvent::QuickChoiceRequested`).
    backend.emit_crew_turn_event(CrewTurnEvent::QuickChoiceRequested(prompt));
    vcx.run_until_parked();

    view.read_with(vcx, |dock, _| {
        let qc_entries: Vec<_> = dock
            .feed()
            .entries()
            .iter()
            .filter_map(|entry| match entry {
                ChatEntry::QuickChoice {
                    selected_option_id, ..
                } => Some(selected_option_id.as_deref()),
                _ => None,
            })
            .collect();
        assert_eq!(
            qc_entries,
            vec![Some("allow_once")],
            "mirrored QuickChoiceRequested after chip click must not mount a second unanswered QuickChoiceCard"
        );
    });

    // Now cancel the active turn via `CrewChatDockView::cancel_active_turn`, then emit backend
    // cancellation settlement (`TurnFailed`) and a late buffered `QuickChoiceRequested`.
    view.update(vcx, |dock, cx| {
        dock.cancel_active_turn(cx);
    });
    vcx.run_until_parked();

    let count_after_cancel = view.read_with(vcx, |dock, _| dock.feed().entries().len());
    let late_prompt = QuickChoicePrompt::new(
        Some(active_tid),
        CrewRole::Producer,
        "Stale prompt from cancelled turn",
        vec![
            QuickChoiceOption::new("stale_a", "Stale A", None).unwrap_or_else(|e| panic!("{e}")),
            QuickChoiceOption::new("stale_b", "Stale B", None).unwrap_or_else(|e| panic!("{e}")),
        ],
    )
    .unwrap_or_else(|e| panic!("{e}"));
    backend.emit_crew_turn_event(CrewTurnEvent::QuickChoiceRequested(late_prompt.clone()));
    backend.emit_quick_choices(late_prompt);
    backend.emit_crew_turn_event(CrewTurnEvent::TurnFailed {
        turn_id: active_tid,
        role: Some(CrewRole::Producer),
        message: Arc::from("turn 50 cancelled"),
    });
    backend.emit_crew_turn_event(CrewTurnEvent::TurnFailed {
        turn_id: active_tid,
        role: None,
        message: Arc::from("turn 50 cancelled"),
    });
    vcx.run_until_parked();

    view.read_with(vcx, |dock, _| {
        assert!(!dock.feed().has_active_turn());
        assert_eq!(dock.feed().entries().len(), count_after_cancel);
        assert!(matches!(
            &dock.feed().entries()[0],
            ChatEntry::CrewTurn {
                turn_id,
                role: CrewRole::Producer,
                completed: true,
                failed: false,
                summary: Some(summary),
                ..
            } if *turn_id == active_tid && summary.as_ref() == "Cancelled"
        ));
    });
}
