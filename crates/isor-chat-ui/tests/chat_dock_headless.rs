use std::path::PathBuf;
use std::sync::Arc;

use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext};
use isor_chat_ui::{
    AB_ACCEPT_BTN_SELECTOR, AB_ACOUSTIC_METRICS_SELECTOR, AB_MASKING_WARNING_BADGE_SELECTOR,
    AB_PEAK_WARNING_BADGE_SELECTOR, AB_REVERT_BTN_SELECTOR, AB_SLOT_A_BTN_SELECTOR,
    AB_SLOT_B_BTN_SELECTOR, AB_UNDO_LOCK_BADGE_SELECTOR, CREW_CHAT_INPUT_SELECTOR,
    CREW_CHAT_SEND_SELECTOR, CREW_MENTION_AUTOCOMPLETE_SELECTOR, ChatEntry, ChatFeedState,
    ChatUiError, CrewChatDockConfig, CrewChatDockView, DEFAULT_CREW_DOCK_WIDTH_PX,
    STICKY_AB_BAR_SELECTOR, ZONE_4_CREW_DOCK_SELECTOR, action_pill_selector,
    format_action_pill_bar_range, format_action_pill_target, format_diff_acoustic_metrics,
    format_masking_warning_badge, format_peak_warning_badge, match_mention_candidates,
    mention_autocomplete_item_selector, parse_crew_chat_request, quick_choice_card_selector,
    quick_choice_option_selector,
};
use isor_core::{ClipId, RevisionId, SamplePos, TrackId};
use isor_protocol::{
    AbSlot, AcousticMetricsReport, AcpHarnessKind, ActionPill, ActionPillId, ActionPillTarget,
    CatalogIndexStatus, CrewRole, LOW_END_MASKING_MAX_HZ, LOW_END_MASKING_MIN_HZ, LoopRange,
    LowEndMaskingAlert, McpToolId, MockStudioBackend, MusicalDiffBarState, PreviewAcousticUpdate,
    ProjectCommand, QuickChoiceOption, QuickChoicePrompt, SampleAuditionState, SampleCatalogQuery,
    SampleCatalogState, SampleFolderSpec, SampleMatch, SampleSearchResponse, SessionViewSnapshot,
    StudioBackendHandle, TrackKind, TrackPeakMetric, TrackSnapshot, TurnId,
};

fn demo_chat_snapshot() -> SessionViewSnapshot {
    let mut snap = SessionViewSnapshot::default();
    snap.transport.title = Arc::from("Midnight Sieve");
    snap.transport.bpm = 120.0;

    let drums_id = TrackId::new("trk_drums").unwrap_or_else(|e| panic!("{e}"));
    let rhodes_id = TrackId::new("trk_rhodes").unwrap_or_else(|e| panic!("{e}"));
    let drums =
        TrackSnapshot::new(drums_id, "Drums", TrackKind::Midi).unwrap_or_else(|e| panic!("{e}"));
    let rhodes =
        TrackSnapshot::new(rhodes_id, "Rhodes", TrackKind::Midi).unwrap_or_else(|e| panic!("{e}"));
    snap.tracks = Arc::from([Arc::new(drums), Arc::new(rhodes)]);
    snap
}

#[test]
fn chat_feed_state_mention_matching_and_config_invariants() {
    assert_eq!(
        CrewChatDockConfig::default().width_px,
        DEFAULT_CREW_DOCK_WIDTH_PX
    );
    assert!(matches!(
        CrewChatDockConfig::new(120.0),
        Err(ChatUiError::OutOfRange {
            field: "crew_dock.width_px",
            ..
        })
    ));
    assert!(matches!(
        CrewChatDockConfig::new(f32::NAN),
        Err(ChatUiError::NonFinite {
            field: "crew_dock.width_px",
            ..
        })
    ));

    // Mention candidate matching opens on `@` and unfinished `@<prefix>` and closes on space.
    assert_eq!(match_mention_candidates(""), Vec::<CrewRole>::new());
    assert_eq!(match_mention_candidates("warm pad"), Vec::<CrewRole>::new());
    assert_eq!(
        match_mention_candidates("@"),
        vec![
            CrewRole::Producer,
            CrewRole::Composer,
            CrewRole::Sound,
            CrewRole::Mixer,
        ]
    );
    assert_eq!(match_mention_candidates("  @co"), vec![CrewRole::Composer]);
    assert_eq!(match_mention_candidates("@SO"), vec![CrewRole::Sound]);
    assert_eq!(
        match_mention_candidates("@composer "),
        Vec::<CrewRole>::new()
    );
    assert_eq!(
        match_mention_candidates("@composer write 8 bars"),
        Vec::<CrewRole>::new()
    );

    // Feed autocomplete cursor wraps cleanly and accepts highlighted role.
    let mut feed = ChatFeedState::new();
    feed.set_draft("@");
    assert!(feed.is_autocomplete_open());
    assert_eq!(feed.selected_autocomplete_role(), Some(CrewRole::Producer));
    assert_eq!(
        feed.move_autocomplete_selection(1),
        Some(CrewRole::Composer)
    );
    assert_eq!(feed.move_autocomplete_selection(1), Some(CrewRole::Sound));
    assert_eq!(feed.move_autocomplete_selection(-3), Some(CrewRole::Mixer));
    assert_eq!(feed.accept_autocomplete(), Some(CrewRole::Mixer));
    assert_eq!(feed.draft(), "@mixer ");
    assert!(!feed.is_autocomplete_open());

    // Case-insensitive `@Role` parsing and target formatting helpers.
    let parsed = parse_crew_chat_request("  @Mixer  balance kick and sub ", None)
        .unwrap_or_else(|| panic!("expected parsed request"));
    assert_eq!(parsed.explicit_target, Some(CrewRole::Mixer));
    assert_eq!(parsed.prompt, "balance kick and sub");

    let lr = LoopRange::new(9, 17, true).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(format_action_pill_bar_range(lr), "Bars 9-16");
    let single_bar = LoopRange::new(5, 6, true).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(format_action_pill_bar_range(single_bar), "Bar 5");

    let target = ActionPillTarget::new(
        Some(lr),
        Some(TrackId::new("trk_rhodes").unwrap_or_else(|e| panic!("{e}"))),
        Some(ClipId::new("clip_verse").unwrap_or_else(|e| panic!("{e}"))),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        format_action_pill_target(&target).as_deref(),
        Some("Bars 9-16 · Track trk_rhodes · Clip clip_verse")
    );
}

