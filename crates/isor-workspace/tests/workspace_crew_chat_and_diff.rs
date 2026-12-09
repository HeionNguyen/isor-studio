use std::sync::Arc;

use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext};
use isor_core::{
    BarBeat, ClipId, PitchClass, RevisionId, SamplePos, Scale, ScaleMode, SectionId, TrackId,
};
use isor_protocol::{
    AbSlot, ActionPill, ActionPillId, ActionPillTarget, CompiledMidiClip, CrewRole, LoopRange,
    McpToolId, MockStudioBackend, ProjectCommand, QuickChoiceOption, QuickChoicePrompt,
    RealtimeTelemetryReader, SessionViewSnapshot, SongSection, StudioBackendHandle, TrackKind,
    TrackSnapshot, TurnId,
};
use isor_workspace::{
    AB_ACCEPT_BTN_SELECTOR, AB_ACOUSTIC_METRICS_SELECTOR, AB_PEAK_WARNING_BADGE_SELECTOR,
    AB_REVERT_BTN_SELECTOR, AB_SLOT_A_BTN_SELECTOR, AB_SLOT_B_BTN_SELECTOR,
    AB_UNDO_LOCK_BADGE_SELECTOR, CREW_CHAT_INPUT_SELECTOR, CREW_CHAT_SEND_SELECTOR,
    CREW_MENTION_AUTOCOMPLETE_SELECTOR, ChatEntry, IsorWorkspace, STICKY_AB_BAR_SELECTOR,
    action_pill_selector, crew_role_chip_selector, mention_autocomplete_item_selector,
    quick_choice_option_selector,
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

    // 2. Backend emits `QuickChoicesReported` -> clicking a Quick-Choice chip submits a reply turn!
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

    assert_eq!(backend.recorded_chat_turns().len(), 2);
    assert_eq!(
        backend.recorded_chat_turns()[1].1.explicit_target,
        Some(CrewRole::Sound)
    );
    assert_eq!(
        backend.recorded_chat_turns()[1].1.prompt,
        "Saturated Tape 808"
    );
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
