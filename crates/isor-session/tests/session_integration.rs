use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll, Waker};

use isor_core::{
    BarBeat, CoreError, DEFAULT_PPQ, DEFAULT_SAMPLE_RATE, PitchClass, RevisionId, SamplePos, Scale,
    ScaleMode, SectionId, TimeSignature, TrackId,
};
use isor_protocol::{
    ASSETS_DIR, AbSlot, BackendEvent, CACHE_DIR, ChordEvent, CrewChatRequest, CrewRole,
    DEFAULT_EVENT_CHANNEL_CAPACITY, DEFAULT_MAX_UNDO_DEPTH, FormatError, LoopRange,
    MIXER_TOML_FILE, MasterBusSnapshot, MasterBusTomlDto, MixerStripTomlDto, MixerTomlDto,
    ProjectCommand, ProtocolError, RACKS_DIR, SCORES_DIR, SESSION_TOML_FILE, SessionViewSnapshot,
    SidechainRoute, SongSection, StereoPeakRms, StudioBackendHandle, TrackKind, TurnId,
};
use isor_session::{
    SessionBackend, SessionError, SessionState, SessionStore, SessionTelemetry, load_isor_folder,
    save_isor_folder,
};

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempIsorDir {
    root: PathBuf,
}

impl TempIsorDir {
    fn new(label: &str) -> Result<Self, std::io::Error> {
        let pid = std::process::id();
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("isor_session_test_{label}_{pid}_{seq}"));
        if root.exists() {
            fs::remove_dir_all(&root)?;
        }
        fs::create_dir_all(&root)?;
        Ok(Self { root })
    }

    fn isor_path(&self, bundle_name: &str) -> PathBuf {
        self.root.join(bundle_name)
    }
}

impl Drop for TempIsorDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn poll_ready<F: Future>(fut: F) -> Option<F::Output> {
    let mut pinned = pin!(fut);
    let mut cx = Context::from_waker(Waker::noop());
    match pinned.as_mut().poll(&mut cx) {
        Poll::Ready(val) => Some(val),
        Poll::Pending => None,
    }
}

fn assert_isor_subdirs_exist(project_dir: &Path) {
    for subdir in [SCORES_DIR, RACKS_DIR, ASSETS_DIR, CACHE_DIR] {
        assert!(
            project_dir.join(subdir).is_dir(),
            "expected canonical subdirectory '{subdir}' inside {}",
            project_dir.display()
        );
    }
}

#[test]
fn isor_folder_save_load_save_round_trip_has_zero_byte_drift() -> Result<(), Box<dyn std::error::Error>>
{
    let tmp = TempIsorDir::new("roundtrip")?;
    let dir_a = tmp.isor_path("midnight_lofi.isor");
    let dir_b = tmp.isor_path("midnight_lofi_reexport.isor");

    let drums_id = TrackId::new("trk_drums")?;
    let bass_id = TrackId::new("trk_bass")?;
    let rhodes_id = TrackId::new("trk_rhodes")?;

    // Construct a rich session including unrounded float inputs, out-of-order sections & chords,
    // HPF filters, and sidechain routing to verify canonical normalization + 0-byte-drift I/O.
    let state = SessionState::default()
        .with_title("  Midnight Lo-Fi Study  ")?
        .with_bpm(86.254)?
        .with_time_signature(TimeSignature::new(4, 4)?)?
        .with_scale(Scale::new(PitchClass::F, ScaleMode::Aeolian, true))
        .with_master_gain_db(-0.504)?
        .with_master_limiter_ceiling_dbtp(-1.004)?
        .with_added_track(
            drums_id.clone(),
            "BoomBap Kit",
            TrackKind::Midi,
            Some("percussion"),
        )?
        .with_added_track(
            bass_id.clone(),
            "Sub Bass",
            TrackKind::Midi,
            Some("E1..G2"),
        )?
        .with_added_track(
            rhodes_id.clone(),
            "Warm Rhodes",
            TrackKind::Audio,
            None,
        )?
        .with_track_gain_db(&drums_id, -2.504)?
        .with_track_hpf_hz(&drums_id, Some(28.004))?
        .with_track_gain_db(&bass_id, -3.25)?
        .with_track_pan(&bass_id, -0.0)?
        .with_track_sidechain(
            &bass_id,
            Some(SidechainRoute::new(drums_id.clone(), -4.504, 135.004)?),
        )?
        .with_track_gain_db(&rhodes_id, -4.75)?
        .with_track_pan(&rhodes_id, -0.15)?
        .with_track_hpf_hz(&rhodes_id, Some(140.0))?
        .with_track_mute(&rhodes_id, false)?
        .with_track_solo(&drums_id, true)?
        // Insert sections out of bar order -> canonicalized to [Intro (1..5), Verse (5..13)]
        .with_added_section(SongSection::new(
            SectionId::new("sec_verse")?,
            "Verse 1",
            5,
            8,
            "#56A3A6",
        )?)?
        .with_added_section(SongSection::new(
            SectionId::new("sec_intro")?,
            "Intro",
            1,
            4,
            "#4F6D7A",
        )?)?
        // Insert chords out of position order -> canonicalized to [1.1, 3.1, 5.1, 5.3.240]
        .with_chord_event(ChordEvent::parse_wire("5.3.240: C7b9")?)?
        .with_chord_event(ChordEvent::parse_wire("3.1: DbMaj7")?)?
        .with_chord_event(ChordEvent::parse_wire("1.1: Fm9")?)?
        .with_chord_event(ChordEvent::parse_wire("5.1: Bbm7")?)?;

    save_isor_folder(&dir_a, &state)?;
    assert_isor_subdirs_exist(&dir_a);

    // Ensure no leftover atomic temp files remain in the bundle directory.
    for entry in fs::read_dir(&dir_a)? {
        let entry = entry?;
        let file_name = entry.file_name();
        let name_str = file_name.to_string_lossy();
        assert!(
            !name_str.contains(".tmp."),
            "unexpected leftover temp file: {name_str}"
        );
    }

    let session_bytes_1 = fs::read(dir_a.join(SESSION_TOML_FILE))?;
    let mixer_bytes_1 = fs::read(dir_a.join(MIXER_TOML_FILE))?;

    let loaded_1 = load_isor_folder(&dir_a, DEFAULT_SAMPLE_RATE)?;
    assert_eq!(loaded_1, state);

    save_isor_folder(&dir_b, &loaded_1)?;
    assert_isor_subdirs_exist(&dir_b);

    let session_bytes_2 = fs::read(dir_b.join(SESSION_TOML_FILE))?;
    let mixer_bytes_2 = fs::read(dir_b.join(MIXER_TOML_FILE))?;

    assert_eq!(
        session_bytes_1, session_bytes_2,
        "session.toml drifted across save -> load -> save"
    );
    assert_eq!(
        mixer_bytes_1, mixer_bytes_2,
        "mixer.toml drifted across save -> load -> save"
    );

    // Overwriting existing `.isor/` in place also produces 0-byte-drift and leaves zero temp files.
    save_isor_folder(&dir_a, &loaded_1)?;
    assert_eq!(session_bytes_1, fs::read(dir_a.join(SESSION_TOML_FILE))?);
    assert_eq!(mixer_bytes_1, fs::read(dir_a.join(MIXER_TOML_FILE))?);

    Ok(())
}