#[gpui::test]
fn mention_autocomplete_popup_supports_keyboard_navigation_and_click_completion(
    cx: &mut TestAppContext,
) {
    let snap = demo_chat_snapshot();
    let backend = Arc::new(MockStudioBackend::new(snap.clone()));

    let (view, vcx): (Entity<CrewChatDockView>, &mut VisualTestContext) =
        cx.add_window_view(|window, cx| {
            CrewChatDockView::from_arc(Arc::clone(&backend), snap, window, cx)
        });
    vcx.run_until_parked();

    assert!(vcx.debug_bounds(ZONE_4_CREW_DOCK_SELECTOR).is_some());
    assert!(vcx.debug_bounds(CREW_CHAT_INPUT_SELECTOR).is_some());
    assert!(vcx.debug_bounds(CREW_CHAT_SEND_SELECTOR).is_some());
    assert!(
        vcx.debug_bounds(CREW_MENTION_AUTOCOMPLETE_SELECTOR)
            .is_none()
    );

    // Focus input and type `@` -> mounts `@bot` autocomplete popup with all 4 roles.
    view.update(vcx, |dock, cx| {
        let handle = dock.input_focus_handle().clone();
        let _ = (handle, cx);
    });
    let input_bounds = vcx
        .debug_bounds(CREW_CHAT_INPUT_SELECTOR)
        .unwrap_or_else(|| panic!("missing crew-chat-input"));
    vcx.simulate_click(input_bounds.center(), Modifiers::none());
    vcx.run_until_parked();

    vcx.simulate_keystrokes("@");
    vcx.run_until_parked();
    assert!(
        vcx.debug_bounds(CREW_MENTION_AUTOCOMPLETE_SELECTOR)
            .is_some()
    );
    assert!(
        vcx.debug_bounds(mention_autocomplete_item_selector(CrewRole::Producer))
            .is_some()
    );
    assert!(
        vcx.debug_bounds(mention_autocomplete_item_selector(CrewRole::Composer))
            .is_some()
    );

    // Navigate Down once (`@producer` -> `@composer`) and press `Tab` -> completes `"@composer "`.
    vcx.simulate_keystrokes("down tab");
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |dock, _| dock.feed().draft().to_owned()),
        "@composer "
    );
    assert!(!view.read_with(vcx, |dock, _| dock.feed().is_autocomplete_open()));

    // Clear draft, type `@s`, and click `"crew-autocomplete-sound"` -> completes `"@sound "`.
    view.update(vcx, |dock, _| {
        let _ = dock;
    });
    for _ in 0..10 {
        vcx.simulate_keystrokes("backspace");
    }
    vcx.simulate_keystrokes("@ s");
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |dock, _| dock.feed().mention_candidates()),
        vec![CrewRole::Sound]
    );
    let sound_item = vcx
        .debug_bounds(mention_autocomplete_item_selector(CrewRole::Sound))
        .unwrap_or_else(|| panic!("missing crew-autocomplete-sound"));
    vcx.simulate_click(sound_item.center(), Modifiers::none());
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |dock, _| dock.feed().draft().to_owned()),
        "@sound "
    );

    // Type prompt body and submit via `Send` button click.
    vcx.simulate_keystrokes("w a r m space p a d");
    vcx.run_until_parked();
    let send_bounds = vcx
        .debug_bounds(CREW_CHAT_SEND_SELECTOR)
        .unwrap_or_else(|| panic!("missing crew-chat-send"));
    vcx.simulate_click(send_bounds.center(), Modifiers::none());
    vcx.run_until_parked();

    let recorded = backend.recorded_chat_turns();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].1.explicit_target, Some(CrewRole::Sound));
    assert_eq!(recorded[0].1.prompt, "warm pad");
}

