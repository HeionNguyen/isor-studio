use std::sync::Arc;

use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext, px};
use isor_core::{
    BarBeat, ClipId, PitchClass, RevisionId, Scale, ScaleMode, SectionId, TimeSignature, TrackId,
};
use isor_protocol::{
    AbSlot, ChordEvent, CompiledMidiClip, CrewRole, DEFAULT_EVENT_CHANNEL_CAPACITY, LoopRange,
    MockStudioBackend, ProjectCommand, SessionViewSnapshot, SongSection, StudioBackendHandle,
    TrackKind, TrackSnapshot,
};
use isor_workspace::{
    BOTTOM_DRAWER_HEIGHT_PX, CREW_DOCK_WIDTH_PX, ChatEntry, InspectorTab, IsorWorkspace,
    MIN_TIMELINE_BARS, TOP_BAR_HEIGHT_PX, WorkspaceError, WorkspaceLayoutConfig,
    compute_timeline_bar_span, format_playhead_clocks, parse_crew_chat_request,
};

fn demo_populated_snapshot() -> SessionViewSnapshot {
    let mut snap = SessionViewSnapshot::default();
    snap.transport.title = Arc::from("Neon Horizon");
    snap.transport.bpm = 124.0;
    snap.transport.scale = Scale::new(PitchClass::A, ScaleMode::Aeolian, true);
    snap.transport.loop_range =
        Some(LoopRange::new(1, 9, true).unwrap_or_else(|err| panic!("valid loop range: {err}")));

    let intro_id = SectionId::new("sec_intro").unwrap_or_else(|e| panic!("{e}"));
    let drop_id = SectionId::new("sec_drop").unwrap_or_else(|e| panic!("{e}"));
    let intro =
        SongSection::new(intro_id, "Intro", 1, 8, "#4ea1ff").unwrap_or_else(|e| panic!("{e}"));
    let drop =
        SongSection::new(drop_id, "Drop", 9, 16, "#34d399").unwrap_or_else(|e| panic!("{e}"));
    snap.sections = Arc::from([intro, drop]);

    let c1 = ChordEvent::new(BarBeat::new(1, 1, 0), "Am9").unwrap_or_else(|e| panic!("{e}"));
    let c2 = ChordEvent::new(BarBeat::new(5, 1, 0), "Fmaj7").unwrap_or_else(|e| panic!("{e}"));
    snap.chords = Arc::from([c1, c2]);

    let kick_id = TrackId::new("trk_kick").unwrap_or_else(|e| panic!("{e}"));
    let bass_id = TrackId::new("trk_bass").unwrap_or_else(|e| panic!("{e}"));
    let kick =
        TrackSnapshot::new(kick_id, "Kick", TrackKind::Audio).unwrap_or_else(|e| panic!("{e}"));
    let bass =
        TrackSnapshot::new(bass_id, "Sub Bass", TrackKind::Midi).unwrap_or_else(|e| panic!("{e}"));
    snap.tracks = Arc::from([Arc::new(kick), Arc::new(bass)]);
    snap
}

