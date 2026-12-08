//! Integration tests for Slice 06 (`musical-sieve-and-mcp-tools`) Stage 1 in `isor-session`:
//! - Additive `energy_hint`, `sends`, and `automation_lanes` state, `ProjectCommand`s, and `0`-byte-drift `.isor/` persistence
//! - Atomic `PreviewBranch` mutations (`SessionStore::mutate_preview_state` & `SessionBackend::apply_preview_mutation`)
//! - Disjoint role `.isor-cache/preview/` staging, root isolation, `AcceptPreview` flush, and `RevertPreview` cleanup
//! - Acoustic diff metrics and `ActionPillAdded` / `QuickChoicesReported` `force_send` broadcasts

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use isor_core::{DEFAULT_SAMPLE_RATE, SectionId, TrackId};
use isor_protocol::{
    AbSlot, ActionPill, ActionPillId, ActionPillTarget, AutomationCurveShape,
    AutomationLaneSnapshot, AutomationPointSpec, BackendEvent, CrewRole, LoopRange,
    MIXER_TOML_FILE, McpToolId, MusicalDiffBarState, ProjectCommand, ProtocolError,
    QuickChoiceOption, QuickChoicePrompt, SESSION_TOML_FILE, SectionUpsertSpec, SendRoute,
    StudioBackendHandle, TrackKind,
};
use isor_session::{
    PreviewMutationPlan, SessionBackend, build_demo_core_rack_session, load_isor_folder,
    preview_staging_dir, save_isor_folder, stage_role_preview_file,
};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempIsorDir {
    path: PathBuf,
}

impl TempIsorDir {
    fn new(label: &str) -> Self {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("isor_stage1_{label}_{pid}_{seq}.isor"));
        let _ = fs::remove_dir_all(&path);
        Self { path }
    }
}