#[gpui::test]
fn action_pill_and_quick_choice_cards_drive_audition_and_non_blocking_replies(
    cx: &mut TestAppContext,
) {
    let snap = demo_chat_snapshot();
    let backend = Arc::new(MockStudioBackend::new(snap.clone()));

    let (view, vcx): (Entity<CrewChatDockView>, &mut VisualTestContext) =
        cx.add_window_view(|window, cx| {
            CrewChatDockView::from_arc(Arc::clone(&backend), snap, window, cx)
        });
    vcx.run_until_parked();

    // Start preview branch and switch to OriginalA to verify clicking an ActionPill switches back to PreviewB.
    backend
        .send_command(ProjectCommand::BeginPreview {
            summary: "Rhodes Neo-Soul Voicings".to_owned(),
        })
        .unwrap_or_else(|e| panic!("{e}"));
    backend
        .send_command(ProjectCommand::SetAbSlot(AbSlot::OriginalA))
        .unwrap_or_else(|e| panic!("{e}"));

    let rhodes_id = TrackId::new("trk_rhodes").unwrap_or_else(|e| panic!("{e}"));
    let clip_id = ClipId::new("clip_rhodes_v1").unwrap_or_else(|e| panic!("{e}"));
    let target_bars = LoopRange::new(5, 13, false).unwrap_or_else(|e| panic!("{e}"));
    let pill = ActionPill::new(
        ActionPillId::FIRST,
        Some(TurnId::new(1)),
        CrewRole::Composer,
        McpToolId::ScoreWriteClip,
        "Wrote 8 bars Rhodes voicings (Bars 5-12)",
        ActionPillTarget::new(
            Some(target_bars),
            Some(rhodes_id.clone()),
            Some(clip_id.clone()),
        )
        .unwrap_or_else(|e| panic!("{e}")),
        Some(RevisionId::new(2)),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(action_pill_selector(pill.id), "action-pill-1");
    backend.emit_action_pill(pill.clone());

    let opt_tight = QuickChoiceOption::new(
        "tight_pocket",
        "Tight 16th Pocket",
        Some(Arc::from("Subtle 12ms swing with crisp ghost notes")),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let opt_lazy = QuickChoiceOption::new(
        "lazy_dilla",
        "Laid-Back Soul",
        Some(Arc::from("Late snare feel + warm velocity roll")),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        quick_choice_option_selector(&opt_lazy),
        "quick-choice-option-lazy_dilla"
    );
    let prompt = QuickChoicePrompt::new(
        Some(TurnId::new(1)),
        CrewRole::Composer,
        "Which groove pocket fits Verse 1?",
        vec![opt_tight, opt_lazy],
    )
    .unwrap_or_else(|e| panic!("{e}"));
    backend.emit_quick_choices(prompt);
    vcx.run_until_parked();

    assert_eq!(quick_choice_card_selector(1), "quick-choice-card-1");
    let pill_bounds = vcx
        .debug_bounds("action-pill-1")
        .unwrap_or_else(|| panic!("ActionPillCard must render with action-pill-1 selector"));
    vcx.simulate_click(pill_bounds.center(), Modifiers::none());
    vcx.run_until_parked();

    // Verify ActionPill click selected track + clip, switched to PreviewB, enabled LoopRange(5..13), and sought to Bar 5.
    assert_eq!(
        view.read_with(vcx, |dock, _| dock.selected_track_id().cloned()),
        Some(rhodes_id)
    );
    assert_eq!(
        view.read_with(vcx, |dock, _| dock.selected_clip_id().cloned()),
        Some(clip_id)
    );
    assert_eq!(
        view.read_with(vcx, |dock, _| dock.feed().active_audition_pill_id()),
        Some(ActionPillId::FIRST)
    );
    assert_eq!(
        view.read_with(vcx, |dock, _| dock.snapshot().active_ab_slot),
        AbSlot::PreviewB
    );
    let expected_loop = LoopRange::new(5, 13, true).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        view.read_with(vcx, |dock, _| dock.snapshot().transport.loop_range),
        Some(expected_loop)
    );
    // At 120 BPM 4/4 and 48kHz, 1 bar = 2.0s = 96_000 samples -> Bar 5 Beat 1 = 4 * 96_000 = 384_000 samples.
    let commands = backend.recorded_commands();
    assert!(commands.contains(&ProjectCommand::SetAbSlot(AbSlot::PreviewB)));
    assert!(commands.contains(&ProjectCommand::SetLoopRange(Some(expected_loop))));
    assert!(commands.contains(&ProjectCommand::Seek(SamplePos(384_000))));

    // Click the second QuickChoice chip (`quick-choice-option-lazy_dilla`) -> marks selected & dispatches non-blocking `ProjectCommand::SelectQuickChoice`.
    let qc_chip_bounds = vcx
        .debug_bounds("quick-choice-option-lazy_dilla")
        .unwrap_or_else(|| panic!("QuickChoiceCard option chip must be mounted"));
    vcx.simulate_click(qc_chip_bounds.center(), Modifiers::none());
    vcx.run_until_parked();

    let replies = backend.recorded_quick_choice_replies();
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].turn_id, Some(TurnId::new(1)));
    assert_eq!(replies[0].role, CrewRole::Composer);
    assert_eq!(replies[0].option_id.as_ref(), "lazy_dilla");
    assert_eq!(replies[0].option_label.as_ref(), "Laid-Back Soul");
    assert!(
        backend.recorded_chat_turns().is_empty(),
        "Quick-Choice chip click must dispatch SelectQuickChoice without fabricating a separate chat turn"
    );

    let has_selected_chip = view.read_with(vcx, |dock, _| {
        dock.feed().entries().iter().any(|entry| {
            matches!(
                entry,
                ChatEntry::QuickChoice {
                    selected_option_id: Some(sel),
                    ..
                } if sel.as_ref() == "lazy_dilla"
            )
        })
    });
    assert!(has_selected_chip);
}