#[test]
fn workspace_state_helpers_and_widened_bar_math_respect_invariants() {
    let default_cfg = WorkspaceLayoutConfig::default();
    assert!(default_cfg.bottom_drawer_open);
    assert!(default_cfg.crew_dock_open);
    assert_eq!(default_cfg.bottom_drawer_height_px, BOTTOM_DRAWER_HEIGHT_PX);
    assert_eq!(default_cfg.crew_dock_width_px, CREW_DOCK_WIDTH_PX);
    assert_eq!(TOP_BAR_HEIGHT_PX, 44.0);
    assert_eq!(BOTTOM_DRAWER_HEIGHT_PX, 280.0);
    assert_eq!(CREW_DOCK_WIDTH_PX, 360.0);

    assert!(matches!(
        WorkspaceLayoutConfig::new(
            true,
            true,
            100.0,
            CREW_DOCK_WIDTH_PX,
            48.0,
            InspectorTab::Mixer
        ),
        Err(WorkspaceError::OutOfRange {
            field: "bottom_drawer_height_px",
            ..
        })
    ));
    assert!(matches!(
        WorkspaceLayoutConfig::new(
            true,
            true,
            BOTTOM_DRAWER_HEIGHT_PX,
            f32::NAN,
            48.0,
            InspectorTab::PianoRoll
        ),
        Err(WorkspaceError::NonFinite {
            field: "crew_dock_width_px",
            ..
        })
    ));

    // Empty session defaults to MIN_TIMELINE_BARS.
    let empty = SessionViewSnapshot::default();
    assert_eq!(compute_timeline_bar_span(&empty), MIN_TIMELINE_BARS);

    // Populated snapshot spans up to bar 24 (`9 + 16 - 1 = 24`), and MIDI clips expand span further.
    let mut populated = demo_populated_snapshot();
    assert_eq!(compute_timeline_bar_span(&populated), 24);
    let mut bass_with_clip = (*populated.tracks[1]).clone();
    let outro_clip = CompiledMidiClip::empty_notes_clip(
        ClipId::new("clip_outro").unwrap_or_else(|e| panic!("{e}")),
        "Outro Bass",
        25,
        8,
    )
    .unwrap_or_else(|e| panic!("{e}"));
    bass_with_clip.clips = Arc::from([Arc::new(outro_clip)]);
    populated.tracks = Arc::from([Arc::clone(&populated.tracks[0]), Arc::new(bass_with_clip)]);
    assert_eq!(compute_timeline_bar_span(&populated), 32);

    let high_chord =
        ChordEvent::new(BarBeat::new(u32::MAX, 1, 0), "Em7").unwrap_or_else(|e| panic!("{e}"));
    populated.chords = Arc::from([high_chord]);
    assert_eq!(compute_timeline_bar_span(&populated), u64::from(u32::MAX));

    // Playhead clock formatting at bar 1 beat 1 and after 2 seconds at 120 BPM (1 bar in 4/4).
    let (bb0, bbt0, wall0) =
        format_playhead_clocks(0, 48_000, 120.0, TimeSignature::COMMON_4_4, 960);
    assert_eq!(bb0, BarBeat::new(1, 1, 0));
    assert_eq!(bbt0, "001.1.00");
    assert_eq!(wall0, "00:00.0");

    let (bb1, bbt1, wall1) =
        format_playhead_clocks(96_000, 48_000, 120.0, TimeSignature::COMMON_4_4, 960);
    assert_eq!(bb1, BarBeat::new(2, 1, 0));
    assert_eq!(bbt1, "002.1.00");
    assert_eq!(wall1, "00:02.0");

    // Crew @role mention parser.
    assert_eq!(parse_crew_chat_request("   ", None), None);
    let parsed_mixer = parse_crew_chat_request("  @mixer tighten low-end sidechain ", None)
        .unwrap_or_else(|| panic!("expected parsed request"));
    assert_eq!(parsed_mixer.explicit_target, Some(CrewRole::Mixer));
    assert_eq!(parsed_mixer.prompt, "tighten low-end sidechain");

    let parsed_auto = parse_crew_chat_request("warm analog pad", Some(CrewRole::Sound))
        .unwrap_or_else(|| panic!("expected fallback request"));
    assert_eq!(parsed_auto.explicit_target, Some(CrewRole::Sound));
    assert_eq!(parsed_auto.prompt, "warm analog pad");
}