impl Drop for TempIsorDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn additive_energy_hint_sends_and_automation_roundtrip_with_zero_byte_drift()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempIsorDir::new("zero_drift");
    let demo = build_demo_core_rack_session(DEFAULT_SAMPLE_RATE)?;
    let backend = SessionBackend::new(demo);

    let bus_id = TrackId::new("trk_reverb_bus")?;
    let keys_id = TrackId::new("trk_keys")?;
    let drums_id = TrackId::new("trk_drums")?;

    backend.send_command(ProjectCommand::AddTrack {
        track_id: bus_id.clone(),
        name: "Verb Bus".to_owned(),
        kind: TrackKind::Bus,
        register_hint: None,
    })?;
    backend.send_command(ProjectCommand::SetTrackRegisterHint {
        track_id: keys_id.clone(),
        register_hint: Some("C3..G5".to_owned()),
    })?;

    // Self-send and unknown bus must be rejected cleanly.
    assert!(
        backend
            .send_command(ProjectCommand::SetTrackSends {
                track_id: keys_id.clone(),
                sends: vec![SendRoute::new(keys_id.clone(), -6.0, false)?],
            })
            .is_err()
    );
    assert!(
        backend
            .send_command(ProjectCommand::SetTrackSends {
                track_id: keys_id.clone(),
                sends: vec![SendRoute::new(TrackId::new("trk_missing")?, -6.0, false)?],
            })
            .is_err()
    );

    backend.send_command(ProjectCommand::SetTrackSends {
        track_id: keys_id.clone(),
        sends: vec![SendRoute::new(bus_id.clone(), -8.5, false)?],
    })?;
    backend.send_command(ProjectCommand::SetTrackSends {
        track_id: drums_id.clone(),
        sends: vec![SendRoute::new(bus_id.clone(), -12.0, true)?],
    })?;

    // Unsorted automation points get normalized and upserted by `target_param`.
    let lane_v1 = AutomationLaneSnapshot::new(
        "mixer.gain_db",
        vec![
            AutomationPointSpec::new(5, 1, 0, -2.5, AutomationCurveShape::Smooth)?,
            AutomationPointSpec::new(1, 1, 0, -6.0, AutomationCurveShape::Linear)?,
        ],
    )?;
    backend.send_command(ProjectCommand::UpsertTrackAutomation {
        track_id: keys_id.clone(),
        lane: lane_v1,
    })?;

    let lane_v2 = AutomationLaneSnapshot::new(
        "mixer.gain_db",
        vec![
            AutomationPointSpec::new(1, 1, 0, -5.0, AutomationCurveShape::Linear)?,
            AutomationPointSpec::new(3, 1, 0, -3.5, AutomationCurveShape::Smooth)?,
        ],
    )?;
    backend.send_command(ProjectCommand::UpsertTrackAutomation {
        track_id: keys_id.clone(),
        lane: lane_v2,
    })?;

    // Add `energy_hint` onto a section via `UpdateSection`.
    let updated_intro = backend.base_state().sections()[0]
        .clone()
        .with_energy_hint("low-warm")?;
    backend.send_command(ProjectCommand::UpdateSection(updated_intro))?;

    let state1 = backend.base_state();
    save_isor_folder(&tmp.path, &state1)?;
    let session_bytes_1 = fs::read(tmp.path.join(SESSION_TOML_FILE))?;
    let mixer_bytes_1 = fs::read(tmp.path.join(MIXER_TOML_FILE))?;

    let reloaded = load_isor_folder(&tmp.path, DEFAULT_SAMPLE_RATE)?;
    assert_eq!(state1, reloaded);
    assert_eq!(
        reloaded.sections()[0].energy_hint.as_deref(),
        Some("low-warm")
    );
    let reloaded_keys = reloaded
        .track(&keys_id)
        .ok_or("missing trk_keys after reload")?;
    assert_eq!(reloaded_keys.register_hint.as_deref(), Some("C3..G5"));
    assert_eq!(reloaded_keys.sends.len(), 1);
    assert_eq!(reloaded_keys.sends[0].bus_track_id, bus_id);
    assert_eq!(reloaded_keys.automation_lanes.len(), 1);
    assert_eq!(reloaded_keys.automation_lanes[0].points.len(), 2);

    // Second save produces 0-byte-drift TOML output.
    let tmp2 = TempIsorDir::new("zero_drift_second");
    save_isor_folder(&tmp2.path, &reloaded)?;
    assert_eq!(
        session_bytes_1,
        fs::read(tmp2.path.join(SESSION_TOML_FILE))?
    );
    assert_eq!(mixer_bytes_1, fs::read(tmp2.path.join(MIXER_TOML_FILE))?);

    // Removing the bus track automatically prunes dangling `sends` across remaining tracks.
    backend.send_command(ProjectCommand::RemoveTrack { track_id: bus_id })?;
    let keys_after_bus_rm = backend
        .base_state()
        .track(&keys_id)
        .cloned()
        .ok_or("missing trk_keys")?;
    assert!(keys_after_bus_rm.sends.is_empty());

    Ok(())
}