#[test]
fn serde_and_toml_deserialization_enforce_session_state_invariants() -> Result<(), Box<dyn std::error::Error>>
{
    // 1. SessionState `#[serde(try_from)]` rejects invalid BPM and dangling sidechains via TOML/Serde.
    let bad_bpm_state = r#"
title = "Invalid BPM"
bpm = 0.0
time_signature = [4, 4]
ppq = 960
sample_rate = 48000

[scale]
root = "C"
mode = "ionian"
scale_lock = true

[master]
gain_db = 0.0
limiter_ceiling_dbtp = -1.0
"#;
    assert!(toml::from_str::<SessionState>(bad_bpm_state).is_err());

    let dangling_sidechain_state = r#"
title = "Dangling Sidechain"
bpm = 120.0
time_signature = [4, 4]
ppq = 960

[scale]
root = "C"
mode = "ionian"
scale_lock = false

[master]
gain_db = 0.0
limiter_ceiling_dbtp = -1.0

[[tracks]]
id = "trk_bass"
name = "Bass"
kind = "midi"
gain_db = 0.0
pan = 0.0
mute = false
solo = false
sidechain = { source_track_id = "trk_missing", amount_db = -6.0, release_ms = 120.0 }
"#;
    assert!(toml::from_str::<SessionState>(dangling_sidechain_state).is_err());

    // 2. SessionState::from_toml_dtos rejects orphan mixer strips referencing unknown tracks.
    let session_dto = SessionState::default().to_toml_dtos()?.0;
    let orphan_mixer = MixerTomlDto::new(
        MasterBusTomlDto::from_snapshot(MasterBusSnapshot::default())?,
        vec![MixerStripTomlDto::new(
            TrackId::new("trk_ghost")?,
            0.0,
            0.0,
            false,
            false,
            None,
            None,
        )?],
    )?;
    let err = SessionState::from_toml_dtos(session_dto, orphan_mixer, DEFAULT_SAMPLE_RATE);
    assert!(matches!(
        err,
        Err(SessionError::UnknownMixerStripTrack { ref track_id }) if track_id.as_str() == "trk_ghost"
    ));

    Ok(())
}