#[gpui::test]
fn shell_4_zone_layout_and_cmd_e_cmd_j_drawer_toggles(cx: &mut TestAppContext) {
    let snap = demo_populated_snapshot();
    let backend = MockStudioBackend::new(snap.clone());

    let (view, vcx): (Entity<IsorWorkspace>, &mut VisualTestContext) =
        cx.add_window_view(|window, cx| IsorWorkspace::new(backend.clone(), snap, window, cx));
    vcx.run_until_parked();

    // Verify all 4 zones are initially mounted with exact design heights/widths.
    let z1 = vcx
        .debug_bounds("zone-1-top-bar")
        .unwrap_or_else(|| panic!("Zone 1 top bar must be rendered"));
    assert!((f32::from(z1.size.height) - TOP_BAR_HEIGHT_PX).abs() < 0.5);

    let z2_initial = vcx
        .debug_bounds("zone-2-timeline")
        .unwrap_or_else(|| panic!("Zone 2 timeline must be rendered"));
    assert!(vcx.debug_bounds("timeline-section-ruler").is_some());
    assert!(vcx.debug_bounds("timeline-chord-strip").is_some());

    let z3 = vcx
        .debug_bounds("zone-3-bottom-drawer")
        .unwrap_or_else(|| panic!("Zone 3 bottom drawer must be open initially"));
    assert!((f32::from(z3.size.height) - BOTTOM_DRAWER_HEIGHT_PX).abs() < 0.5);

    let z4 = vcx
        .debug_bounds("zone-4-crew-dock")
        .unwrap_or_else(|| panic!("Zone 4 crew dock must be open initially"));
    assert!((f32::from(z4.size.width) - CREW_DOCK_WIDTH_PX).abs() < 0.5);

    // Sticky A/B bar is hidden when `has_pending_preview == false`.
    assert!(vcx.debug_bounds("sticky-ab-bar").is_none());

    // Switch Zone 3 inspector tabs: MacroRack -> PianoRoll -> Mixer.
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.active_inspector_tab()),
        InspectorTab::MacroRackAndDevices
    );
    let piano_tab = vcx
        .debug_bounds("tab-piano-roll")
        .unwrap_or_else(|| panic!("missing Piano Roll tab"));
    vcx.simulate_click(piano_tab.center(), Modifiers::none());
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.active_inspector_tab()),
        InspectorTab::PianoRoll
    );

    let mixer_tab = vcx
        .debug_bounds("tab-mixer")
        .unwrap_or_else(|| panic!("missing Mixer tab"));
    vcx.simulate_click(mixer_tab.center(), Modifiers::none());
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.active_inspector_tab()),
        InspectorTab::Mixer
    );

    // `Cmd+E` collapses Zone 3 Bottom Inspector Drawer and reflows Zone 2 (`+280px` height).
    vcx.simulate_keystrokes("cmd-e");
    vcx.run_until_parked();
    assert!(!view.read_with(vcx, |ws, _| ws.is_bottom_drawer_open()));
    let z2_drawer_closed = vcx
        .debug_bounds("zone-2-timeline")
        .unwrap_or_else(|| panic!("Zone 2 timeline bounds"));
    assert!(
        z2_drawer_closed.size.height >= z2_initial.size.height + px(BOTTOM_DRAWER_HEIGHT_PX - 2.0),
        "collapsing Zone 3 via Cmd+E must expand Zone 2 height by 280px"
    );

    vcx.simulate_keystrokes("cmd-e");
    vcx.run_until_parked();
    assert!(view.read_with(vcx, |ws, _| ws.is_bottom_drawer_open()));
    let z2_drawer_reopened = vcx
        .debug_bounds("zone-2-timeline")
        .unwrap_or_else(|| panic!("Zone 2 timeline bounds"));
    assert!(
        (f32::from(z2_drawer_reopened.size.height) - f32::from(z2_initial.size.height)).abs() < 1.0
    );

    // `Cmd+J` collapses Zone 4 Studio Crew Dock (`+360px` width on Zone 2),
    // and pressing `Cmd+J` again re-opens Zone 4 & focuses chat input!
    vcx.simulate_keystrokes("cmd-j");
    vcx.run_until_parked();
    assert!(!view.read_with(vcx, |ws, _| ws.is_crew_dock_open()));
    let z2_dock_closed = vcx
        .debug_bounds("zone-2-timeline")
        .unwrap_or_else(|| panic!("Zone 2 timeline bounds"));
    assert!(
        z2_dock_closed.size.width >= z2_initial.size.width + px(CREW_DOCK_WIDTH_PX - 2.0),
        "collapsing Zone 4 via Cmd+J must expand Zone 2 width by 360px"
    );

    vcx.simulate_keystrokes("cmd-j");
    vcx.run_until_parked();
    assert!(view.read_with(vcx, |ws, _| ws.is_crew_dock_open()));
    let chat_focused = vcx.update(|window, app| view.read(app).is_chat_input_focused(window));
    assert!(
        chat_focused,
        "re-opening Zone 4 via Cmd+J must focus chat input"
    );
}