#[gpui::test]
fn musical_diff_bar_toggles_ab_displays_peak_warning_and_accepts_or_reverts(
    cx: &mut TestAppContext,
) {
    let snap = demo_chat_snapshot();
    let backend = Arc::new(MockStudioBackend::new(snap.clone()));

    let (view, vcx): (Entity<CrewChatDockView>, &mut VisualTestContext) =
        cx.add_window_view(|window, cx| {
            CrewChatDockView::from_arc(Arc::clone(&backend), snap, window, cx)
        });
    vcx.run_until_parked();

    assert!(vcx.debug_bounds(STICKY_AB_BAR_SELECTOR).is_none());
    assert!(vcx.debug_bounds(AB_PEAK_WARNING_BADGE_SELECTOR).is_none());

    // Begin preview with nominal loudness (-13.8 LUFS, -1.2 dBTP, 0 clipped) -> no peak warning badge yet.
    backend
        .send_command(ProjectCommand::BeginPreview {
            summary: "Punchy chorus bus balance".to_owned(),
        })
        .unwrap_or_else(|e| panic!("{e}"));
    backend
        .set_preview_acoustic_metrics(Some(-13.8), Some(-1.2), 0)
        .unwrap_or_else(|e| panic!("{e}"));
    vcx.run_until_parked();

    assert!(vcx.debug_bounds(STICKY_AB_BAR_SELECTOR).is_some());
    assert!(vcx.debug_bounds(AB_UNDO_LOCK_BADGE_SELECTOR).is_some());
    assert!(vcx.debug_bounds(AB_ACOUSTIC_METRICS_SELECTOR).is_some());
    assert!(
        vcx.debug_bounds(AB_PEAK_WARNING_BADGE_SELECTOR).is_none(),
        "Peak warning badge must stay unmounted when true_peak <= 0.0 dBTP and clipped_samples == 0"
    );

    let nominal_state: MusicalDiffBarState = view.read_with(vcx, |dock, _| dock.diff_bar_state());
    assert!(nominal_state.visible);
    assert!(nominal_state.undo_redo_locked);
    assert!(!nominal_state.has_peak_warning);
    assert_eq!(
        format_diff_acoustic_metrics(&nominal_state),
        "-13.8 LUFS · Peak -1.2 dBTP · 0 Clips"
    );
    assert_eq!(format_peak_warning_badge(&nominal_state), None);

    // Update acoustic metrics to clip (+0.7 dBTP, 18 clipped samples) -> mounts `ab-peak-warning-badge`!
    backend
        .set_preview_acoustic_metrics(Some(-9.4), Some(0.7), 18)
        .unwrap_or_else(|e| panic!("{e}"));
    vcx.run_until_parked();

    assert!(
        vcx.debug_bounds(AB_PEAK_WARNING_BADGE_SELECTOR).is_some(),
        "Peak warning badge must mount as soon as true_peak > 0.0 dBTP or clipped_samples > 0"
    );
    let hot_state = view.read_with(vcx, |dock, _| dock.diff_bar_state());
    assert!(hot_state.has_peak_warning);
    assert_eq!(
        format_peak_warning_badge(&hot_state).as_deref(),
        Some("CLIPPING WARN: +0.7 dBTP · 18 clipped")
    );

    // Toggle `A: Original` <-> `B: Preview *` via buttons, then `Revert`, then start another preview and `Accept`.
    let slot_a = vcx
        .debug_bounds(AB_SLOT_A_BTN_SELECTOR)
        .unwrap_or_else(|| panic!("missing ab-slot-a-btn"));
    vcx.simulate_click(slot_a.center(), Modifiers::none());
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |dock, _| dock.snapshot().active_ab_slot),
        AbSlot::OriginalA
    );

    let slot_b = vcx
        .debug_bounds(AB_SLOT_B_BTN_SELECTOR)
        .unwrap_or_else(|| panic!("missing ab-slot-b-btn"));
    vcx.simulate_click(slot_b.center(), Modifiers::none());
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |dock, _| dock.snapshot().active_ab_slot),
        AbSlot::PreviewB
    );

    let revert_btn = vcx
        .debug_bounds(AB_REVERT_BTN_SELECTOR)
        .unwrap_or_else(|| panic!("missing ab-revert-btn"));
    vcx.simulate_click(revert_btn.center(), Modifiers::none());
    vcx.run_until_parked();
    assert!(!view.read_with(vcx, |dock, _| dock.snapshot().has_pending_preview));

    backend
        .send_command(ProjectCommand::BeginPreview {
            summary: "Clean headroom balance".to_owned(),
        })
        .unwrap_or_else(|e| panic!("{e}"));
    vcx.run_until_parked();
    let accept_btn = vcx
        .debug_bounds(AB_ACCEPT_BTN_SELECTOR)
        .unwrap_or_else(|| panic!("missing ab-accept-btn"));
    vcx.simulate_click(accept_btn.center(), Modifiers::none());
    vcx.run_until_parked();
    assert!(!view.read_with(vcx, |dock, _| dock.snapshot().has_pending_preview));
    assert!(view.read_with(vcx, |dock, _| dock.snapshot().can_undo));
}

