//! Integration tests for Slice 06 (`musical-sieve-and-mcp-tools`) Stage 1 in `isor-session`:
//! - Additive `energy_hint`, `sends`, and `automation_lanes` state, `ProjectCommand`s, and `0`-byte-drift `.isor/` persistence
//! - Atomic `PreviewBranch` mutations (`SessionStore::mutate_preview_state` & `SessionBackend::apply_preview_mutation`)
//! - Disjoint role `.isor-cache/preview/` staging, root isolation, `AcceptPreview` flush, and `RevertPreview` cleanup
//! - Acoustic diff metrics and `ActionPillAdded` / `QuickChoicesReported` `force_send` broadcasts

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use isor_core::{DEFAULT_SAMPLE_RATE, Pitch, SectionId, Tick, TrackId};
use isor_protocol::{
    AbSlot, AcousticMetricsReport, AcpHarnessKind, ActionPill, ActionPillId, ActionPillTarget,
    AutomationCurveShape, AutomationLaneSnapshot, AutomationPointSpec, BackendEvent, CrewRole,
    DecodedAudioBuffer, ImportJob, JobId, LiveMidiMessage, LiveMidiSource, LoopRange,
    LowEndMaskingAlert, MIXER_TOML_FILE, McpToolId, MidiChannel, MusicalDiffBarState,
    PreviewAcousticUpdate, ProjectCommand, ProtocolError, QuickChoiceOption, QuickChoicePrompt,
    SESSION_TOML_FILE, SectionUpsertSpec, SendRoute, SieveAcousticAlert, StudioBackendHandle,
    TrackKind, TrackPeakMetric,
};
use isor_session::{
    PreviewMutationPlan, SessionBackend, SessionStore, build_demo_core_rack_session,
    encode_decoded_buffer_wav_f32, load_isor_folder, preview_staging_dir, save_isor_folder,
    stage_role_preview_file,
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

fn sample_acoustic_update_and_alerts()
-> Result<(PreviewAcousticUpdate, Vec<SieveAcousticAlert>), Box<dyn std::error::Error>> {
    let bass_id = TrackId::new("trk_bass")?;
    let keys_id = TrackId::new("trk_keys")?;

    let preview_report = AcousticMetricsReport::new(
        1,
        5,
        -10.4,
        -9.1,
        0.2,
        14,
        vec![
            TrackPeakMetric::new_detailed(bass_id.clone(), -0.1, -9.5, Some(0.2), 14)?,
            TrackPeakMetric::new_detailed(keys_id.clone(), -4.0, -14.2, Some(-3.8), 0)?,
        ],
        vec![
            LowEndMaskingAlert::new(
                bass_id.clone(),
                keys_id.clone(),
                (40, 160),
                1,
                5,
                "High-pass trk_keys around 120Hz",
            )?
            .with_spectral_details(Some(92.0), Some(-12.5))?,
        ],
    )?;
    let base_report = AcousticMetricsReport::new(1, 5, -13.2, -12.0, -1.1, 0, vec![], vec![])?;

    let update = PreviewAcousticUpdate::from_reports(&preview_report, Some(&base_report))?;
    let alerts = vec![
        SieveAcousticAlert::new(
            "true_peak_over",
            None,
            vec![bass_id.clone()],
            Some((1, 5)),
            "Reduce trk_bass gain by 1.0 dB",
        )?,
        SieveAcousticAlert::new(
            "low_end_masking",
            Some((40, 160)),
            vec![bass_id, keys_id],
            Some((1, 5)),
            "Apply HPF at 120Hz on trk_keys",
        )?,
    ];
    Ok((update, alerts))
}

#[test]
fn preview_acoustic_update_roundtrips_onto_pending_diff_and_preserves_legacy_clear()
-> Result<(), Box<dyn std::error::Error>> {
    let demo = build_demo_core_rack_session(DEFAULT_SAMPLE_RATE)?;
    let bass_id = TrackId::new("trk_bass")?;
    let keys_id = TrackId::new("trk_keys")?;
    let (update, _) = sample_acoustic_update_and_alerts()?;

    // Verify store-level validation and no-preview handling first.
    let mut store = SessionStore::new(demo.clone());
    assert!(
        store.set_preview_acoustic_update(update.clone()).is_err(),
        "set_preview_acoustic_update must fail when no preview is active"
    );
    assert!(
        store
            .update_preview_acoustic_update_if_active(update.clone())?
            .is_none()
    );
    let invalid_update = PreviewAcousticUpdate {
        integrated_lufs: Some(f32::NAN),
        ..PreviewAcousticUpdate::default()
    };
    assert!(
        store
            .update_preview_acoustic_update_if_active(invalid_update.clone())
            .is_err()
    );

    // Backend-level roundtrip on an active PreviewBranch.
    let backend = SessionBackend::new(demo);
    assert!(
        !backend.update_preview_acoustic_update_if_active(update.clone())?,
        "no active preview should return Ok(false)"
    );
    assert!(backend.set_preview_acoustic_update(update.clone()).is_err());

    let rx = backend.subscribe_events();
    let _ = rx.try_recv(); // drain initial snapshot

    let _ = backend.apply_preview_mutation(
        CrewRole::Mixer,
        McpToolId::MixerSetStrips,
        None,
        |state| {
            let next_state = state.with_track_gain_db(&bass_id, 2.0)?;
            Ok(PreviewMutationPlan {
                next_state,
                summary: "Push bass hot in preview".to_owned(),
                target: ActionPillTarget::default().with_track(bass_id.clone()),
                staged_rel_path: None,
                output: (),
            })
        },
    )?;
    while rx.try_recv().is_ok() {}

    backend.set_preview_acoustic_update(update)?;

    let snap = backend.snapshot();
    let diff = snap.pending_diff.as_ref().ok_or("missing pending_diff")?;
    assert_eq!(diff.integrated_lufs, Some(-10.4));
    assert_eq!(diff.true_peak_dbtp, Some(0.2));
    assert_eq!(diff.clipped_samples, 14);
    assert_eq!(diff.base_integrated_lufs, Some(-13.2));
    assert_eq!(diff.base_true_peak_dbtp, Some(-1.1));
    assert_eq!(diff.low_end_masking_count, 1);
    assert!(
        diff.low_end_masking_summary
            .as_deref()
            .is_some_and(|s| s.contains("trk_bass") && s.contains("trk_keys"))
    );
    assert_eq!(diff.clipping_tracks, vec![bass_id.clone()]);
    assert_eq!(diff.masking_tracks, vec![bass_id.clone(), keys_id.clone()]);
    assert!(diff.has_peak_warning());
    assert!(diff.has_low_end_masking());
    assert!(diff.is_track_clipping(&bass_id));
    assert!(!diff.is_track_clipping(&keys_id));
    assert!(diff.is_track_masking(&keys_id));

    let lufs_delta = diff.lufs_delta().ok_or("missing lufs_delta")?;
    assert!((lufs_delta - 2.8).abs() < 0.05);
    let tp_delta = diff
        .true_peak_delta_dbtp()
        .ok_or("missing true_peak_delta_dbtp")?;
    assert!((tp_delta - 1.3).abs() < 0.05);

    // MusicalDiffBarState mirrors every acoustic delta and warning field.
    let diff_bar = MusicalDiffBarState::from_snapshot(&snap);
    assert!(diff_bar.visible);
    assert!(diff_bar.has_peak_warning);
    assert!(diff_bar.has_low_end_masking_warning);
    assert_eq!(diff_bar.low_end_masking_count, 1);
    assert_eq!(diff_bar.clipping_tracks, vec![bass_id.clone()]);
    assert_eq!(diff_bar.masking_tracks, vec![bass_id, keys_id]);

    // Subscriber received the SnapshotUpdated event carrying the full pending_diff.
    let mut saw_updated_snap = false;
    while let Ok(ev) = rx.try_recv() {
        if let BackendEvent::SnapshotUpdated(ev_snap) = ev
            && ev_snap.revision_id == snap.revision_id
        {
            assert_eq!(ev_snap.pending_diff, snap.pending_diff);
            saw_updated_snap = true;
        }
    }
    assert!(saw_updated_snap);

    // Legacy `set_preview_acoustic_metrics` clears A/B baseline and masking fields.
    backend.set_preview_acoustic_metrics(Some(-14.0), Some(-1.5), 0)?;
    let legacy_snap = backend.snapshot();
    let legacy_diff = legacy_snap
        .pending_diff
        .as_ref()
        .ok_or("missing pending_diff after legacy update")?;
    assert_eq!(legacy_diff.integrated_lufs, Some(-14.0));
    assert_eq!(legacy_diff.true_peak_dbtp, Some(-1.5));
    assert_eq!(legacy_diff.clipped_samples, 0);
    assert_eq!(legacy_diff.base_integrated_lufs, None);
    assert_eq!(legacy_diff.base_true_peak_dbtp, None);
    assert_eq!(legacy_diff.low_end_masking_count, 0);
    assert_eq!(legacy_diff.low_end_masking_summary, None);
    assert!(legacy_diff.clipping_tracks.is_empty());
    assert!(legacy_diff.masking_tracks.is_empty());
    assert!(!legacy_diff.has_peak_warning());
    assert!(!legacy_diff.has_low_end_masking());

    // `update_preview_acoustic_update_if_active` also works when preview is active and rejects invalid input.
    assert!(
        backend
            .update_preview_acoustic_update_if_active(invalid_update)
            .is_err()
    );
    let clean_update = PreviewAcousticUpdate {
        integrated_lufs: Some(-13.8),
        true_peak_dbtp: Some(-1.2),
        base_integrated_lufs: Some(-14.1),
        base_true_peak_dbtp: Some(-1.3),
        ..PreviewAcousticUpdate::default()
    };
    assert!(backend.update_preview_acoustic_update_if_active(clean_update)?);
    let final_diff = backend
        .snapshot()
        .pending_diff
        .ok_or("missing final diff")?;
    assert_eq!(final_diff.base_integrated_lufs, Some(-14.1));
    assert_eq!(final_diff.base_true_peak_dbtp, Some(-1.3));

    Ok(())
}

#[test]
fn preview_and_base_states_and_revision_tied_acoustic_alert_cache_lifecycle()
-> Result<(), Box<dyn std::error::Error>> {
    let demo = build_demo_core_rack_session(DEFAULT_SAMPLE_RATE)?;
    let bass_id = TrackId::new("trk_bass")?;
    let keys_id = TrackId::new("trk_keys")?;
    let (update, alerts) = sample_acoustic_update_and_alerts()?;

    let backend = SessionBackend::new(demo);

    // 1. Without a preview branch, `preview_and_base_states` returns `(base, None, rev, false)`.
    let (active_no_prev, base_no_prev, rev0, has_prev0) = backend.preview_and_base_states();
    assert!(!has_prev0);
    assert!(base_no_prev.is_none());
    assert_eq!(active_no_prev, backend.base_state());
    assert_eq!(rev0, backend.snapshot().revision_id);
    assert!(backend.latest_acoustic_alerts().is_empty());

    // Recording alerts without a preview caches them at `rev0` without advancing revision.
    let recorded_base = backend.record_acoustic_analysis_result(rev0, None, alerts.clone())?;
    assert!(recorded_base);
    assert_eq!(backend.snapshot().revision_id, rev0);
    assert_eq!(backend.latest_acoustic_alerts(), alerts);

    // Non-mutating commands (SendLiveMidi / SetAcpHarness) keep revision and cached alerts intact.
    backend.send_command(ProjectCommand::SendLiveMidi {
        target_track_id: Some(keys_id.clone()),
        message: LiveMidiMessage::note_on(MidiChannel::CH1, Pitch::MIDDLE_C, 100)?,
        source: LiveMidiSource::ComputerKeyboard,
    })?;
    backend.send_command(ProjectCommand::SetAcpHarness(AcpHarnessKind::Codex))?;
    assert_eq!(backend.latest_acoustic_alerts(), alerts);

    // Direct `send_command` mutation invalidates cached alerts.
    backend.send_command(ProjectCommand::SetTrackGainDb {
        track_id: keys_id.clone(),
        gain_db: -5.0,
    })?;
    assert!(backend.latest_acoustic_alerts().is_empty());

    // Stale `expected_revision` (rev0) is ignored cleanly (`Ok(false)`).
    let stale_recorded = backend.record_acoustic_analysis_result(rev0, None, alerts.clone())?;
    assert!(!stale_recorded);
    assert!(backend.latest_acoustic_alerts().is_empty());

    // 2. Enter preview branch and flip A/B slot to OriginalA: `preview_and_base_states` still
    // captures `(preview_state, Some(base_state), rev, true)`.
    let _ = backend.apply_preview_mutation(
        CrewRole::Mixer,
        McpToolId::MixerSetStrips,
        None,
        |state| {
            let next_state = state.with_track_gain_db(&bass_id, 3.0)?;
            Ok(PreviewMutationPlan {
                next_state,
                summary: "Boost bass +3dB".to_owned(),
                target: ActionPillTarget::default().with_track(bass_id.clone()),
                staged_rel_path: None,
                output: (),
            })
        },
    )?;
    backend.send_command(ProjectCommand::SetAbSlot(AbSlot::OriginalA))?;

    let (preview_s, base_s_opt, rev_prev, has_prev1) = backend.preview_and_base_states();
    assert!(has_prev1);
    let base_s = base_s_opt.ok_or("expected Some(base_state) when preview is active")?;
    assert_eq!(
        preview_s
            .track(&bass_id)
            .ok_or("missing preview bass")?
            .gain_db,
        3.0
    );
    assert_ne!(
        base_s.track(&bass_id).ok_or("missing base bass")?.gain_db,
        3.0
    );

    // 3. Atomic `record_acoustic_analysis_result` applies `PreviewAcousticUpdate`, advances
    // revision to `new_rev`, broadcasts `SnapshotUpdated`, and binds alerts to `new_rev`.
    let rx = backend.subscribe_events();
    let _ = rx.try_recv();

    let applied =
        backend.record_acoustic_analysis_result(rev_prev, Some(update.clone()), alerts.clone())?;
    assert!(applied);
    let snap_after = backend.snapshot();
    assert!(snap_after.revision_id > rev_prev);
    assert_eq!(backend.latest_acoustic_alerts(), alerts);
    let diff_after = snap_after
        .pending_diff
        .as_ref()
        .ok_or("missing pending_diff")?;
    assert_eq!(diff_after.integrated_lufs, Some(-10.4));
    assert_eq!(diff_after.base_integrated_lufs, Some(-13.2));
    assert_eq!(diff_after.low_end_masking_count, 1);

    let mut saw_broadcast = false;
    while let Ok(ev) = rx.try_recv() {
        if let BackendEvent::SnapshotUpdated(s) = ev
            && s.revision_id == snap_after.revision_id
        {
            saw_broadcast = true;
        }
    }
    assert!(saw_broadcast);

    // Concurrent-mutation protection: another preview mutation advances revision; a late result
    // targeting `rev_prev` MUST NOT overwrite the newer state or cache stale alerts.
    let _ = backend.apply_preview_mutation(
        CrewRole::Mixer,
        McpToolId::MixerSetStrips,
        None,
        |state| {
            let next_state = state.with_track_gain_db(&bass_id, -3.0)?;
            Ok(PreviewMutationPlan {
                next_state,
                summary: "Tame bass to -3dB".to_owned(),
                target: ActionPillTarget::default().with_track(bass_id.clone()),
                staged_rel_path: None,
                output: (),
            })
        },
    )?;
    assert!(
        backend.latest_acoustic_alerts().is_empty(),
        "apply_preview_mutation must invalidate cached alerts"
    );
    let rev_after_fix = backend.snapshot().revision_id;
    let stale_preview_apply =
        backend.record_acoustic_analysis_result(rev_prev, Some(update.clone()), alerts.clone())?;
    assert!(!stale_preview_apply);
    assert_eq!(backend.snapshot().revision_id, rev_after_fix);
    assert!(backend.latest_acoustic_alerts().is_empty());

    // 4. `RevertPreview` invalidates alerts cached for the preview revision.
    backend.set_latest_acoustic_alerts_for_current_revision(alerts.clone());
    assert_eq!(backend.latest_acoustic_alerts(), alerts);
    backend.send_command(ProjectCommand::RevertPreview)?;
    assert!(backend.latest_acoustic_alerts().is_empty());

    // 5. `AcceptPreview` invalidates alerts cached for the preview revision.
    backend.send_command(ProjectCommand::BeginPreview {
        summary: "Accept test".to_owned(),
    })?;
    backend.set_latest_acoustic_alerts_for_current_revision(alerts.clone());
    assert_eq!(backend.latest_acoustic_alerts(), alerts);
    backend.send_command(ProjectCommand::AcceptPreview)?;
    assert!(backend.latest_acoustic_alerts().is_empty());

    // 6. `Undo` and `Redo` each invalidate cached alerts.
    backend.set_latest_acoustic_alerts_for_current_revision(alerts.clone());
    assert_eq!(backend.latest_acoustic_alerts(), alerts);
    backend.send_command(ProjectCommand::Undo)?;
    assert!(backend.latest_acoustic_alerts().is_empty());

    backend.set_latest_acoustic_alerts_for_current_revision(alerts.clone());
    assert_eq!(backend.latest_acoustic_alerts(), alerts);
    backend.send_command(ProjectCommand::Redo)?;
    assert!(backend.latest_acoustic_alerts().is_empty());

    // 7. `ImportMedia` (`commit_imported_audio_clip`) invalidates cached alerts.
    let tmp_media = TempIsorDir::new("alert_invalidation_media");
    fs::create_dir_all(&tmp_media.path)?;
    let wav_path = tmp_media.path.join("kick_sample.wav");
    let audio_buf = DecodedAudioBuffer::new_stereo(
        DEFAULT_SAMPLE_RATE,
        vec![0.25_f32; 512],
        vec![0.25_f32; 512],
    )?;
    let wav_bytes = encode_decoded_buffer_wav_f32(&audio_buf)?;
    fs::write(&wav_path, wav_bytes)?;

    backend.set_latest_acoustic_alerts_for_current_revision(alerts.clone());
    assert_eq!(backend.latest_acoustic_alerts(), alerts);
    backend.send_command(ProjectCommand::ImportMedia(ImportJob::new(
        JobId::new(1),
        wav_path,
        None,
        Tick::ZERO,
    )?))?;
    assert!(
        backend.latest_acoustic_alerts().is_empty(),
        "ImportMedia commit_imported_audio_clip must invalidate cached alerts"
    );

    // 8. `OpenProject` invalidates cached alerts.
    let tmp_proj = TempIsorDir::new("alert_invalidation_open");
    save_isor_folder(&tmp_proj.path, &backend.base_state())?;
    backend.set_latest_acoustic_alerts_for_current_revision(alerts.clone());
    assert_eq!(backend.latest_acoustic_alerts(), alerts);
    backend.send_command(ProjectCommand::OpenProject {
        path: tmp_proj.path.clone(),
    })?;
    assert!(
        backend.latest_acoustic_alerts().is_empty(),
        "OpenProject must invalidate cached alerts"
    );

    // 9. Malformed alert or malformed PreviewAcousticUpdate is rejected before mutating state.
    let current_rev = backend.snapshot().revision_id;
    let bad_alert = SieveAcousticAlert {
        kind: "   ".to_owned(),
        band_hz: None,
        tracks: vec![],
        bars: None,
        suggestion: "bad".to_owned(),
    };
    assert!(
        backend
            .record_acoustic_analysis_result(current_rev, None, vec![bad_alert])
            .is_err()
    );
    assert!(backend.latest_acoustic_alerts().is_empty());

    Ok(())
}
