use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use isor_core::{RevisionId, TrackId};
use isor_protocol::{
    AbSlot, BackendEvent, CatalogIndexStatus, CoreInstrumentKind, CoreRackSpec,
    DEFAULT_AUDITION_GAIN_DB, DEFAULT_DRUM_PAD_LABELS, DRUM_PAD_BASE_MIDI_NOTE, DRUM_PAD_COUNT,
    DrumPadBinding, DrumPadTomlDto, FormatError, InstrumentTomlDto, JobId, MockStudioBackend,
    ProjectCommand, ProtocolError, RackInstrumentKind, RackInstrumentSpec, RackTomlDto,
    SampleAuditionState, SampleCatalogQuery, SampleCatalogState, SampleCategory, SampleDragPayload,
    SampleFolderSpec, SampleMatch, SampleSearchMatch, SampleSearchResponse, SessionViewSnapshot,
    SpectralBrightness, StudioBackendHandle, TrackKind, TrackSnapshot, schemars, serde_json,
    validate_sha256_hex,
};

#[test]
fn sample_match_backward_compatible_json_and_acoustic_validation() {
    // Legacy JSON (Slice 06 shape without optional acoustic fields) deserializes cleanly.
    let legacy_json = serde_json::json!({
        "sample_id": "builtin-kick-01",
        "name": "Punchy Kick",
        "path": "/samples/punchy_kick.wav",
        "category": "kick",
        "bpm": 120.0,
        "key": "C",
        "score": 4.25
    });
    let legacy: SampleMatch =
        serde_json::from_value(legacy_json).expect("legacy SampleSearchMatch must deserialize");
    assert_eq!(legacy.parsed_category(), SampleCategory::Kick);
    assert_eq!(legacy.sha256, None);
    assert_eq!(legacy.duration_ms, None);
    assert_eq!(legacy.sample_rate, None);
    assert_eq!(legacy.integrated_lufs, None);
    assert_eq!(legacy.spectral_centroid_hz, None);
    assert_eq!(legacy.crest_factor_db, None);
    assert_eq!(legacy.root_midi_note, None);
    assert!(legacy.tags.is_empty());
    assert_eq!(legacy.spectral_brightness(), None);

    // Full Slice 09 SampleMatch with acoustic metadata normalizes SHA-256 and deduplicates tags.
    let upper_hash = "A1B2C3D4".repeat(8);
    let full = SampleSearchMatch::with_acoustics(
        "cat-hihat-01",
        "Crisp Hi-Hat",
        "/users/samples/crisp_hat.wav",
        Some("hihat".to_owned()),
        None,
        None,
        9.5,
        Some(upper_hash.clone()),
        Some(110),
        Some(48_000),
        Some(-13.45),
        Some(5_420.0),
        Some(16.2),
        Some(42),
        vec![
            " HiHat ".to_owned(),
            "bright".to_owned(),
            "HIHAT".to_owned(),
            "".to_owned(),
        ],
    )
    .expect("valid full SampleMatch");
    assert_eq!(
        full.sha256.as_deref(),
        Some(upper_hash.to_ascii_lowercase().as_str())
    );
    assert_eq!(full.tags, vec!["hihat".to_owned(), "bright".to_owned()]);
    assert_eq!(full.parsed_category(), SampleCategory::HiHat);
    assert_eq!(full.spectral_brightness(), Some(SpectralBrightness::Bright));

    let roundtrip: SampleMatch =
        serde_json::from_str(&serde_json::to_string(&full).expect("serialize full"))
            .expect("roundtrip full");
    assert_eq!(roundtrip, full);

    // Invalid SHA-256, root MIDI note > 127, and out-of-range LUFS are rejected by try_from.
    let bad_sha = serde_json::json!({
        "sample_id": "bad-sha",
        "name": "Bad",
        "path": "/tmp/a.wav",
        "score": 1.0,
        "sha256": "not-a-valid-hex"
    });
    assert!(serde_json::from_value::<SampleMatch>(bad_sha).is_err());

    let bad_note = serde_json::json!({
        "sample_id": "bad-note",
        "name": "Bad",
        "path": "/tmp/a.wav",
        "score": 1.0,
        "root_midi_note": 128
    });
    assert!(serde_json::from_value::<SampleMatch>(bad_note).is_err());

    let bad_lufs = serde_json::json!({
        "sample_id": "bad-lufs",
        "name": "Bad",
        "path": "/tmp/a.wav",
        "score": 1.0,
        "integrated_lufs": 50.0
    });
    assert!(serde_json::from_value::<SampleMatch>(bad_lufs).is_err());

    assert_eq!(
        SpectralBrightness::from_centroid_hz(500.0),
        SpectralBrightness::Dark
    );
    assert_eq!(
        SpectralBrightness::from_centroid_hz(2_000.0),
        SpectralBrightness::Warm
    );
    assert_eq!(
        SpectralBrightness::from_centroid_hz(4_500.0),
        SpectralBrightness::Bright
    );
    assert_eq!(DEFAULT_DRUM_PAD_LABELS.len(), DRUM_PAD_COUNT);
    assert_eq!(DRUM_PAD_BASE_MIDI_NOTE, 36);
}