#[gpui::test]
fn space_toggles_playback_and_is_suppressed_when_chat_input_focused(cx: &mut TestAppContext) {
    let snap = demo_populated_snapshot();
    let backend = MockStudioBackend::new(snap.clone());

    let (view, vcx): (Entity<IsorWorkspace>, &mut VisualTestContext) =
        cx.add_window_view(|window, cx| IsorWorkspace::new(backend.clone(), snap, window, cx));
    vcx.run_until_parked();

    assert!(!view.read_with(vcx, |ws, _| ws.is_playing()));

    // 1. With timeline workspace focused, `Space` dispatches SetPlaying(true) and updates snapshot.
    vcx.simulate_keystrokes("space");
    vcx.run_until_parked();
    assert!(view.read_with(vcx, |ws, _| ws.is_playing()));
    assert_eq!(
        backend.recorded_commands(),
        vec![ProjectCommand::SetPlaying(true)]
    );

    // 2. Pressing `Space` again stops playback (`SetPlaying(false)`).
    vcx.simulate_keystrokes("space");
    vcx.run_until_parked();
    assert!(!view.read_with(vcx, |ws, _| ws.is_playing()));
    assert_eq!(
        backend.recorded_commands(),
        vec![
            ProjectCommand::SetPlaying(true),
            ProjectCommand::SetPlaying(false),
        ]
    );

    // 3. Focus chat input (`Cmd+Shift+J`): `Space` MUST NOT toggle transport and MUST type `' '`!
    vcx.simulate_keystrokes("cmd-shift-j");
    vcx.run_until_parked();
    assert!(vcx.update(|window, app| view.read(app).is_chat_input_focused(window)));

    vcx.simulate_keystrokes("@ c o m p o s e r space a d d space c h o r d");
    vcx.run_until_parked();

    assert!(
        !view.read_with(vcx, |ws, _| ws.is_playing()),
        "Space while typing in Crew chat input must NEVER trigger TogglePlay"
    );
    assert_eq!(
        backend.recorded_commands().len(),
        2,
        "Zero transport commands should be sent while typing spaces in chat input"
    );
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.chat_draft().to_owned()),
        "@composer add chord"
    );

    // Pressing `Enter` submits the parsed `@composer` chat turn to backend via background executor.
    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();
    assert_eq!(view.read_with(vcx, |ws, _| ws.chat_draft().to_owned()), "");
    let turns = backend.recorded_chat_turns();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].1.explicit_target, Some(CrewRole::Composer));
    assert_eq!(turns[0].1.prompt, "add chord");
    assert!(
        view.read_with(vcx, |ws, _| {
            ws.chat_log().iter().any(|entry| {
                matches!(
                    entry,
                    ChatEntry::CrewTurn {
                        role: CrewRole::Composer,
                        ..
                    }
                )
            })
        }),
        "Backend TurnStarted event must populate Zone 4 conversation log"
    );

    // Pressing `Escape` blurs chat input back to workspace, re-enabling `Space` transport toggle.
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    assert!(!vcx.update(|window, app| view.read(app).is_chat_input_focused(window)));

    vcx.simulate_keystrokes("space");
    vcx.run_until_parked();
    assert!(view.read_with(vcx, |ws, _| ws.is_playing()));

    // Direct FocusHandle::focus(window) on chat_input_focus also suppresses Space via focus subscription.
    vcx.update(|window, app| {
        let handle = view.read(app).chat_input_focus_handle().clone();
        handle.focus(window);
    });
    vcx.run_until_parked();
    vcx.simulate_keystrokes("space");
    vcx.run_until_parked();
    assert!(
        view.read_with(vcx, |ws, _| ws.is_playing()),
        "Space after raw chat_input_focus.focus(window) must not stop playback"
    );
    assert_eq!(view.read_with(vcx, |ws, _| ws.chat_draft().to_owned()), " ");
}