#[test]
fn structural_sharing_preserves_untouched_arc_pointers() -> Result<(), ProtocolError> {
    let drums_id = TrackId::new("trk_drums")?;
    let bass_id = TrackId::new("trk_bass")?;
    let keys_id = TrackId::new("trk_keys")?;

    let initial = SessionState::default()
        .with_added_track(drums_id.clone(), "Drums", TrackKind::Midi, None)?
        .with_added_track(bass_id.clone(), "Bass", TrackKind::Midi, None)?
        .with_added_track(keys_id.clone(), "Keys", TrackKind::Midi, None)?
        .with_added_section(SongSection::new(
            SectionId::new("sec_a")?,
            "Intro",
            1,
            4,
            "#336699",
        )?)?
        .with_chord_event(ChordEvent::parse_wire("1.1: Cm9")?)?;

    let backend = SessionBackend::new(initial);
    let snap_before = backend.snapshot();
    let state_before = backend.base_state();

    // Mutate ONLY `trk_bass` gain, pan, HPF, and solo.
    backend.send_command(ProjectCommand::SetTrackGainDb {
        track_id: bass_id.clone(),
        gain_db: -5.25,
    })?;
    backend.send_command(ProjectCommand::SetTrackPan {
        track_id: bass_id.clone(),
        pan: 0.20,
    })?;
    backend.send_command(ProjectCommand::SetTrackHpfHz {
        track_id: bass_id.clone(),
        hpf_hz: Some(45.0),
    })?;
    backend.send_command(ProjectCommand::SetTrackSolo {
        track_id: bass_id.clone(),
        solo: true,
    })?;

    let snap_after = backend.snapshot();
    let state_after = backend.base_state();

    // Untouched tracks (`trk_drums` at 0 and `trk_keys` at 2) share the exact `Arc<TrackState>` allocation.
    assert!(Arc::ptr_eq(&snap_before.tracks[0], &snap_after.tracks[0]));
    assert!(!Arc::ptr_eq(&snap_before.tracks[1], &snap_after.tracks[1]));
    assert!(Arc::ptr_eq(&snap_before.tracks[2], &snap_after.tracks[2]));

    // Untouched arrangement sections, chord strip, title, and tempo map also preserve `Arc::ptr_eq`.
    assert!(Arc::ptr_eq(&snap_before.sections, &snap_after.sections));
    assert!(Arc::ptr_eq(&snap_before.chords, &snap_after.chords));
    assert!(Arc::ptr_eq(
        &snap_before.transport.title,
        &snap_after.transport.title
    ));
    assert!(Arc::ptr_eq(
        state_before.tempo_map(),
        state_after.tempo_map()
    ));

    // Route Bass sidechain from Drums, keep Keys independent, then remove Drums:
    // Bass is cloned to clear its dangling sidechain, while Keys still preserves `Arc::ptr_eq`!
    backend.send_command(ProjectCommand::SetTrackSidechain {
        track_id: bass_id,
        sidechain: Some(SidechainRoute::new(drums_id.clone(), -6.0, 120.0)?),
    })?;
    let keys_before_remove = Arc::clone(&backend.snapshot().tracks[2]);
    backend.send_command(ProjectCommand::RemoveTrack { track_id: drums_id })?;

    let snap_removed = backend.snapshot();
    assert_eq!(snap_removed.tracks.len(), 2);
    assert!(snap_removed.tracks[0].sidechain.is_none());
    assert!(Arc::ptr_eq(&keys_before_remove, &snap_removed.tracks[1]));

    Ok(())
}