#[gpui::test]
fn musical_diff_bar_renders_ab_deltas_true_peak_threshold_and_masking_badges_across_lifecycle(
    cx: &mut TestAppContext,
) {
    let snap = demo_chat_snapshot();
    let backend = Arc::new(MockStudioBackend::new(snap.clone()));

    let (view, vcx): (Entity<CrewChatDockView>, &mut VisualTestContext) =
        cx.add_window_view(|window, cx| {
            CrewChatDockView::from_arc(Arc::clone(&backend), snap, window, cx)
        });
    vcx.run_until_parked();

    assert!(vcx.debug_bounds(STICKY_AB_BAR_SELECTOR).is_none());
    assert!(vcx.debug_bounds(AB_PEAK_WARNING_BADGE_SELECTOR).is_none());
    assert!(
        vcx.debug_bounds(AB_MASKING_WARNING_BADGE_SELECTOR)
            .is_none()
    );

    // Begin preview at the exact -0.3 dBTP boundary with baseline A metrics -> A/B delta renders,
    // no peak warning badge (strictly > -0.3 dBTP), no masking badge.
    backend
        .send_command(ProjectCommand::BeginPreview {
            summary: "Balanced chorus mix".to_owned(),
        })
        .unwrap_or_else(|e| panic!("{e}"));
    backend
        .set_preview_acoustic_update(PreviewAcousticUpdate {
            integrated_lufs: Some(-14.1),
            true_peak_dbtp: Some(-0.3),
            clipped_samples: 0,
            base_integrated_lufs: Some(-15.9),
            base_true_peak_dbtp: Some(-1.1),
            low_end_masking_count: 0,
            low_end_masking_summary: None,
            clipping_tracks: Vec::new(),
            masking_tracks: Vec::new(),
        })
        .unwrap_or_else(|e| panic!("{e}"));
    vcx.run_until_parked();

    let clean_bar_bounds = vcx
        .debug_bounds(STICKY_AB_BAR_SELECTOR)
        .unwrap_or_else(|| panic!("missing sticky-ab-bar"));
    assert!(vcx.debug_bounds(AB_ACOUSTIC_METRICS_SELECTOR).is_some());
    assert!(
        vcx.debug_bounds(AB_PEAK_WARNING_BADGE_SELECTOR).is_none(),
        "Peak warning badge must stay unmounted at exact -0.3 dBTP threshold with 0 clips"
    );
    assert!(
        vcx.debug_bounds(AB_MASKING_WARNING_BADGE_SELECTOR)
            .is_none()
    );

    let boundary_state = view.read_with(vcx, |dock, _| dock.diff_bar_state());
    assert!(!boundary_state.has_peak_warning);
    assert!(!boundary_state.has_low_end_masking_warning);
    assert_eq!(
        format_diff_acoustic_metrics(&boundary_state),
        "-14.1 LUFS (+1.8 LU) · Peak -0.3 dBTP (+0.8 dB) · 0 Clips"
    );
    assert_eq!(format_peak_warning_badge(&boundary_state), None);
    assert_eq!(format_masking_warning_badge(&boundary_state), None);

    // Push true peak to -0.2 dBTP (> -0.3 dBTP threshold, 0 clips) -> mounts true-peak warning badge.
    backend
        .set_preview_acoustic_update(PreviewAcousticUpdate {
            integrated_lufs: Some(-14.1),
            true_peak_dbtp: Some(-0.2),
            clipped_samples: 0,
            base_integrated_lufs: Some(-15.9),
            base_true_peak_dbtp: Some(-1.1),
            low_end_masking_count: 0,
            low_end_masking_summary: None,
            clipping_tracks: Vec::new(),
            masking_tracks: Vec::new(),
        })
        .unwrap_or_else(|e| panic!("{e}"));
    vcx.run_until_parked();

    assert!(vcx.debug_bounds(AB_PEAK_WARNING_BADGE_SELECTOR).is_some());
    assert!(
        vcx.debug_bounds(AB_MASKING_WARNING_BADGE_SELECTOR)
            .is_none()
    );
    let peak_only_bar_bounds = vcx
        .debug_bounds(STICKY_AB_BAR_SELECTOR)
        .unwrap_or_else(|| panic!("missing sticky-ab-bar"));
    assert!(
        peak_only_bar_bounds.size.height > clean_bar_bounds.size.height,
        "Mounting peak warning badge must grow diff bar layout height"
    );
    let true_peak_warn_state = view.read_with(vcx, |dock, _| dock.diff_bar_state());
    assert!(true_peak_warn_state.has_peak_warning);
    assert_eq!(
        format_peak_warning_badge(&true_peak_warn_state).as_deref(),
        Some("TRUE-PEAK WARN: -0.2 dBTP (> -0.3 dBTP)")
    );

    // Drive via AcousticMetricsReport A/B pair: clean master peak (-1.1 dBTP) + low-end masking alert.
    let drums_id = TrackId::new("trk_drums").unwrap_or_else(|e| panic!("{e}"));
    let rhodes_id = TrackId::new("trk_rhodes").unwrap_or_else(|e| panic!("{e}"));
    let masking_alert = LowEndMaskingAlert::new(
        drums_id.clone(),
        rhodes_id.clone(),
        (LOW_END_MASKING_MIN_HZ, LOW_END_MASKING_MAX_HZ),
        1,
        8,
        "High-pass Rhodes at 110 Hz",
    )
    .unwrap_or_else(|e| panic!("{e}"))
    .with_spectral_details(Some(82.0), Some(-12.5))
    .unwrap_or_else(|e| panic!("{e}"));

    let base_report =
        AcousticMetricsReport::new(1, 8, -15.9, -13.0, -0.2, 0, Vec::new(), Vec::new())
            .unwrap_or_else(|e| panic!("{e}"));
    let preview_report = AcousticMetricsReport::new(
        1,
        8,
        -14.1,
        -11.5,
        -1.1,
        0,
        vec![
            TrackPeakMetric::new_detailed(drums_id.clone(), -2.0, -10.0, Some(-1.8), 0)
                .unwrap_or_else(|e| panic!("{e}")),
        ],
        vec![masking_alert],
    )
    .unwrap_or_else(|e| panic!("{e}"));

    backend
        .set_preview_acoustic_reports(&preview_report, Some(&base_report))
        .unwrap_or_else(|e| panic!("{e}"));
    vcx.run_until_parked();

    assert!(
        vcx.debug_bounds(AB_MASKING_WARNING_BADGE_SELECTOR)
            .is_some()
    );
    let masking_only_bar_bounds = vcx
        .debug_bounds(STICKY_AB_BAR_SELECTOR)
        .unwrap_or_else(|| panic!("missing sticky-ab-bar"));
    assert!(
        masking_only_bar_bounds.size.height > clean_bar_bounds.size.height,
        "Mounting masking warning badge must grow diff bar layout height"
    );
    let masking_state = view.read_with(vcx, |dock, _| dock.diff_bar_state());
    assert!(!masking_state.has_peak_warning);
    assert!(masking_state.has_low_end_masking_warning);
    assert_eq!(format_peak_warning_badge(&masking_state), None);
    assert_eq!(
        format_diff_acoustic_metrics(&masking_state),
        "-14.1 LUFS (+1.8 LU) · Peak -1.1 dBTP (-0.9 dB) · 0 Clips"
    );
    assert_eq!(
        format_masking_warning_badge(&masking_state).as_deref(),
        Some("LOW-END MASKING (40-160Hz): trk_drums <-> trk_rhodes @ 82Hz")
    );

    // Mount both per-track clipping warning and masking fallback badge simultaneously.
    backend
        .set_preview_acoustic_update(PreviewAcousticUpdate {
            integrated_lufs: Some(-14.1),
            true_peak_dbtp: Some(-1.1),
            clipped_samples: 0,
            base_integrated_lufs: Some(-15.9),
            base_true_peak_dbtp: Some(-0.2),
            low_end_masking_count: 2,
            low_end_masking_summary: None,
            clipping_tracks: vec![drums_id.clone()],
            masking_tracks: vec![drums_id.clone(), rhodes_id.clone()],
        })
        .unwrap_or_else(|e| panic!("{e}"));
    vcx.run_until_parked();

    assert!(vcx.debug_bounds(AB_PEAK_WARNING_BADGE_SELECTOR).is_some());
    assert!(
        vcx.debug_bounds(AB_MASKING_WARNING_BADGE_SELECTOR)
            .is_some()
    );
    let dual_bar_bounds = vcx
        .debug_bounds(STICKY_AB_BAR_SELECTOR)
        .unwrap_or_else(|| panic!("missing sticky-ab-bar"));
    assert!(
        dual_bar_bounds.size.height > peak_only_bar_bounds.size.height,
        "Mounting both peak and masking badges must stack taller than a single warning badge"
    );
    let dual_warn_state = view.read_with(vcx, |dock, _| dock.diff_bar_state());
    assert_eq!(
        format_peak_warning_badge(&dual_warn_state).as_deref(),
        Some("CLIPPING WARN: 1 track(s)")
    );
    assert_eq!(
        format_masking_warning_badge(&dual_warn_state).as_deref(),
        Some("LOW-END MASKING (40-160Hz): 2 pair(s)")
    );

    // Clearing alerts via clean acoustic update unmounts both warning badges while keeping diff bar.
    backend
        .set_preview_acoustic_update(PreviewAcousticUpdate {
            integrated_lufs: Some(-14.0),
            true_peak_dbtp: Some(-1.2),
            clipped_samples: 0,
            base_integrated_lufs: Some(-15.9),
            base_true_peak_dbtp: Some(-0.2),
            low_end_masking_count: 0,
            low_end_masking_summary: None,
            clipping_tracks: Vec::new(),
            masking_tracks: Vec::new(),
        })
        .unwrap_or_else(|e| panic!("{e}"));
    vcx.run_until_parked();

    let remediated_bar_bounds = vcx
        .debug_bounds(STICKY_AB_BAR_SELECTOR)
        .unwrap_or_else(|| panic!("missing sticky-ab-bar"));
    assert_eq!(
        remediated_bar_bounds.size.height, clean_bar_bounds.size.height,
        "Clearing peak & masking alerts must shrink diff bar height back to baseline (badges unmounted)"
    );
    let remediated_state = view.read_with(vcx, |dock, _| dock.diff_bar_state());
    assert!(remediated_state.visible);
    assert!(!remediated_state.has_peak_warning);
    assert!(!remediated_state.has_low_end_masking_warning);
    assert_eq!(format_peak_warning_badge(&remediated_state), None);
    assert_eq!(format_masking_warning_badge(&remediated_state), None);

    // Re-mount both warnings and verify Revert clears bar and badges cleanly.
    backend
        .set_preview_acoustic_update(PreviewAcousticUpdate {
            integrated_lufs: Some(-12.5),
            true_peak_dbtp: Some(-0.1),
            clipped_samples: 0,
            base_integrated_lufs: Some(-15.9),
            base_true_peak_dbtp: Some(-0.2),
            low_end_masking_count: 1,
            low_end_masking_summary: Some(Arc::from("trk_drums <-> trk_rhodes @ 75Hz")),
            clipping_tracks: vec![drums_id.clone()],
            masking_tracks: vec![drums_id.clone(), rhodes_id.clone()],
        })
        .unwrap_or_else(|e| panic!("{e}"));
    vcx.run_until_parked();
    assert!(vcx.debug_bounds(AB_PEAK_WARNING_BADGE_SELECTOR).is_some());
    assert!(
        vcx.debug_bounds(AB_MASKING_WARNING_BADGE_SELECTOR)
            .is_some()
    );

    let revert_btn = vcx
        .debug_bounds(AB_REVERT_BTN_SELECTOR)
        .unwrap_or_else(|| panic!("missing ab-revert-btn"));
    vcx.simulate_click(revert_btn.center(), Modifiers::none());
    vcx.run_until_parked();

    let reverted_state = view.read_with(vcx, |dock, _| dock.diff_bar_state());
    assert!(!reverted_state.visible);
    assert!(!reverted_state.has_peak_warning);
    assert!(!reverted_state.has_low_end_masking_warning);
    assert_eq!(reverted_state.lufs_delta, None);
    assert_eq!(reverted_state.true_peak_delta_dbtp, None);
    assert!(reverted_state.clipping_tracks.is_empty());
    assert!(reverted_state.masking_tracks.is_empty());
    assert_eq!(format_peak_warning_badge(&reverted_state), None);
    assert_eq!(format_masking_warning_badge(&reverted_state), None);
    let reverted_snap = view.read_with(vcx, |dock, _| dock.snapshot().clone());

    // Start a second preview, mount warnings, and verify Accept clears bar and badges cleanly.
    backend
        .send_command(ProjectCommand::BeginPreview {
            summary: "Final remediated balance".to_owned(),
        })
        .unwrap_or_else(|e| panic!("{e}"));
    backend
        .set_preview_acoustic_update(PreviewAcousticUpdate {
            integrated_lufs: Some(-13.5),
            true_peak_dbtp: Some(-0.1),
            clipped_samples: 0,
            base_integrated_lufs: Some(-15.9),
            base_true_peak_dbtp: Some(-0.2),
            low_end_masking_count: 1,
            low_end_masking_summary: Some(Arc::from("trk_drums <-> trk_rhodes @ 90Hz")),
            clipping_tracks: vec![drums_id.clone()],
            masking_tracks: vec![drums_id, rhodes_id],
        })
        .unwrap_or_else(|e| panic!("{e}"));
    vcx.run_until_parked();
    assert!(vcx.debug_bounds(AB_PEAK_WARNING_BADGE_SELECTOR).is_some());
    assert!(
        vcx.debug_bounds(AB_MASKING_WARNING_BADGE_SELECTOR)
            .is_some()
    );

    let accept_btn = vcx
        .debug_bounds(AB_ACCEPT_BTN_SELECTOR)
        .unwrap_or_else(|| panic!("missing ab-accept-btn"));
    vcx.simulate_click(accept_btn.center(), Modifiers::none());
    vcx.run_until_parked();

    let accepted_state = view.read_with(vcx, |dock, _| dock.diff_bar_state());
    assert!(!accepted_state.visible);
    assert!(!accepted_state.has_peak_warning);
    assert!(!accepted_state.has_low_end_masking_warning);
    assert_eq!(accepted_state.lufs_delta, None);
    assert_eq!(accepted_state.true_peak_delta_dbtp, None);
    assert!(accepted_state.clipping_tracks.is_empty());
    assert!(accepted_state.masking_tracks.is_empty());
    assert_eq!(format_peak_warning_badge(&accepted_state), None);
    assert_eq!(format_masking_warning_badge(&accepted_state), None);
    assert!(view.read_with(vcx, |dock, _| dock.snapshot().can_undo));
    let accepted_snap = view.read_with(vcx, |dock, _| dock.snapshot().clone());

    // Confirm on fresh windows (free of gpui 0.2.2's retained Frame::debug_bounds map) that
    // post-Revert and post-Accept snapshots mount neither the diff bar nor either warning badge.
    let (_revert_view, revert_vcx): (Entity<CrewChatDockView>, &mut VisualTestContext) = cx
        .add_window_view(|window, cx| {
            CrewChatDockView::from_arc(Arc::clone(&backend), reverted_snap, window, cx)
        });
    revert_vcx.run_until_parked();
    assert!(revert_vcx.debug_bounds(STICKY_AB_BAR_SELECTOR).is_none());
    assert!(
        revert_vcx
            .debug_bounds(AB_PEAK_WARNING_BADGE_SELECTOR)
            .is_none()
    );
    assert!(
        revert_vcx
            .debug_bounds(AB_MASKING_WARNING_BADGE_SELECTOR)
            .is_none()
    );

    let (_accept_view, accept_vcx): (Entity<CrewChatDockView>, &mut VisualTestContext) = cx
        .add_window_view(|window, cx| {
            CrewChatDockView::from_arc(Arc::clone(&backend), accepted_snap, window, cx)
        });
    accept_vcx.run_until_parked();
    assert!(accept_vcx.debug_bounds(STICKY_AB_BAR_SELECTOR).is_none());
    assert!(
        accept_vcx
            .debug_bounds(AB_PEAK_WARNING_BADGE_SELECTOR)
            .is_none()
    );
    assert!(
        accept_vcx
            .debug_bounds(AB_MASKING_WARNING_BADGE_SELECTOR)
            .is_none()
    );
}