#[gpui::test]
fn sticky_ab_musical_diff_bar_and_cmd_z_cmd_shift_z_undo_redo(cx: &mut TestAppContext) {
    let snap = demo_populated_snapshot();
    let backend = Arc::new(MockStudioBackend::new(snap.clone()));

    let (view, vcx): (Entity<IsorWorkspace>, &mut VisualTestContext) =
        cx.add_window_view(|window, cx| {
            IsorWorkspace::from_arc(Arc::clone(&backend), snap, window, cx)
        });
    vcx.run_until_parked();

    assert!(!view.read_with(vcx, |ws, _| ws.has_sticky_ab_bar()));
    assert!(vcx.debug_bounds("sticky-ab-bar").is_none());
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.bpm),
        124.0
    );

    // 1. Mutate BPM on main branch (124 -> 132 BPM), then verify `Cmd+Z` (Undo) and `Cmd+Shift+Z` (Redo).
    view.update(vcx, |ws, cx| {
        ws.dispatch_project_command(ProjectCommand::SetBpm(132.0), cx);
    });
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.bpm),
        132.0
    );
    assert!(view.read_with(vcx, |ws, _| ws.snapshot().can_undo));

    vcx.simulate_keystrokes("cmd-z");
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.bpm),
        124.0
    );
    assert!(view.read_with(vcx, |ws, _| ws.snapshot().can_redo));

    vcx.simulate_keystrokes("cmd-shift-z");
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.bpm),
        132.0
    );

    // 2. Begin a Musical Diff preview branch (`BeginPreview` + `SetBpm(140.0)` on PreviewB).
    backend
        .send_command(ProjectCommand::BeginPreview {
            summary: "Energetic 140 BPM chorus lift".to_owned(),
        })
        .unwrap_or_else(|e| panic!("{e}"));
    backend
        .send_command(ProjectCommand::SetBpm(140.0))
        .unwrap_or_else(|e| panic!("{e}"));
    vcx.run_until_parked();

    assert!(view.read_with(vcx, |ws, _| ws.has_sticky_ab_bar()));
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.active_ab_slot()),
        AbSlot::PreviewB
    );
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.bpm),
        140.0
    );
    assert!(
        vcx.debug_bounds("sticky-ab-bar").is_some(),
        "Sticky Musical Diff A/B bar must appear when has_pending_preview is true"
    );

    // Click `A: Original` button on Sticky A/B bar -> switches view to 132.0 BPM without losing preview.
    let slot_a_bounds = vcx
        .debug_bounds("ab-slot-a-btn")
        .unwrap_or_else(|| panic!("missing ab-slot-a-btn"));
    vcx.simulate_click(slot_a_bounds.center(), Modifiers::none());
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.active_ab_slot()),
        AbSlot::OriginalA
    );
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.bpm),
        132.0
    );
    assert!(view.read_with(vcx, |ws, _| ws.has_sticky_ab_bar()));

    // Toggle back to `B: Preview *` via `Option+Tab` (`alt-tab`).
    vcx.simulate_keystrokes("alt-tab");
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.active_ab_slot()),
        AbSlot::PreviewB
    );
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.bpm),
        140.0
    );

    // Click `Accept` on Sticky A/B bar -> promotes PreviewB (140 BPM) to main and clears pending preview!
    let accept_bounds = vcx
        .debug_bounds("ab-accept-btn")
        .unwrap_or_else(|| panic!("missing ab-accept-btn"));
    vcx.simulate_click(accept_bounds.center(), Modifiers::none());
    vcx.run_until_parked();
    assert!(!view.read_with(vcx, |ws, _| ws.has_sticky_ab_bar()));
    assert!(view.read_with(vcx, |ws, _| ws.snapshot().pending_diff.is_none()));
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.bpm),
        140.0
    );

    // `Cmd+Z` undoes the accepted preview right back to 132.0 BPM!
    vcx.simulate_keystrokes("cmd-z");
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.bpm),
        132.0
    );

    // 3. Verify `RevertPreview` via `Escape` restores base state without polluting Undo history.
    backend
        .send_command(ProjectCommand::BeginPreview {
            summary: "Experimental 160 BPM double-time".to_owned(),
        })
        .unwrap_or_else(|e| panic!("{e}"));
    backend
        .send_command(ProjectCommand::SetBpm(160.0))
        .unwrap_or_else(|e| panic!("{e}"));
    vcx.run_until_parked();
    assert!(view.read_with(vcx, |ws, _| ws.has_sticky_ab_bar()));
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.bpm),
        160.0
    );

    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    assert!(!view.read_with(vcx, |ws, _| ws.has_sticky_ab_bar()));
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.bpm),
        132.0
    );
}