#[test]
fn bounded_undo_redo_and_preview_branch_accept_revert_semantics() -> Result<(), ProtocolError> {
    let mut store = SessionStore::new(SessionState::default());
    assert_eq!(store.max_undo_depth(), DEFAULT_MAX_UNDO_DEPTH);

    // 1. Overflow `DEFAULT_MAX_UNDO_DEPTH` (256) by applying 280 base mutations.
    let total_steps: usize = DEFAULT_MAX_UNDO_DEPTH + 24;
    for step in 1..=total_steps {
        let bpm = 60.0 + (step as f64) * 0.5;
        let _ = store.apply_command(ProjectCommand::SetBpm(bpm))?;
    }
    assert_eq!(store.undo_depth(), DEFAULT_MAX_UNDO_DEPTH);
    assert!(store.can_undo());
    assert!(!store.can_redo());

    let latest_bpm = store.active_state().bpm();
    // Oldest retained undo state corresponds to step `24` (`60.0 + 24 * 0.5 = 72.0`).
    let expected_oldest_retained_bpm = 60.0 + 24.0 * 0.5;

    for _ in 0..DEFAULT_MAX_UNDO_DEPTH {
        let _ = store.apply_command(ProjectCommand::Undo)?;
    }
    assert!(!store.can_undo());
    assert_eq!(store.undo_depth(), 0);
    assert_eq!(store.redo_depth(), DEFAULT_MAX_UNDO_DEPTH);
    assert_eq!(store.active_state().bpm(), expected_oldest_retained_bpm);

    // Extra Undo at bottom of stack is a safe no-op.
    let _ = store.apply_command(ProjectCommand::Undo)?;
    assert_eq!(store.active_state().bpm(), expected_oldest_retained_bpm);

    // Redo all 256 steps back to `latest_bpm`.
    for _ in 0..DEFAULT_MAX_UNDO_DEPTH {
        let _ = store.apply_command(ProjectCommand::Redo)?;
    }
    assert!(!store.can_redo());
    assert_eq!(store.undo_depth(), DEFAULT_MAX_UNDO_DEPTH);
    assert_eq!(store.active_state().bpm(), latest_bpm);

    // 2. PreviewBranch lifecycle: BeginPreview -> Edit -> SetAbSlot / ToggleAbSlot -> RevertPreview.
    let mut preview_store = SessionStore::new(SessionState::default());
    let _ = preview_store.apply_command(ProjectCommand::SetTitle("Base Arrangement".to_owned()))?;
    let _ = preview_store.apply_command(ProjectCommand::SetBpm(94.0))?;
    assert_eq!(preview_store.undo_depth(), 2);

    let snap_preview_start = preview_store.apply_command(ProjectCommand::BeginPreview {
        summary: "  Lush Neo-Soul Reharmonization  ".to_owned(),
    })?;
    assert!(snap_preview_start.has_pending_preview);
    assert_eq!(snap_preview_start.active_ab_slot, AbSlot::PreviewB);
    assert_eq!(
        snap_preview_start
            .pending_diff
            .as_ref()
            .map(|d| d.summary.as_ref()),
        Some("Lush Neo-Soul Reharmonization")
    );

    let synth_id = TrackId::new("trk_poly")?;
    let _ = preview_store.apply_command(ProjectCommand::SetBpm(82.0))?;
    let _ = preview_store.apply_command(ProjectCommand::AddTrack {
        track_id: synth_id,
        name: "Juno Pad".to_owned(),
        kind: TrackKind::Midi,
        register_hint: Some("C3..G5".to_owned()),
    })?;

    // Mutations inside PreviewB must NOT push onto `undo_stack`.
    assert_eq!(preview_store.undo_depth(), 2);
    assert_eq!(preview_store.snapshot().transport.bpm, 82.0);
    assert_eq!(preview_store.snapshot().tracks.len(), 1);

    // Switch to OriginalA via SetAbSlot, then back to PreviewB via ToggleAbSlot.
    let snap_slot_a = preview_store.apply_command(ProjectCommand::SetAbSlot(AbSlot::OriginalA))?;
    assert!(snap_slot_a.has_pending_preview);
    assert_eq!(snap_slot_a.active_ab_slot, AbSlot::OriginalA);
    assert_eq!(snap_slot_a.transport.bpm, 94.0);
    assert_eq!(snap_slot_a.tracks.len(), 0);

    let snap_slot_b = preview_store.apply_command(ProjectCommand::ToggleAbSlot)?;
    assert_eq!(snap_slot_b.active_ab_slot, AbSlot::PreviewB);
    assert_eq!(snap_slot_b.transport.bpm, 82.0);
    assert_eq!(snap_slot_b.tracks.len(), 1);

    // RevertPreview discards PreviewB while leaving `undo_stack` untouched (`depth == 2`).
    let snap_reverted = preview_store.apply_command(ProjectCommand::RevertPreview)?;
    assert!(!snap_reverted.has_pending_preview);
    assert!(snap_reverted.pending_diff.is_none());
    assert_eq!(snap_reverted.active_ab_slot, AbSlot::OriginalA);
    assert_eq!(snap_reverted.transport.bpm, 94.0);
    assert_eq!(snap_reverted.tracks.len(), 0);
    assert_eq!(preview_store.undo_depth(), 2);

    // Undo once so `redo_stack` has an entry (`94.0` -> `120.0`, `redo_depth == 1`),
    // then verify `AcceptPreview` pushes base (`120.0`) onto `undo_stack` and CLEARS `redo_stack`!
    let _ = preview_store.apply_command(ProjectCommand::Undo)?;
    assert_eq!(preview_store.snapshot().transport.bpm, 120.0);
    assert_eq!(preview_store.undo_depth(), 1);
    assert_eq!(preview_store.redo_depth(), 1);

    let _ = preview_store.apply_command(ProjectCommand::BeginPreview {
        summary: "Commit 108 BPM Groove".to_owned(),
    })?;
    let _ = preview_store.apply_command(ProjectCommand::SetBpm(108.0))?;
    let snap_accepted = preview_store.apply_command(ProjectCommand::AcceptPreview)?;

    assert!(!snap_accepted.has_pending_preview);
    assert_eq!(snap_accepted.active_ab_slot, AbSlot::OriginalA);
    assert_eq!(snap_accepted.transport.bpm, 108.0);
    assert_eq!(preview_store.undo_depth(), 2);
    assert_eq!(preview_store.redo_depth(), 0);
    assert!(!snap_accepted.can_redo);

    // Undoing accepted preview restores pre-preview 120.0 BPM, and Redo restores 108.0 BPM.
    let snap_undo_accept = preview_store.apply_command(ProjectCommand::Undo)?;
    assert_eq!(snap_undo_accept.transport.bpm, 120.0);
    let snap_redo_accept = preview_store.apply_command(ProjectCommand::Redo)?;
    assert_eq!(snap_redo_accept.transport.bpm, 108.0);

    Ok(())
}