#[gpui::test]
fn chat_dock_handles_extended_backend_events_cleanly(cx: &mut TestAppContext) {
    let initial_snap = demo_chat_snapshot();
    let backend = Arc::new(MockStudioBackend::new(initial_snap.clone()));

    let (view, vcx): (Entity<CrewChatDockView>, &mut VisualTestContext) =
        cx.add_window_view(|window, cx| {
            CrewChatDockView::from_arc(Arc::clone(&backend), initial_snap, window, cx)
        });
    vcx.run_until_parked();

    let baseline_revision = view.read_with(vcx, |dock, _| dock.snapshot().revision_id);
    let baseline_entries = view.read_with(vcx, |dock, _| dock.feed().entries().len());
    let baseline_harness = view.read_with(vcx, |dock, _| dock.selected_harness());

    let folder = SampleFolderSpec::new(
        "fld_drums",
        PathBuf::from("/samples/drums"),
        true,
        12,
        Some(1_700_000_000_000),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let status =
        CatalogIndexStatus::new(false, None, 12, 12, 12, 0, None).unwrap_or_else(|e| panic!("{e}"));
    let catalog_state =
        SampleCatalogState::new(vec![folder], status).unwrap_or_else(|e| panic!("{e}"));

    let sample = SampleMatch::new(
        "smp_kick_01",
        "Warm 909 Kick",
        "/samples/drums/warm_909_kick.wav",
        Some("kick".to_string()),
        Some(124.0),
        Some("C".to_string()),
        0.95,
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let search_response =
        SampleSearchResponse::new(SampleCatalogQuery::default(), vec![sample], 142)
            .unwrap_or_else(|e| panic!("{e}"));

    let playing_audition = SampleAuditionState::playing(
        Some("smp_kick_01".to_string()),
        PathBuf::from("/samples/drums/warm_909_kick.wav"),
        Some(Arc::from("Warm 909 Kick")),
        -3.0,
    )
    .unwrap_or_else(|e| panic!("{e}"));

    backend.emit_sample_catalog_updated(catalog_state);
    backend.emit_sample_search_results(search_response);
    backend.emit_sample_audition_state(playing_audition);
    backend.emit_sample_audition_state(SampleAuditionState::stopped());
    vcx.run_until_parked();

    assert_eq!(
        view.read_with(vcx, |dock, _| dock.snapshot().revision_id),
        baseline_revision
    );
    assert_eq!(
        view.read_with(vcx, |dock, _| dock.feed().entries().len()),
        baseline_entries
    );
    assert_eq!(
        view.read_with(vcx, |dock, _| dock.selected_harness()),
        baseline_harness
    );
    assert_eq!(
        view.read_with(vcx, |dock, _| dock.last_error().map(str::to_string)),
        None
    );

    // Ensure subsequent events handled by CrewChatDockView continue flowing normally.
    backend.emit_harness_selected(AcpHarnessKind::Codex);
    backend
        .send_command(ProjectCommand::SetBpm(128.0))
        .unwrap_or_else(|e| panic!("{e}"));
    vcx.run_until_parked();

    assert_eq!(
        view.read_with(vcx, |dock, _| dock.selected_harness()),
        AcpHarnessKind::Codex
    );
    assert!((view.read_with(vcx, |dock, _| dock.snapshot().transport.bpm) - 128.0).abs() < 1e-6);
}