#[gpui::test]
fn burst_commands_retain_latest_revision_and_ignore_stale_snapshots(cx: &mut TestAppContext) {
    let snap = demo_populated_snapshot();
    let backend = Arc::new(MockStudioBackend::new(snap.clone()));

    let (view, vcx): (Entity<IsorWorkspace>, &mut VisualTestContext) =
        cx.add_window_view(|window, cx| {
            IsorWorkspace::from_arc(Arc::clone(&backend), snap, window, cx)
        });
    vcx.run_until_parked();

    // Dispatch > DEFAULT_EVENT_CHANNEL_CAPACITY (100 > 64) rapid commands before draining GPUI events.
    let burst_count = DEFAULT_EVENT_CHANNEL_CAPACITY + 36;
    assert!(burst_count > DEFAULT_EVENT_CHANNEL_CAPACITY);
    for step in 1..=burst_count {
        let target_bpm = 100.0 + (step as f64) * 0.5;
        backend
            .send_command(ProjectCommand::SetBpm(target_bpm))
            .unwrap_or_else(|e| panic!("{e}"));
    }

    vcx.run_until_parked();

    let latest_backend_snap = backend.snapshot();
    assert_eq!(
        latest_backend_snap.revision_id,
        RevisionId::new(burst_count as u64)
    );
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().revision_id),
        latest_backend_snap.revision_id,
        "workspace must converge to the final backend revision_id after a burst exceeding channel capacity"
    );
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.bpm),
        150.0
    );

    // Push a stale lower-revision_id snapshot and verify the monotonic guard ignores it.
    let mut stale_snap = demo_populated_snapshot();
    stale_snap.revision_id = RevisionId::new(12);
    stale_snap.transport.bpm = 88.0;
    stale_snap.transport.title = Arc::from("Stale Regression");
    backend.push_snapshot(stale_snap);
    vcx.run_until_parked();

    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().revision_id),
        latest_backend_snap.revision_id,
        "workspace must ignore out-of-order SnapshotUpdated events with lower revision_id"
    );
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.bpm),
        150.0
    );
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.title.to_string()),
        "Neon Horizon"
    );
}