#[test]
fn studio_backend_handle_commands_sections_chords_persistence_and_bounded_broadcasts()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempIsorDir::new("backend_handle")?;
    let save_dir = tmp.isor_path("sunset_drive.isor");

    let telemetry = Arc::new(SessionTelemetry::new(DEFAULT_SAMPLE_RATE));
    let backend = SessionBackend::with_config(
        SessionStore::default(),
        DEFAULT_EVENT_CHANNEL_CAPACITY,
        Arc::clone(&telemetry),
    );

    let rx_1 = backend.subscribe_events();
    let rx_2 = backend.subscribe_events();
    assert_eq!(backend.subscriber_count(), 2);

    // Both subscribers immediately receive the initial snapshot (`RevisionId::INITIAL`).
    let init_ev = poll_ready(rx_1.recv());
    assert!(matches!(
        init_ev,
        Some(Ok(BackendEvent::SnapshotUpdated(SessionViewSnapshot {
            revision_id,
            ..
        }))) if revision_id == RevisionId::INITIAL
    ));
    let _ = rx_2.try_recv()?;

    // Transport, scale, loop range, and lock-free telemetry verification.
    backend.send_command(ProjectCommand::SetPlaying(true))?;
    backend.send_command(ProjectCommand::Seek(SamplePos::new(144_000)))?;
    backend.send_command(ProjectCommand::SetTitle("Sunset Drive".to_owned()))?;
    backend.send_command(ProjectCommand::SetBpm(112.5))?;
    backend.send_command(ProjectCommand::SetScale(Scale::new(
        PitchClass::D,
        ScaleMode::Dorian,
        true,
    )))?;
    backend.send_command(ProjectCommand::SetLoopRange(Some(LoopRange::new(
        1, 9, true,
    )?)))?;

    assert_eq!(backend.telemetry().playhead_samples(), 144_000);
    telemetry.set_rt_cpu_load_permille(210);
    telemetry.set_track_meters(&[StereoPeakRms {
        peak_l: 0.82,
        peak_r: 0.79,
        rms_l: 0.41,
        rms_r: 0.40,
    }]);
    let mut meter_buf = [StereoPeakRms::default(); 2];
    backend.telemetry().read_track_meters(&mut meter_buf);
    assert_eq!(backend.telemetry().rt_cpu_load_permille(), 210);
    assert_eq!(meter_buf[0].peak_l, 0.82);
    assert_eq!(meter_buf[1], StereoPeakRms::default());

    // Track CRUD, reordering, sidechain validation, and sidechain cleanup on RemoveTrack.
    let kick_id = TrackId::new("trk_kick")?;
    let pad_id = TrackId::new("trk_pad")?;
    let lead_id = TrackId::new("trk_lead")?;

    backend.send_command(ProjectCommand::AddTrack {
        track_id: kick_id.clone(),
        name: "Analog Kick".to_owned(),
        kind: TrackKind::Midi,
        register_hint: Some("percussion".to_owned()),
    })?;
    backend.send_command(ProjectCommand::AddTrack {
        track_id: pad_id.clone(),
        name: "Warm Pad".to_owned(),
        kind: TrackKind::Midi,
        register_hint: None,
    })?;
    backend.send_command(ProjectCommand::AddTrack {
        track_id: lead_id.clone(),
        name: "Synth Lead".to_owned(),
        kind: TrackKind::Midi,
        register_hint: None,
    })?;

    // Self-sidechain and missing sidechain source are rejected cleanly.
    assert!(matches!(
        backend.send_command(ProjectCommand::SetTrackSidechain {
            track_id: pad_id.clone(),
            sidechain: Some(SidechainRoute::new(pad_id.clone(), -5.0, 120.0)?),
        }),
        Err(ProtocolError::Format(FormatError::SelfSidechain(_)))
    ));
    assert!(matches!(
        backend.send_command(ProjectCommand::SetTrackSidechain {
            track_id: pad_id.clone(),
            sidechain: Some(SidechainRoute::new(TrackId::new("trk_none")?, -5.0, 120.0)?),
        }),
        Err(ProtocolError::NotFound {
            kind: "SidechainSourceTrackId",
            ..
        })
    ));

    backend.send_command(ProjectCommand::SetTrackSidechain {
        track_id: pad_id.clone(),
        sidechain: Some(SidechainRoute::new(kick_id.clone(), -5.0, 150.0)?),
    })?;
    backend.send_command(ProjectCommand::RenameTrack {
        track_id: lead_id.clone(),
        name: " Brass Lead ".to_owned(),
    })?;
    backend.send_command(ProjectCommand::ReorderTrack {
        track_id: lead_id.clone(),
        target_index: 1,
    })?;
    assert_eq!(backend.snapshot().tracks[1].id, lead_id);
    assert_eq!(backend.snapshot().tracks[1].name.as_ref(), "Brass Lead");

    // Non-overlapping sections: sorted automatically; overlaps & u32::MAX overflow spans rejected.
    let sec_chorus = SectionId::new("sec_chorus")?;
    let sec_intro = SectionId::new("sec_intro")?;
    backend.send_command(ProjectCommand::AddSection(SongSection::new(
        sec_chorus.clone(),
        "Chorus",
        9,
        8,
        "#E07A5F",
    )?))?;
    backend.send_command(ProjectCommand::AddSection(SongSection::new(
        sec_intro.clone(),
        "Intro",
        1,
        8,
        "#3D405B",
    )?))?;
    assert_eq!(backend.snapshot().sections[0].id, sec_intro);
    assert_eq!(backend.snapshot().sections[1].id, sec_chorus);

    // Overlapping section [5..9) collides with Intro [1..9).
    let overlap_res = backend.send_command(ProjectCommand::AddSection(SongSection::new(
        SectionId::new("sec_clash")?,
        "Clash",
        5,
        4,
        "#000000",
    )?));
    assert!(matches!(
        overlap_res,
        Err(ProtocolError::Format(FormatError::OverlappingSections { .. }))
    ));

    // Widened u64 bar span overflow (`u32::MAX` + 2) is rejected by SongSection::new.
    assert!(matches!(
        SongSection::new(SectionId::new("sec_overflow")?, "Overflow", u32::MAX, 2, "#111111"),
        Err(FormatError::InvalidSectionSpan { .. })
    ));

    // UpdateSection resizes Intro to 4 bars (`1..5`), then Chorus moves cleanly to `5..13`.
    backend.send_command(ProjectCommand::UpdateSection(SongSection::new(
        sec_intro,
        "Intro Short",
        1,
        4,
        "#3D405B",
    )?))?;
    backend.send_command(ProjectCommand::UpdateSection(SongSection::new(
        sec_chorus,
        "Chorus Early",
        5,
        8,
        "#E07A5F",
    )?))?;
    assert_eq!(backend.snapshot().sections[1].bar_start, 5);

    // Sorted Chords: out-of-order insertion sorts by BarBeat; beat > numerator rejected; replacing in-place works.
    backend.send_command(ProjectCommand::SetChordEvent(ChordEvent::parse_wire(
        "5.1: Gm7",
    )?))?;
    backend.send_command(ProjectCommand::SetChordEvent(ChordEvent::parse_wire(
        "1.1: Dm9",
    )?))?;
    backend.send_command(ProjectCommand::SetChordEvent(ChordEvent::parse_wire(
        "3.4: A7alt",
    )?))?;
    backend.send_command(ProjectCommand::SetChordEvent(ChordEvent::parse_wire(
        "1.1: Dm11",
    )?))?;

    let chords = &backend.snapshot().chords;
    assert_eq!(chords.len(), 3);
    assert_eq!(chords[0].to_wire_string(), "1.1: Dm11");
    assert_eq!(chords[1].to_wire_string(), "3.4: A7alt");
    assert_eq!(chords[2].to_wire_string(), "5.1: Gm7");

    // Switching to 3/4 is rejected while a chord sits on beat 4 (`3.4: A7alt`).
    assert!(matches!(
        backend.send_command(ProjectCommand::SetTimeSignature(TimeSignature::new(3, 4)?)),
        Err(ProtocolError::Core(CoreError::InvalidBarBeat { .. }))
    ));
    backend.send_command(ProjectCommand::RemoveChordEvent {
        position: BarBeat::new(3, 4, 0),
    })?;
    backend.send_command(ProjectCommand::SetTimeSignature(TimeSignature::new(3, 4)?))?;
    assert_eq!(
        backend.snapshot().transport.time_signature,
        TimeSignature::new(3, 4)?
    );

    // SaveProject writes `<name>.isor/`, then mutate in-memory and OpenProject restores saved state!
    backend.send_command(ProjectCommand::SaveProject {
        path: save_dir.clone(),
    })?;
    assert_isor_subdirs_exist(&save_dir);

    // Remove Kick in memory -> Pad's sidechain cleans up automatically.
    backend.send_command(ProjectCommand::RemoveTrack { track_id: kick_id })?;
    assert_eq!(backend.snapshot().tracks.len(), 2);
    assert!(backend.snapshot().tracks[1].sidechain.is_none());

    // OpenProject reloads the saved 3-track project (with Pad sidechain intact) and resets playhead to 0.
    backend.send_command(ProjectCommand::OpenProject {
        path: save_dir.clone(),
    })?;
    let reopened = backend.snapshot();
    assert_eq!(reopened.tracks.len(), 3);
    assert!(reopened.tracks[2].sidechain.is_some());
    assert!(!reopened.transport.is_playing);
    assert_eq!(backend.telemetry().playhead_samples(), 0);
    assert!(!reopened.can_undo);

    // SessionBackend::open convenience constructor loads identical state.
    let direct_opened = SessionBackend::open(&save_dir, DEFAULT_SAMPLE_RATE)?;
    assert_eq!(direct_opened.base_state(), backend.base_state());

    // Drop `rx_2` and verify subscriber pruning + bounded ring-buffer oldest-eviction (`force_send`).
    drop(rx_2);
    let total_burst = DEFAULT_EVENT_CHANNEL_CAPACITY + 40;
    for i in 0..total_burst {
        let bpm = 90.0 + (i as f64) * 0.5;
        backend.send_command(ProjectCommand::SetBpm(bpm))?;
    }
    assert_eq!(backend.subscriber_count(), 1);

    // Drain `rx_1`: revisions must be strictly monotonic and the final item must match
    // `backend.snapshot()` (oldest stale snapshots evicted, zero tail-drop).
    let mut prev_rev: Option<RevisionId> = None;
    let mut last_drained_snap: Option<SessionViewSnapshot> = None;
    let mut drained_count = 0usize;
    while let Ok(ev) = rx_1.try_recv() {
        if let BackendEvent::SnapshotUpdated(snap) = ev {
            if let Some(prev) = prev_rev {
                assert!(snap.revision_id.as_u64() > prev.as_u64());
            }
            prev_rev = Some(snap.revision_id);
            last_drained_snap = Some(snap);
            drained_count += 1;
        }
    }
    assert_eq!(drained_count, DEFAULT_EVENT_CHANNEL_CAPACITY);
    let expected_post_burst = backend.snapshot();
    assert_eq!(
        last_drained_snap.as_ref().map(|s| s.revision_id),
        Some(expected_post_burst.revision_id)
    );
    assert_eq!(last_drained_snap.as_ref(), Some(&expected_post_burst));

    // Now that `rx_1` has room again, `submit_chat_turn` and `SetMasterGainDb` deliver immediately.
    let turn_id = backend.submit_chat_turn(CrewChatRequest {
        prompt: "Tighten low-end masking between kick and pad".to_owned(),
        explicit_target: Some(CrewRole::Mixer),
    })?;
    assert_eq!(turn_id, TurnId(1));
    assert_eq!(
        poll_ready(rx_1.recv()),
        Some(Ok(BackendEvent::TurnStarted {
            turn_id: TurnId(1),
            role: CrewRole::Mixer,
        }))
    );

    backend.send_command(ProjectCommand::SetMasterGainDb(-1.5))?;
    let final_ev = poll_ready(rx_1.recv());
    assert!(matches!(
        final_ev,
        Some(Ok(BackendEvent::SnapshotUpdated(ref s))) if s.master.gain_db == -1.5
    ));

    let _ = DEFAULT_PPQ;
    Ok(())
}