#[test]
fn preview_mutations_isolate_staging_enforce_role_acl_and_flush_or_clean_on_settlement()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempIsorDir::new("preview_staging");
    let demo = build_demo_core_rack_session(DEFAULT_SAMPLE_RATE)?;
    save_isor_folder(&tmp.path, &demo)?;

    let orig_session_toml = fs::read_to_string(tmp.path.join(SESSION_TOML_FILE))?;
    let orig_mixer_toml = fs::read_to_string(tmp.path.join(MIXER_TOML_FILE))?;

    let backend = SessionBackend::open(&tmp.path, DEFAULT_SAMPLE_RATE)?;
    let rx = backend.subscribe_events();

    // Record one base Undo step before entering preview so we can verify Undo lock + restoration.
    backend.send_command(ProjectCommand::SetTitle("Midnight Live".to_owned()))?;
    backend.send_command(ProjectCommand::SaveProject {
        path: tmp.path.clone(),
    })?;
    let saved_session_toml = fs::read_to_string(tmp.path.join(SESSION_TOML_FILE))?;
    assert_ne!(orig_session_toml, saved_session_toml);
    assert!(backend.snapshot().can_undo);

    // 1. Security gate: `@composer` attempting `@sound` tool or `mixer.toml` staging fails immediately.
    let unauthorized_tool = backend.apply_preview_mutation(
        CrewRole::Composer,
        McpToolId::RackConfigureChain,
        None,
        |state| {
            Ok(PreviewMutationPlan {
                next_state: state.clone(),
                summary: "illegal rack write".to_owned(),
                target: ActionPillTarget::default(),
                staged_rel_path: Some("racks/trk_keys.rack.toml".to_owned()),
                output: (),
            })
        },
    );
    assert!(matches!(
        unauthorized_tool,
        Err(ProtocolError::PermissionDenied {
            role: CrewRole::Composer,
            ..
        })
    ));

    let unauthorized_path = backend.apply_preview_mutation(
        CrewRole::Composer,
        McpToolId::ScoreDeleteClip,
        None,
        |state| {
            Ok(PreviewMutationPlan {
                next_state: state.clone(),
                summary: "illegal mixer path".to_owned(),
                target: ActionPillTarget::default(),
                staged_rel_path: Some(MIXER_TOML_FILE.to_owned()),
                output: (),
            })
        },
    );
    assert!(matches!(
        unauthorized_path,
        Err(ProtocolError::PermissionDenied {
            role: CrewRole::Composer,
            ..
        })
    ));
    assert!(
        stage_role_preview_file(&tmp.path, CrewRole::Composer, MIXER_TOML_FILE, b"bad = 1")
            .is_err()
    );
    assert!(!backend.snapshot().has_pending_preview);
    assert!(backend.recorded_action_pills().is_empty());
    assert!(!preview_staging_dir(&tmp.path).exists());

    // 2. `@producer` preview mutation forks `PreviewBranch`, locks Undo/Redo, and stages `.isor-cache/preview/session.toml`.
    let (prod_res, ()) = backend.apply_preview_mutation(
        CrewRole::Producer,
        McpToolId::SectionUpsertMap,
        None,
        |state| {
            let specs = vec![
                SectionUpsertSpec::new(
                    SectionId::new("sec_intro")?,
                    "Intro",
                    1,
                    4,
                    Some("sparse".to_owned()),
                    None,
                )?,
                SectionUpsertSpec::new(
                    SectionId::new("sec_drop")?,
                    "BoomBap Drop",
                    5,
                    8,
                    Some("peak".to_owned()),
                    Some("#DB504A".to_owned()),
                )?,
            ];
            let next_state = state.with_upserted_section_map(&specs)?;
            Ok(PreviewMutationPlan {
                next_state,
                summary: "Upserted Intro + BoomBap Drop sections".to_owned(),
                target: ActionPillTarget::default().with_bar_range(LoopRange::new(1, 13, true)?),
                staged_rel_path: Some(SESSION_TOML_FILE.to_owned()),
                output: (),
            })
        },
    )?;
    assert_eq!(prod_res.staged_file.as_deref(), Some(SESSION_TOML_FILE));
    assert!(
        preview_staging_dir(&tmp.path)
            .join(SESSION_TOML_FILE)
            .is_file()
    );
    // Live root `session.toml` MUST remain untouched before `AcceptPreview`.
    assert_eq!(
        fs::read_to_string(tmp.path.join(SESSION_TOML_FILE))?,
        saved_session_toml
    );

    let snap_after_prod = backend.snapshot();
    assert!(snap_after_prod.has_pending_preview);
    assert_eq!(snap_after_prod.active_ab_slot, AbSlot::PreviewB);
    assert!(!snap_after_prod.can_undo);
    assert!(!snap_after_prod.can_redo);
    assert!(backend.send_command(ProjectCommand::Undo).is_err());

    // 3. Even if UI switches A/B slot to `OriginalA`, subsequent Crew mutation still writes ONLY `PreviewB`
    // and flips `active_ab_slot` back to `PreviewB`.
    backend.send_command(ProjectCommand::SetAbSlot(AbSlot::OriginalA))?;
    assert_eq!(backend.snapshot().active_ab_slot, AbSlot::OriginalA);

    let keys_id = TrackId::new("trk_keys")?;
    let (mix_res, ()) = backend.apply_preview_mutation(
        CrewRole::Mixer,
        McpToolId::MixerSetStrips,
        None,
        |state| {
            let next_state = state
                .with_track_gain_db(&keys_id, -6.5)?
                .with_track_hpf_hz(&keys_id, Some(135.0))?;
            Ok(PreviewMutationPlan {
                next_state,
                summary: "Cut Rhodes low-end @ 135Hz and -6.5dB".to_owned(),
                target: ActionPillTarget::default().with_track(keys_id.clone()),
                staged_rel_path: Some(MIXER_TOML_FILE.to_owned()),
                output: (),
            })
        },
    )?;
    assert_eq!(mix_res.staged_file.as_deref(), Some(MIXER_TOML_FILE));
    assert!(
        preview_staging_dir(&tmp.path)
            .join(MIXER_TOML_FILE)
            .is_file()
    );
    assert_eq!(
        fs::read_to_string(tmp.path.join(MIXER_TOML_FILE))?,
        orig_mixer_toml
    );
    assert_eq!(backend.snapshot().active_ab_slot, AbSlot::PreviewB);
    assert_eq!(
        backend
            .base_state()
            .track(&keys_id)
            .ok_or("missing base keys")?
            .gain_db,
        -4.0
    );

    // 4. Acoustic metrics update + QuickChoices broadcast.
    backend.set_preview_acoustic_metrics(Some(-12.4), Some(0.4), 3)?;
    let diff_bar = MusicalDiffBarState::from_snapshot(&backend.snapshot());
    assert!(diff_bar.visible);
    assert!(diff_bar.undo_redo_locked);
    assert!(diff_bar.has_peak_warning);
    assert_eq!(diff_bar.clipped_samples, 3);

    let prompt = QuickChoicePrompt::new(
        None,
        CrewRole::Producer,
        "Choose chorus feel",
        vec![
            QuickChoiceOption::new("halftime", "Half-time pocket", None)?,
            QuickChoiceOption::new("double", "Double-time push", None)?,
        ],
    )?;
    backend.emit_quick_choices(prompt.clone());
    assert_eq!(backend.recorded_quick_choices(), vec![prompt]);

    let manual_pill = ActionPill::new(
        ActionPillId::new(99)?,
        None,
        CrewRole::Producer,
        McpToolId::SessionInspectRange,
        "Inspected bars 1..5",
        ActionPillTarget::default(),
        None,
    )?;
    backend.emit_action_pill(manual_pill);
    assert_eq!(backend.recorded_action_pills().len(), 3);

    // Verify subscriber received ActionPillAdded and QuickChoicesReported events.
    let mut saw_pill = 0_usize;
    let mut saw_choices = 0_usize;
    while let Ok(ev) = rx.try_recv() {
        match ev {
            BackendEvent::ActionPillAdded(_) => saw_pill += 1,
            BackendEvent::QuickChoicesReported(_) => saw_choices += 1,
            _ => {}
        }
    }
    assert_eq!(saw_pill, 3);
    assert_eq!(saw_choices, 1);

    // 5. RevertPreview cleans `.isor-cache/preview/` and leaves root files pristine.
    backend.send_command(ProjectCommand::RevertPreview)?;
    assert!(!backend.snapshot().has_pending_preview);
    assert!(!preview_staging_dir(&tmp.path).exists());
    assert_eq!(
        fs::read_to_string(tmp.path.join(MIXER_TOML_FILE))?,
        orig_mixer_toml
    );
    assert!(backend.snapshot().can_undo);

    // 6. New preview mutation followed by AcceptPreview flushes to root `.isor/` and cleans staging.
    let _ = backend.apply_preview_mutation(
        CrewRole::Mixer,
        McpToolId::MixerSetStrips,
        None,
        |state| {
            let next_state = state.with_track_gain_db(&keys_id, -5.5)?;
            Ok(PreviewMutationPlan {
                next_state,
                summary: "Set Rhodes gain to -5.5dB".to_owned(),
                target: ActionPillTarget::default().with_track(keys_id.clone()),
                staged_rel_path: Some(MIXER_TOML_FILE.to_owned()),
                output: (),
            })
        },
    )?;
    assert!(preview_staging_dir(&tmp.path).exists());

    backend.send_command(ProjectCommand::AcceptPreview)?;
    assert!(!backend.snapshot().has_pending_preview);
    assert!(!preview_staging_dir(&tmp.path).exists());
    assert!(backend.snapshot().can_undo);

    let disk_after_accept = load_isor_folder(&tmp.path, DEFAULT_SAMPLE_RATE)?;
    assert_eq!(
        disk_after_accept
            .track(&keys_id)
            .ok_or("missing disk keys")?
            .gain_db,
        -5.5
    );

    Ok(())
}