#[gpui::test]
fn preview_branch_isolates_history_and_blocks_undo_redo(cx: &mut TestAppContext) {
    let snap = demo_populated_snapshot();
    let backend = Arc::new(MockStudioBackend::new(snap.clone()));

    let (view, vcx): (Entity<IsorWorkspace>, &mut VisualTestContext) =
        cx.add_window_view(|window, cx| {
            IsorWorkspace::from_arc(Arc::clone(&backend), snap, window, cx)
        });
    vcx.run_until_parked();

    // Seed both pre-preview undo history (124 -> 130) and redo history (136 undone back to 130).
    backend
        .send_command(ProjectCommand::SetBpm(130.0))
        .unwrap_or_else(|e| panic!("{e}"));
    backend
        .send_command(ProjectCommand::SetBpm(136.0))
        .unwrap_or_else(|e| panic!("{e}"));
    vcx.run_until_parked();

    vcx.simulate_keystrokes("cmd-z");
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.bpm),
        130.0
    );
    assert!(view.read_with(vcx, |ws, _| ws.snapshot().can_undo));
    assert!(view.read_with(vcx, |ws, _| ws.snapshot().can_redo));

    // Fork a Musical Diff preview branch and mutate PreviewB to 148.0 BPM.
    backend
        .send_command(ProjectCommand::BeginPreview {
            summary: "Preview 148 BPM lift".to_owned(),
        })
        .unwrap_or_else(|e| panic!("{e}"));
    backend
        .send_command(ProjectCommand::SetBpm(148.0))
        .unwrap_or_else(|e| panic!("{e}"));
    vcx.run_until_parked();

    assert!(view.read_with(vcx, |ws, _| ws.snapshot().has_pending_preview));
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.active_ab_slot()),
        AbSlot::PreviewB
    );
    assert!(!view.read_with(vcx, |ws, _| ws.snapshot().can_undo));
    assert!(!view.read_with(vcx, |ws, _| ws.snapshot().can_redo));
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.bpm),
        148.0
    );

    let cmd_count_before = backend.recorded_commands().len();

    // Trigger Cmd+Z, Cmd+Shift+Z, and clicks on Top Bar Undo/Redo buttons while preview is active.
    vcx.simulate_keystrokes("cmd-z");
    vcx.simulate_keystrokes("cmd-shift-z");
    let undo_btn = vcx
        .debug_bounds("top-undo-btn")
        .unwrap_or_else(|| panic!("missing top-undo-btn"));
    let redo_btn = vcx
        .debug_bounds("top-redo-btn")
        .unwrap_or_else(|| panic!("missing top-redo-btn"));
    vcx.simulate_click(undo_btn.center(), Modifiers::none());
    vcx.simulate_click(redo_btn.center(), Modifiers::none());
    vcx.run_until_parked();

    assert_eq!(
        backend.recorded_commands().len(),
        cmd_count_before,
        "Undo and Redo must not be dispatched while has_pending_preview is true"
    );
    assert!(view.read_with(vcx, |ws, _| ws.last_error().is_none()));
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.bpm),
        148.0,
        "PreviewB BPM must remain untouched"
    );

    // Inspect OriginalA before RevertPreview to confirm hidden base state was not mutated.
    vcx.simulate_keystrokes("alt-tab");
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.active_ab_slot()),
        AbSlot::OriginalA
    );
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.bpm),
        130.0,
        "OriginalA BPM must remain untouched before RevertPreview"
    );

    // Trigger Cmd+Z and Cmd+Shift+Z while viewing OriginalA during pending preview as well.
    vcx.simulate_keystrokes("cmd-z");
    vcx.simulate_keystrokes("cmd-shift-z");
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.bpm),
        130.0
    );

    // RevertPreview restores OriginalA (130.0 BPM) and re-enables intact pre-preview Undo & Redo stacks.
    backend
        .send_command(ProjectCommand::RevertPreview)
        .unwrap_or_else(|e| panic!("{e}"));
    vcx.run_until_parked();

    assert!(!view.read_with(vcx, |ws, _| ws.snapshot().has_pending_preview));
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.bpm),
        130.0
    );
    assert!(view.read_with(vcx, |ws, _| ws.snapshot().can_undo));
    assert!(view.read_with(vcx, |ws, _| ws.snapshot().can_redo));

    vcx.simulate_keystrokes("cmd-z");
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.bpm),
        124.0
    );

    vcx.simulate_keystrokes("cmd-shift-z");
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.bpm),
        130.0
    );

    vcx.simulate_keystrokes("cmd-shift-z");
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.bpm),
        136.0
    );
}