#[test]
fn undo_and_redo_are_blocked_during_pending_preview_without_mutating_history()
-> Result<(), ProtocolError> {
    let mut store = SessionStore::new(SessionState::default());

    // Build non-empty `undo_stack` (depth = 2) and non-empty `redo_stack` (depth = 1).
    let _ = store.apply_command(ProjectCommand::SetTitle("Session Alpha".to_owned()))?;
    let _ = store.apply_command(ProjectCommand::SetBpm(96.0))?;
    let _ = store.apply_command(ProjectCommand::SetBpm(104.0))?;
    let pre_preview_snap = store.apply_command(ProjectCommand::Undo)?;
    assert_eq!(pre_preview_snap.transport.bpm, 96.0);
    assert_eq!(store.undo_depth(), 2);
    assert_eq!(store.redo_depth(), 1);
    assert!(pre_preview_snap.can_undo);
    assert!(pre_preview_snap.can_redo);

    // Enter PreviewBranch and apply a PreviewB edit.
    let preview_start = store.apply_command(ProjectCommand::BeginPreview {
        summary: "Crew Groove Variation".to_owned(),
    })?;
    assert!(preview_start.has_pending_preview);
    assert!(!preview_start.can_undo);
    assert!(!preview_start.can_redo);
    assert!(!store.can_undo());
    assert!(!store.can_redo());

    let preview_edited = store.apply_command(ProjectCommand::SetBpm(128.0))?;
    assert!(preview_edited.has_pending_preview);
    assert!(!preview_edited.can_undo);
    assert!(!preview_edited.can_redo);

    let base_before = store.base_state().clone();
    let preview_before = store.preview_branch().cloned();
    let rev_before = store.revision_id();

    // Both Undo and Redo must fail with InvalidCommand while viewing PreviewB.
    assert!(matches!(
        store.apply_command(ProjectCommand::Undo),
        Err(ProtocolError::InvalidCommand(_))
    ));
    assert!(matches!(
        store.apply_command(ProjectCommand::Redo),
        Err(ProtocolError::InvalidCommand(_))
    ));
    assert_eq!(store.revision_id(), rev_before);
    assert_eq!(store.base_state(), &base_before);
    assert_eq!(store.preview_branch(), preview_before.as_ref());
    assert_eq!(store.undo_depth(), 2);
    assert_eq!(store.redo_depth(), 1);

    // Switching A/B slot to OriginalA while preview is still pending keeps Undo/Redo disabled & blocked.
    let slot_a_snap = store.apply_command(ProjectCommand::SetAbSlot(AbSlot::OriginalA))?;
    assert!(slot_a_snap.has_pending_preview);
    assert!(!slot_a_snap.can_undo);
    assert!(!slot_a_snap.can_redo);
    let rev_slot_a = store.revision_id();

    assert!(matches!(
        store.apply_command(ProjectCommand::Undo),
        Err(ProtocolError::InvalidCommand(_))
    ));
    assert!(matches!(
        store.apply_command(ProjectCommand::Redo),
        Err(ProtocolError::InvalidCommand(_))
    ));
    assert_eq!(store.revision_id(), rev_slot_a);
    assert_eq!(store.base_state(), &base_before);
    assert_eq!(store.preview_branch(), preview_before.as_ref());
    assert_eq!(store.undo_depth(), 2);
    assert_eq!(store.redo_depth(), 1);

    // RevertPreview restores clean access to pre-preview undo_stack (2) and redo_stack (1).
    let reverted = store.apply_command(ProjectCommand::RevertPreview)?;
    assert!(!reverted.has_pending_preview);
    assert_eq!(reverted.transport.bpm, 96.0);
    assert!(reverted.can_undo);
    assert!(reverted.can_redo);
    assert_eq!(store.undo_depth(), 2);
    assert_eq!(store.redo_depth(), 1);

    let redone = store.apply_command(ProjectCommand::Redo)?;
    assert_eq!(redone.transport.bpm, 104.0);
    let undone_again = store.apply_command(ProjectCommand::Undo)?;
    assert_eq!(undone_again.transport.bpm, 96.0);

    // Also verify via SessionBackend + AcceptPreview history preservation.
    let backend = SessionBackend::from_store(store);
    let rx = backend.subscribe_events();
    let _ = rx.try_recv(); // drain initial snapshot

    backend.send_command(ProjectCommand::BeginPreview {
        summary: "Crew Bassline 110 BPM".to_owned(),
    })?;
    backend.send_command(ProjectCommand::SetBpm(110.0))?;
    while rx.try_recv().is_ok() {}

    assert!(!backend.snapshot().can_undo);
    assert!(!backend.snapshot().can_redo);
    assert!(matches!(
        backend.send_command(ProjectCommand::Undo),
        Err(ProtocolError::InvalidCommand(_))
    ));
    assert!(matches!(
        backend.send_command(ProjectCommand::Redo),
        Err(ProtocolError::InvalidCommand(_))
    ));
    // Rejected commands must not emit spurious SnapshotUpdated broadcasts.
    assert!(rx.try_recv().is_err());

    backend.send_command(ProjectCommand::AcceptPreview)?;
    let accepted = backend.snapshot();
    assert!(!accepted.has_pending_preview);
    assert_eq!(accepted.transport.bpm, 110.0);
    assert!(accepted.can_undo);
    assert!(!accepted.can_redo);

    // Full undo chain after AcceptPreview unwinds cleanly: 110.0 -> 96.0 -> 120.0 (Alpha) -> 120.0 (Untitled).
    backend.send_command(ProjectCommand::Undo)?;
    assert_eq!(backend.snapshot().transport.bpm, 96.0);
    backend.send_command(ProjectCommand::Undo)?;
    assert_eq!(backend.snapshot().transport.bpm, 120.0);
    assert_eq!(backend.snapshot().transport.title.as_ref(), "Session Alpha");
    backend.send_command(ProjectCommand::Undo)?;
    assert_eq!(
        backend.snapshot().transport.title.as_ref(),
        "Untitled Session"
    );
    assert!(!backend.snapshot().can_undo);
    assert!(backend.snapshot().can_redo);

    Ok(())
}