#[test]
fn catalog_dtos_enforce_try_from_invariants_and_schema_generation() {
    // SampleFolderSpec rejects empty id or path.
    assert!(
        serde_json::from_value::<SampleFolderSpec>(serde_json::json!({
            "folder_id": "   ",
            "path": "/tmp/samples"
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<SampleFolderSpec>(serde_json::json!({
            "folder_id": "f1",
            "path": ""
        }))
        .is_err()
    );

    // SampleCatalogState rejects duplicate folder_ids.
    let f1 = SampleFolderSpec::new("dup", PathBuf::from("/tmp/a"), true, 10, None).expect("f1");
    let f2 = SampleFolderSpec::new("dup", PathBuf::from("/tmp/b"), true, 20, None).expect("f2");
    assert!(SampleCatalogState::new(vec![f1.clone(), f2], CatalogIndexStatus::default()).is_err());

    // SampleCatalogQuery rejects limit 0 or > 128 and invalid BPM.
    assert!(
        SampleCatalogQuery::new("kick", Some(SampleCategory::Kick), Some(120.0), None, 0).is_err()
    );
    assert!(
        SampleCatalogQuery::new("kick", Some(SampleCategory::Kick), Some(120.0), None, 999)
            .is_err()
    );
    assert!(
        SampleCatalogQuery::new("kick", Some(SampleCategory::Kick), Some(1000.0), None, 8).is_err()
    );
    let valid_q = SampleCatalogQuery::new(
        "",
        Some(SampleCategory::HiHat),
        Some(128.0),
        Some("Am".into()),
        8,
    )
    .expect("empty browse query allowed");
    assert_eq!(valid_q.query, "");
    assert_eq!(valid_q.limit, 8);

    // SampleAuditionState rejects playing without a path or out-of-range gain.
    assert!(
        serde_json::from_value::<SampleAuditionState>(serde_json::json!({
            "is_playing": true,
            "gain_db": 0.0
        }))
        .is_err()
    );
    assert!(
        SampleAuditionState::playing(None, PathBuf::from("/tmp/kick.wav"), None, 48.0).is_err()
    );
    let playing = SampleAuditionState::playing(
        Some("s1".to_owned()),
        PathBuf::from("/tmp/kick_808.wav"),
        None,
        DEFAULT_AUDITION_GAIN_DB,
    )
    .expect("playing");
    assert_eq!(playing.label.as_deref(), Some("kick_808"));

    // DrumPadBinding validates 0..16, MIDI 36..=51, display_name fallback, and SHA-256.
    assert!(DrumPadBinding::new(16, "/tmp/kick.wav", None, None).is_err());
    assert!(DrumPadBinding::new(0, "   ", None, None).is_err());
    assert!(DrumPadBinding::new(0, "/tmp/kick.wav", None, Some(Arc::from("short"))).is_err());
    let valid_hash = validate_sha256_hex(&"0123456789abcdef".repeat(4), "test").expect("hex");
    let pad = DrumPadBinding::new(
        6,
        "/tmp/custom_closed_hat.wav",
        None,
        Some(Arc::from(valid_hash.as_str())),
    )
    .expect("valid pad");
    assert_eq!(pad.midi_note(), 42);
    assert_eq!(pad.display_name(), "custom_closed_hat");

    // SampleDragPayload derives cleanly from SampleMatch.
    let sample = SampleMatch::new(
        "s-drag-1",
        "Deep Kick",
        "/tmp/deep_kick.wav",
        Some("kick".to_owned()),
        Some(120.0),
        Some("C".to_owned()),
        2.5,
    )
    .expect("sample");
    let drag = SampleDragPayload::from_sample_match(&sample).expect("drag payload");
    assert_eq!(drag.category, Some(SampleCategory::Kick));
    assert_eq!(drag.path, PathBuf::from("/tmp/deep_kick.wav"));

    // JSON Schema generation succeeds for key DTOs.
    let _ = schemars::schema_for!(SampleMatch);
    let _ = schemars::schema_for!(SampleCatalogQuery);
    let _ = schemars::schema_for!(SampleSearchResponse);
    let _ = schemars::schema_for!(RackInstrumentSpec);
    let _ = schemars::schema_for!(SampleDragPayload);
}

#[test]
fn drum_pad_rack_toml_roundtrip_is_deterministic_and_backward_compatible() {
    let track_id = TrackId::new("01_drums").expect("track id");

    // 1. Legacy .rack.toml without [[instrument.drum_pads]] still deserializes and omits drum_pads on re-encode.
    let legacy_toml = r#"
schema_version = 1
track_id = "01_drums"

[instrument]
kind = "core.inst.drum"
preset = "studio-boombap-kit"

[instrument.params]
punch = 0.65
"#;
    let legacy_dto: RackTomlDto = toml::from_str(legacy_toml).expect("parse legacy rack toml");
    assert!(legacy_dto.instrument.drum_pads.is_empty());
    let legacy_spec = legacy_dto.to_core_rack_spec().expect("to core rack");
    assert!(legacy_spec.instrument.drum_pad_samples.is_empty());
    let re_encoded_legacy = toml::to_string_pretty(
        &RackTomlDto::from_core_rack_spec(track_id.clone(), &legacy_spec).expect("from spec"),
    )
    .expect("serialize legacy");
    assert!(!re_encoded_legacy.contains("drum_pads"));

    // 2. Rack with unsorted custom drum pads normalizes in pad_index order, avoids ValueAfterTable, and round-trips with 0-byte drift.
    let hash0 = "a".repeat(64);
    let hash2 = "b".repeat(64);
    let pad2 = DrumPadTomlDto::new(
        2,
        "/samples/custom_snare.wav",
        Some("Vinyl Snare".to_owned()),
        Some(hash2.clone()),
    )
    .expect("pad2");
    let pad0 = DrumPadTomlDto::new(
        0,
        "/samples/custom_kick.wav",
        Some("808 Kick".to_owned()),
        Some(hash0.clone()),
    )
    .expect("pad0");
    let mut params = BTreeMap::new();
    params.insert("punch".to_owned(), 0.72);
    let inst_dto = InstrumentTomlDto::with_sfz_and_drum_pads(
        "core.inst.drum",
        Some("custom-kit".to_owned()),
        None,
        params,
        vec![pad2, pad0],
    )
    .expect("instrument dto");
    assert_eq!(inst_dto.drum_pads[0].pad_index, 0);
    assert_eq!(inst_dto.drum_pads[1].pad_index, 2);

    let rack_dto =
        RackTomlDto::new(track_id.clone(), inst_dto, Vec::new(), Vec::new()).expect("rack dto");
    let toml_v1 = toml::to_string_pretty(&rack_dto).expect("serialize without ValueAfterTable");
    assert!(toml_v1.contains("[[instrument.drum_pads]]"));

    let parsed: RackTomlDto = toml::from_str(&toml_v1).expect("parse back");
    let core_spec = parsed.to_core_rack_spec().expect("to core spec");
    assert_eq!(core_spec.instrument.drum_pad_samples.len(), 2);
    assert_eq!(
        core_spec.instrument.drum_pad_samples[&0].display_name(),
        "808 Kick"
    );
    assert_eq!(
        core_spec.instrument.drum_pad_samples[&2]
            .sample_sha256
            .as_deref(),
        Some(hash2.as_str())
    );

    let back_dto = RackTomlDto::from_core_rack_spec(track_id, &core_spec).expect("back dto");
    let toml_v2 = toml::to_string_pretty(&back_dto).expect("serialize second pass");
    assert_eq!(toml_v1, toml_v2, "0-byte drift deterministic TOML");

    // 3. Duplicate pad indices and out-of-range pad indices are rejected.
    let dup_toml = r#"
schema_version = 1
track_id = "01_drums"

[instrument]
kind = "core.inst.drum"

[[instrument.drum_pads]]
pad_index = 0
sample_path = "/samples/a.wav"

[[instrument.drum_pads]]
pad_index = 0
sample_path = "/samples/b.wav"
"#;
    assert!(toml::from_str::<RackTomlDto>(dup_toml).is_err());

    let oob_toml = r#"
schema_version = 1
track_id = "01_drums"

[instrument]
kind = "core.inst.drum"

[[instrument.drum_pads]]
pad_index = 16
sample_path = "/samples/a.wav"
"#;
    assert!(toml::from_str::<RackTomlDto>(oob_toml).is_err());
}

#[test]
fn mock_studio_backend_handles_catalog_audition_and_drum_pad_commands() {
    let drums_id = TrackId::new("01_drums").expect("drums id");
    let keys_id = TrackId::new("02_keys").expect("keys id");

    let mut drum_track =
        TrackSnapshot::new(drums_id.clone(), "Drums", TrackKind::Midi).expect("drum track");
    drum_track.rack = Some(Arc::new(CoreRackSpec::default_for_track(
        TrackKind::Midi,
        true,
    )));
    let mut keys_track =
        TrackSnapshot::new(keys_id.clone(), "Keys", TrackKind::Midi).expect("keys track");
    keys_track.rack = Some(Arc::new(CoreRackSpec::default_for_track(
        TrackKind::Midi,
        false,
    )));

    let initial = SessionViewSnapshot {
        revision_id: RevisionId(1),
        tracks: Arc::from(vec![Arc::new(drum_track), Arc::new(keys_track)]),
        ..SessionViewSnapshot::default()
    };

    let backend = MockStudioBackend::new(initial);
    let rx = backend.subscribe_events();
    // Drain initial snapshot
    let first = rx.try_recv().expect("initial snapshot");
    assert!(matches!(first, BackendEvent::SnapshotUpdated(_)));

    // 1. AddSampleFolder -> SampleCatalogUpdated
    backend
        .send_command(ProjectCommand::AddSampleFolder {
            path: PathBuf::from("/Users/producer/Samples"),
        })
        .expect("add folder");
    let ev = rx.try_recv().expect("catalog updated");
    let folder_id = match ev {
        BackendEvent::SampleCatalogUpdated(state) => {
            assert_eq!(state.folders.len(), 1);
            assert_eq!(
                state.folders[0].path,
                PathBuf::from("/Users/producer/Samples")
            );
            state.folders[0].folder_id.clone()
        }
        other => panic!("expected SampleCatalogUpdated, got {other:?}"),
    };

    // 2. RescanSampleCatalog -> SampleCatalogUpdated (clears active_job_id when is_scanning == false)
    backend
        .send_command(ProjectCommand::RescanSampleCatalog {
            job_id: Some(JobId::new(42)),
        })
        .expect("rescan");
    let ev = rx.try_recv().expect("rescan event");
    assert!(matches!(
        ev,
        BackendEvent::SampleCatalogUpdated(s)
            if !s.status.is_scanning
                && s.status.active_job_id.is_none()
                && s.status.indexed_samples >= 5
    ));

    // 3. QuerySampleCatalog -> SampleSearchResults (including category + half-time BPM)
    let query = SampleCatalogQuery::new("kick", Some(SampleCategory::Kick), Some(60.0), None, 8)
        .expect("query");
    backend
        .send_command(ProjectCommand::QuerySampleCatalog(query))
        .expect("query catalog");
    let ev = rx.try_recv().expect("search results");
    match ev {
        BackendEvent::SampleSearchResults(resp) => {
            assert_eq!(resp.matches.len(), 1);
            assert_eq!(resp.matches[0].sample_id, "mock-kick-808");
            assert_eq!(
                resp.matches[0].spectral_brightness(),
                Some(SpectralBrightness::Dark)
            );
        }
        other => panic!("expected SampleSearchResults, got {other:?}"),
    }

    // 4. RemoveSampleFolder -> SampleCatalogUpdated with empty folders
    backend
        .send_command(ProjectCommand::RemoveSampleFolder { folder_id })
        .expect("remove folder");
    let ev = rx.try_recv().expect("removed folder event");
    assert!(matches!(ev, BackendEvent::SampleCatalogUpdated(s) if s.folders.is_empty()));

    // 5. AuditionSample / StopSampleAudition -> SampleAuditionStateChanged
    backend
        .send_command(ProjectCommand::AuditionSample {
            sample_id: Some("mock-hihat-bright".to_owned()),
            path: PathBuf::from("/samples/drums/bright_closed_hat.wav"),
            gain_db: -3.0,
        })
        .expect("audition");
    let ev = rx.try_recv().expect("audition started");
    assert!(matches!(
        ev,
        BackendEvent::SampleAuditionStateChanged(s) if s.is_playing && (s.gain_db - (-3.0)).abs() < 0.01
    ));
    assert!(backend.sample_audition_state().is_playing);

    backend
        .send_command(ProjectCommand::StopSampleAudition)
        .expect("stop audition");
    let ev = rx.try_recv().expect("audition stopped");
    assert!(matches!(ev, BackendEvent::SampleAuditionStateChanged(s) if !s.is_playing));
    assert!(!backend.sample_audition_state().is_playing);

    // 6. SetDrumPadSample rejects non-IsorDrum track and out-of-range pad index.
    assert!(
        backend
            .send_command(ProjectCommand::SetDrumPadSample {
                track_id: keys_id,
                pad_index: 0,
                sample_path: PathBuf::from("/samples/kick.wav"),
                sample_name: None,
                sample_sha256: None,
            })
            .is_err()
    );
    assert!(
        backend
            .send_command(ProjectCommand::SetDrumPadSample {
                track_id: drums_id.clone(),
                pad_index: 16,
                sample_path: PathBuf::from("/samples/kick.wav"),
                sample_name: None,
                sample_sha256: None,
            })
            .is_err()
    );

    // 7. SetDrumPadSample -> Undo -> Redo -> ClearDrumPadSample -> A/B Preview lock.
    backend
        .send_command(ProjectCommand::SetDrumPadSample {
            track_id: drums_id.clone(),
            pad_index: 0,
            sample_path: PathBuf::from("/samples/drums/808_deep_sub_kick.wav"),
            sample_name: Some("808 Deep Sub Kick".to_owned()),
            sample_sha256: Some("a".repeat(64)),
        })
        .expect("set drum pad");
    let snap = backend.snapshot();
    let rack = snap.tracks[0].resolved_rack();
    assert_eq!(
        rack.instrument.kind,
        RackInstrumentKind::Core(CoreInstrumentKind::Drum)
    );
    assert_eq!(
        rack.instrument
            .drum_pad_samples
            .get(&0)
            .map(|b| b.display_name()),
        Some("808 Deep Sub Kick")
    );

    backend
        .send_command(ProjectCommand::Undo)
        .expect("undo pad");
    assert!(
        backend.snapshot().tracks[0]
            .resolved_rack()
            .instrument
            .drum_pad_samples
            .is_empty()
    );

    backend
        .send_command(ProjectCommand::Redo)
        .expect("redo pad");
    assert_eq!(
        backend.snapshot().tracks[0]
            .resolved_rack()
            .instrument
            .drum_pad_samples
            .len(),
        1
    );

    backend
        .send_command(ProjectCommand::BeginPreview {
            summary: "Swap pad 0 kick".to_owned(),
        })
        .expect("begin preview");
    assert!(backend.send_command(ProjectCommand::Undo).is_err());
    backend
        .send_command(ProjectCommand::ClearDrumPadSample {
            track_id: drums_id.clone(),
            pad_index: 0,
        })
        .expect("clear pad on preview");
    assert!(
        backend.snapshot().tracks[0]
            .resolved_rack()
            .instrument
            .drum_pad_samples
            .is_empty()
    );
    backend
        .send_command(ProjectCommand::SetAbSlot(AbSlot::OriginalA))
        .expect("switch to A");
    assert_eq!(
        backend.snapshot().tracks[0]
            .resolved_rack()
            .instrument
            .drum_pad_samples
            .len(),
        1
    );
    backend
        .send_command(ProjectCommand::RevertPreview)
        .expect("revert preview");
    assert_eq!(
        backend.snapshot().tracks[0]
            .resolved_rack()
            .instrument
            .drum_pad_samples
            .len(),
        1
    );
}

#[test]
fn sample_category_serde_and_schema_match_canonical_as_str() {
    for category in SampleCategory::ALL {
        let canonical_json = format!("\"{}\"", category.as_str());
        let serialized = serde_json::to_string(&category).expect("serialize SampleCategory");
        assert_eq!(
            serialized, canonical_json,
            "SampleCategory::{category:?} serde wire tag must match as_str()"
        );
        let roundtrip: SampleCategory =
            serde_json::from_str(&canonical_json).expect("deserialize canonical SampleCategory");
        assert_eq!(roundtrip, category);
    }

    // Backward-compatible legacy alias `"hi_hat"` still deserializes to `SampleCategory::HiHat`.
    let legacy_hihat: SampleCategory =
        serde_json::from_str("\"hi_hat\"").expect("deserialize legacy hi_hat alias");
    assert_eq!(legacy_hihat, SampleCategory::HiHat);

    // Nested DTOs accept canonical `"hihat"` (and legacy `"hi_hat"`) and serialize `"hihat"`.
    let query_from_canonical: SampleCatalogQuery = serde_json::from_value(serde_json::json!({
        "query": "crisp",
        "category": "hihat",
        "limit": 8
    }))
    .expect("SampleCatalogQuery with canonical hihat");
    assert_eq!(query_from_canonical.category, Some(SampleCategory::HiHat));
    assert_eq!(
        serde_json::to_value(&query_from_canonical).expect("serialize query")["category"],
        serde_json::json!("hihat")
    );

    let drag_from_canonical: SampleDragPayload = serde_json::from_value(serde_json::json!({
        "sample_id": "s-hihat-1",
        "name": "Closed Hat",
        "path": "/samples/closed_hat.wav",
        "category": "hihat"
    }))
    .expect("SampleDragPayload with canonical hihat");
    assert_eq!(drag_from_canonical.category, Some(SampleCategory::HiHat));
    assert_eq!(
        serde_json::to_value(&drag_from_canonical).expect("serialize drag")["category"],
        serde_json::json!("hihat")
    );

    let drag_from_alias: SampleDragPayload = serde_json::from_value(serde_json::json!({
        "sample_id": "s-hihat-2",
        "name": "Open Hat",
        "path": "/samples/open_hat.wav",
        "category": "hi_hat"
    }))
    .expect("SampleDragPayload with legacy hi_hat alias");
    assert_eq!(drag_from_alias.category, Some(SampleCategory::HiHat));

    // Generated JSON Schema advertises `"hihat"` and never `"hi_hat"`.
    let category_schema =
        serde_json::to_string(&schemars::schema_for!(SampleCategory)).expect("category schema");
    assert!(category_schema.contains("\"hihat\""));
    assert!(!category_schema.contains("\"hi_hat\""));

    let query_schema =
        serde_json::to_string(&schemars::schema_for!(SampleCatalogQuery)).expect("query schema");
    assert!(query_schema.contains("\"hihat\""));
    assert!(!query_schema.contains("\"hi_hat\""));
}

#[test]
fn mock_studio_backend_enforces_rescan_job_id_and_unique_folder_ids() {
    let backend = MockStudioBackend::new(SessionViewSnapshot::default());
    let rx = backend.subscribe_events();
    let _ = rx.try_recv().expect("initial snapshot");

    // 1. RescanSampleCatalog rejects JobId(0) matching production SessionStore / StudioCrewBackend.
    let err = backend
        .send_command(ProjectCommand::RescanSampleCatalog {
            job_id: Some(JobId::new(0)),
        })
        .expect_err("JobId(0) must be rejected");
    assert_eq!(
        err,
        ProtocolError::Format(FormatError::InvalidJobSpec("rescan job_id must be >= 1"))
    );
    assert!(
        rx.try_recv().is_err(),
        "rejected RescanSampleCatalog must not broadcast SampleCatalogUpdated"
    );
    assert!(backend.recorded_commands().is_empty());

    // 2. Pre-install folders using `folder-001` and `folder-002` plus an active scanning job.
    let f1 = SampleFolderSpec::new("folder-001", PathBuf::from("/samples/a"), true, 3, None)
        .expect("f1");
    let f2 = SampleFolderSpec::new("folder-002", PathBuf::from("/samples/b"), true, 4, None)
        .expect("f2");
    let scanning = CatalogIndexStatus::new(true, Some(JobId::new(7)), 2, 10, 7, 0, None)
        .expect("scanning status");
    let initial_state = SampleCatalogState::new(vec![f1, f2], scanning).expect("valid state");
    backend.set_mock_catalog_state(initial_state);
    let _ = rx.try_recv().expect("installed state event");

    // 3. Synchronous RescanSampleCatalog finishes with is_scanning == false and active_job_id == None.
    backend
        .send_command(ProjectCommand::RescanSampleCatalog {
            job_id: Some(JobId::new(99)),
        })
        .expect("valid rescan");
    match rx.try_recv().expect("rescan updated") {
        BackendEvent::SampleCatalogUpdated(state) => {
            assert!(!state.status.is_scanning);
            assert_eq!(state.status.active_job_id, None);
            state.validate().expect("validated rescan state");
        }
        other => panic!("expected SampleCatalogUpdated, got {other:?}"),
    }
    let stored_after_rescan = backend.sample_catalog_state();
    assert!(!stored_after_rescan.status.is_scanning);
    assert_eq!(stored_after_rescan.status.active_job_id, None);

    // 4. AddSampleFolder skips pre-installed folder-001/folder-002 and produces a valid unique state.
    backend
        .send_command(ProjectCommand::AddSampleFolder {
            path: PathBuf::from("/samples/c"),
        })
        .expect("add folder without duplicate id");
    match rx.try_recv().expect("add folder updated") {
        BackendEvent::SampleCatalogUpdated(state) => {
            assert_eq!(state.folders.len(), 3);
            assert_eq!(state.folders[0].folder_id, "folder-001");
            assert_eq!(state.folders[1].folder_id, "folder-002");
            assert_eq!(state.folders[2].folder_id, "folder-003");
            assert!(!state.status.is_scanning);
            assert_eq!(state.status.active_job_id, None);
            state.validate().expect("unique folder_ids");
        }
        other => panic!("expected SampleCatalogUpdated, got {other:?}"),
    }
}