#[test]
fn concurrent_commands_deliver_strictly_monotonic_revisions_and_retain_latest()
-> Result<(), ProtocolError> {
    let backend = SessionBackend::with_config(
        SessionStore::default(),
        16, // Small bounded capacity to force heavy ring-buffer eviction under contention
        Arc::new(SessionTelemetry::new(DEFAULT_SAMPLE_RATE)),
    );
    let rx = backend.subscribe_events();

    std::thread::scope(|scope| -> Result<(), ProtocolError> {
        let mut handles = Vec::new();
        for worker_idx in 0..4u32 {
            let handle_ref = backend.clone();
            handles.push(scope.spawn(move || -> Result<(), ProtocolError> {
                for step in 0..32u32 {
                    let bpm = 80.0 + f64::from(worker_idx * 32 + step) * 0.5;
                    handle_ref.send_command(ProjectCommand::SetBpm(bpm))?;
                }
                Ok(())
            }));
        }
        for h in handles {
            match h.join() {
                Ok(res) => res?,
                Err(_) => {
                    return Err(ProtocolError::BackendUnavailable(
                        "worker thread panicked".to_owned(),
                    ));
                }
            }
        }
        Ok(())
    })?;

    let mut prev_rev: Option<RevisionId> = None;
    let mut last_snap: Option<SessionViewSnapshot> = None;
    let mut count = 0usize;
    while let Ok(ev) = rx.try_recv() {
        if let BackendEvent::SnapshotUpdated(snap) = ev {
            if let Some(prev) = prev_rev {
                assert!(
                    snap.revision_id.as_u64() > prev.as_u64(),
                    "out-of-order broadcast: {} followed {}",
                    snap.revision_id.as_u64(),
                    prev.as_u64()
                );
            }
            prev_rev = Some(snap.revision_id);
            last_snap = Some(snap);
            count += 1;
        }
    }

    assert_eq!(count, 16);
    let final_snapshot = backend.snapshot();
    assert_eq!(last_snap.as_ref(), Some(&final_snapshot));
    Ok(())
}
