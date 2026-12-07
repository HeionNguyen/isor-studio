//! Stage 2 integration tests for Slice 04 (`builtin-core-rack`):
//! - All 11 Rack & 8-Knob Smart Macro `ProjectCommand`s (with 1-for-1 `MockStudioBackend` parity)
//! - Multi-hop topological sidechain cycle rejection (`A -> B -> C -> A`)
//! - Atomic `racks/*.rack.toml` `0`-byte-drift persistence, stale rack file cleanup, and `track_id` mismatch detection
//! - `build_demo_core_rack_session` validation and `0`-byte-drift `.isor/` round-trip

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use isor_core::{
    DEFAULT_SAMPLE_RATE, DeviceId, PitchClass, RevisionId, SamplePos, ScaleMode, TimeSignature,
    TrackId,
};
use isor_protocol::{
    AbSlot, AtomicTelemetryBank, CoreFxKind, CoreInstrumentKind, CoreRackSpec,
    DEFAULT_CORE_MACRO_LABELS, EngineBridge, FormatError, LiveMidiMessage, LiveMidiSource,
    LoopRange, MIXER_TOML_FILE, MacroBinding, MacroTargetDevice, MacroTargetRef,
    MockStudioBackend, ProjectCommand, ProtocolError, RACKS_DIR, RackFxKind, RackFxSpec,
    RackInstrumentKind, RackInstrumentSpec, RealtimeTelemetryReader, SCORES_DIR,
    SESSION_TOML_FILE, SessionViewSnapshot, SidechainRoute, StudioBackendHandle, TrackKind,
    TransportMeta,
};
use isor_session::{
    SessionBackend, SessionError, SessionState, build_demo_core_rack_session, load_isor_folder,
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
        let root =
            std::env::temp_dir().join(format!("isor_core_rack_session_{label}_{pid}_{seq}"));
        if root.exists() {
            fs::remove_dir_all(&root)?;
        }
        fs::create_dir_all(&root)?;
        Ok(Self { root })
    }

    fn isor_path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }
}

impl Drop for TempIsorDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct SyncCountingBridge {
    telemetry: Arc<AtomicTelemetryBank>,
    graph_sync_revisions: Mutex<Vec<RevisionId>>,
}

impl SyncCountingBridge {
    fn new(sample_rate: u32) -> Self {
        Self {
            telemetry: Arc::new(AtomicTelemetryBank::new(sample_rate)),
            graph_sync_revisions: Mutex::new(Vec::new()),
        }
    }

    fn revisions(&self) -> Vec<RevisionId> {
        self.graph_sync_revisions
            .lock()
            .expect("bridge lock")
            .clone()
    }
}

impl EngineBridge for SyncCountingBridge {
    fn telemetry(&self) -> Arc<dyn RealtimeTelemetryReader> {
        Arc::clone(&self.telemetry) as Arc<dyn RealtimeTelemetryReader>
    }

    fn sync_session_graphs(
        &self,
        base_snapshot: &SessionViewSnapshot,
        _preview_snapshot: Option<&SessionViewSnapshot>,
        _active_slot: AbSlot,
    ) -> Result<(), ProtocolError> {
        self.graph_sync_revisions
            .lock()
            .expect("bridge lock")
            .push(base_snapshot.revision_id);
        Ok(())
    }

    fn apply_transport(
        &self,
        _transport: &TransportMeta,
        _seek: Option<SamplePos>,
    ) -> Result<(), ProtocolError> {
        Ok(())
    }

    fn set_active_ab_slot(&self, _slot: AbSlot) -> Result<(), ProtocolError> {
        Ok(())
    }

    fn send_live_midi(
        &self,
        _target_track_id: Option<&TrackId>,
        _target_track_index: Option<u16>,
        _message: LiveMidiMessage,
        _source: LiveMidiSource,
    ) -> Result<(), ProtocolError> {
        Ok(())
    }
}

#[test]
fn all_11_rack_and_macro_commands_match_mock_backend_undo_redo_preview_and_bridge_sync() {
    let trk_id = TrackId::new("trk_lead").expect("track id");
    let mut bare_track =
        isor_protocol::TrackSnapshot::new(trk_id.clone(), "Lead", TrackKind::Midi)
            .expect("track");
    // Explicitly clear `rack_file` to verify `SetMacroValue` populates `racks/<id>.rack.toml` when `None`.
    bare_track.rack_file = None;
    let init_state = SessionState::build_validated(
        "Rack Command Parity",
        120.0,
        TimeSignature::COMMON_4_4,
        isor_core::DEFAULT_PPQ,
        DEFAULT_SAMPLE_RATE,
        isor_core::Scale::default(),
        isor_protocol::MasterBusSnapshot::default(),
        Vec::new(),
        Vec::new(),
        vec![Arc::new(bare_track)],
    )
    .expect("build init state");

    let bridge = Arc::new(SyncCountingBridge::new(DEFAULT_SAMPLE_RATE));
    let session_be = SessionBackend::with_engine_bridge(init_state, bridge.clone());
    let mock_be = MockStudioBackend::new(session_be.snapshot());

    // Initially `rack` and `rack_file` are `None`.
    assert!(session_be.snapshot().tracks[0].rack.is_none());
    assert!(session_be.snapshot().tracks[0].rack_file.is_none());

    let dispatch_both = |cmd: ProjectCommand| {
        session_be
            .send_command(cmd.clone())
            .expect("SessionBackend command");
        mock_be.send_command(cmd).expect("MockStudioBackend command");
        let s_trk = &session_be.snapshot().tracks[0];
        let m_trk = &mock_be.snapshot().tracks[0];
        assert_eq!(
            s_trk.rack, m_trk.rack,
            "SessionBackend and MockStudioBackend rack state diverged"
        );
        assert_eq!(s_trk.rack_file, m_trk.rack_file);
    };

    // 1. `SetMacroValue` on a `None` rack materializes `resolved_rack()` and sets `rack_file`.
    dispatch_both(ProjectCommand::SetMacroValue {
        track_id: trk_id.clone(),
        slot: 2,
        value: 0.812_34,
    });
    assert_eq!(
        session_be.snapshot().tracks[0].rack_file.as_deref(),
        Some("racks/trk_lead.rack.toml")
    );
    assert_eq!(
        session_be.snapshot().tracks[0]
            .rack
            .as_ref()
            .expect("materialized")
            .macro_for_slot(2)
            .expect("slot 2")
            .value,
        0.8123
    );

    // 2. `RemoveMacroBinding` removes slot 2; subsequent `SetMacroValue` re-inserts canonical label with empty targets.
    dispatch_both(ProjectCommand::RemoveMacroBinding {
        track_id: trk_id.clone(),
        slot: 2,
    });
    assert!(
        session_be.snapshot().tracks[0]
            .rack
            .as_ref()
            .expect("rack")
            .macro_for_slot(2)
            .is_none()
    );
    dispatch_both(ProjectCommand::SetMacroValue {
        track_id: trk_id.clone(),
        slot: 2,
        value: 0.35,
    });
    let reinserted = session_be.snapshot().tracks[0]
        .rack
        .as_ref()
        .expect("rack")
        .macro_for_slot(2)
        .expect("reinserted slot 2")
        .clone();
    assert_eq!(reinserted.label.as_ref(), DEFAULT_CORE_MACRO_LABELS[1]);
    assert!(reinserted.targets.is_empty());

    // 3. `SetRackInstrument` switches from `Keys` -> `Poly`, pruning `Keys`-only `tine_bell` macro target
    //    while keeping `Fx` macro targets intact!
    dispatch_both(ProjectCommand::SetRackInstrument {
        track_id: trk_id.clone(),
        instrument: RackInstrumentSpec::core(CoreInstrumentKind::Poly),
    });
    let after_switch = session_be.snapshot().tracks[0]
        .rack
        .as_ref()
        .expect("rack")
        .clone();
    assert_eq!(
        after_switch.instrument.kind,
        RackInstrumentKind::Core(CoreInstrumentKind::Poly)
    );
    for m in after_switch.macros.iter() {
        for t in m.targets.iter() {
            assert_ne!(
                t.param.as_ref(),
                "tine_bell",
                "Keys-only tine_bell target must be pruned on switch to Poly"
            );
        }
    }

    // 4. `SetRackInstrumentParam`
    dispatch_both(ProjectCommand::SetRackInstrumentParam {
        track_id: trk_id.clone(),
        param: "cutoff_hz".to_owned(),
        value: 2_450.5,
    });
    assert_eq!(
        session_be.snapshot().tracks[0]
            .rack
            .as_ref()
            .expect("rack")
            .instrument
            .params
            .get("cutoff_hz"),
        Some(&2_450.5)
    );

    // 5. `AddRackFx` at index `0` + `SetMacroBinding` targeting the new FX (`min > max` inverted!)
    let comp_id = DeviceId::new("fx_custom_comp").expect("comp id");
    dispatch_both(ProjectCommand::AddRackFx {
        track_id: trk_id.clone(),
        fx: RackFxSpec::core(comp_id.clone(), CoreFxKind::SidechainComp, true).expect("comp fx"),
        index: Some(0),
    });
    assert_eq!(
        session_be.snapshot().tracks[0]
            .rack
            .as_ref()
            .expect("rack")
            .fx_chain[0]
            .id,
        comp_id
    );

    let custom_binding = MacroBinding::new(
        3,
        "Punch Duck",
        0.75,
        vec![
            MacroTargetRef::new(
                MacroTargetDevice::Fx(comp_id.clone()),
                "threshold_db",
                -8.0,
                -32.0, // Inverted range!
            )
            .expect("target"),
        ],
    )
    .expect("binding");
    dispatch_both(ProjectCommand::SetMacroBinding {
        track_id: trk_id.clone(),
        binding: custom_binding,
    });

    // 6. `SetRackFxParam`, `SetRackFxEnabled`, and `ReorderRackFx`
    dispatch_both(ProjectCommand::SetRackFxParam {
        track_id: trk_id.clone(),
        device_id: comp_id.clone(),
        param: "ratio".to_owned(),
        value: 8.0,
    });
    dispatch_both(ProjectCommand::SetRackFxEnabled {
        track_id: trk_id.clone(),
        device_id: comp_id.clone(),
        enabled: false,
    });
    dispatch_both(ProjectCommand::ReorderRackFx {
        track_id: trk_id.clone(),
        device_id: comp_id.clone(),
        target_index: 2,
    });
    let reordered_rack = session_be.snapshot().tracks[0]
        .rack
        .as_ref()
        .expect("rack")
        .clone();
    assert_eq!(reordered_rack.fx_chain[2].id, comp_id);
    assert!(!reordered_rack.fx_chain[2].enabled);
    assert_eq!(reordered_rack.fx_chain[2].params.get("ratio"), Some(&8.0));

    // 7. `RemoveRackFx` removes `fx_custom_comp` AND prunes macro targets referencing `fx_custom_comp`!
    dispatch_both(ProjectCommand::RemoveRackFx {
        track_id: trk_id.clone(),
        device_id: comp_id.clone(),
    });
    let post_remove_rack = session_be.snapshot().tracks[0]
        .rack
        .as_ref()
        .expect("rack")
        .clone();
    assert!(
        post_remove_rack.fx_chain.iter().all(|f| f.id != comp_id),
        "removed FX must be absent from fx_chain"
    );
    assert!(
        post_remove_rack
            .macro_for_slot(3)
            .expect("slot 3")
            .targets
            .is_empty(),
        "macro targets referencing removed FX device must be pruned automatically"
    );

    // 8. `Undo` & `Redo` restore `fx_custom_comp` and its macro target cleanly.
    dispatch_both(ProjectCommand::Undo);
    assert!(
        session_be.snapshot().tracks[0]
            .rack
            .as_ref()
            .expect("rack")
            .fx_chain
            .iter()
            .any(|f| f.id == comp_id)
    );
    dispatch_both(ProjectCommand::Redo);
    assert!(
        session_be.snapshot().tracks[0]
            .rack
            .as_ref()
            .expect("rack")
            .fx_chain
            .iter()
            .all(|f| f.id != comp_id)
    );

    // 9. `PreviewB` isolation (`BeginPreview` -> `SetTrackRack` on `PreviewB` -> `OriginalA` untouched -> `RevertPreview`).
    let base_rack_before_preview = session_be.snapshot().tracks[0].rack.clone();
    dispatch_both(ProjectCommand::BeginPreview {
        summary: "Audition Drum Kit".to_owned(),
    });
    let drum_rack = CoreRackSpec::new(
        RackInstrumentSpec::core(CoreInstrumentKind::Drum),
        Vec::new(),
        Vec::new(),
    )
    .expect("drum rack");
    dispatch_both(ProjectCommand::SetTrackRack {
        track_id: trk_id.clone(),
        rack: Some(drum_rack),
    });
    assert_eq!(
        session_be.snapshot().tracks[0]
            .rack
            .as_ref()
            .expect("preview rack")
            .instrument
            .kind,
        RackInstrumentKind::Core(CoreInstrumentKind::Drum)
    );
    assert_eq!(
        session_be.base_state().tracks()[0].rack,
        base_rack_before_preview,
        "PreviewB rack edits must not mutate base_state before AcceptPreview"
    );

    dispatch_both(ProjectCommand::RevertPreview);
    assert_eq!(
        session_be.snapshot().tracks[0].rack,
        base_rack_before_preview
    );

    // Verify `EngineBridge` observed strictly non-decreasing FIFO `revision_id` graph syncs.
    let sync_revs = bridge.revisions();
    assert!(sync_revs.len() >= 12);
    for pair in sync_revs.windows(2) {
        assert!(pair[0].as_u64() <= pair[1].as_u64());
    }
}

#[test]
fn multi_hop_sidechain_cycle_is_rejected_without_advancing_revision_or_polluting_undo() {
    let a = TrackId::new("trk_a").expect("a");
    let b = TrackId::new("trk_b").expect("b");
    let c = TrackId::new("trk_c").expect("c");

    let init = SessionState::default()
        .with_added_track(a.clone(), "A", TrackKind::Midi, None)
        .expect("add a")
        .with_added_track(b.clone(), "B", TrackKind::Midi, None)
        .expect("add b")
        .with_added_track(c.clone(), "C", TrackKind::Midi, None)
        .expect("add c");

    let backend = SessionBackend::new(init);
    let rx = backend.subscribe_events();
    let _ = rx.try_recv().expect("initial snapshot");

    // Valid acyclic chain: `A <- B <- C` (`A` taps `B`, `B` taps `C`).
    backend
        .send_command(ProjectCommand::SetTrackSidechain {
            track_id: a.clone(),
            sidechain: Some(SidechainRoute::new(b.clone(), -6.0, 120.0).expect("route")),
        })
        .expect("A <- B valid");
    let _ = rx.try_recv().expect("A<-B event");

    backend
        .send_command(ProjectCommand::SetTrackSidechain {
            track_id: b.clone(),
            sidechain: Some(SidechainRoute::new(c.clone(), -6.0, 120.0).expect("route")),
        })
        .expect("B <- C valid");
    let _ = rx.try_recv().expect("B<-C event");

    let rev_before = backend.snapshot().revision_id;

    // 1. 3-hop cycle `C <- A` (`A <- B <- C <- A`) MUST fail with `FormatError::CyclicSidechain`!
    let err_3hop = backend
        .send_command(ProjectCommand::SetTrackSidechain {
            track_id: c.clone(),
            sidechain: Some(SidechainRoute::new(a.clone(), -6.0, 120.0).expect("route")),
        })
        .expect_err("3-hop cycle must be rejected");
    assert!(
        matches!(err_3hop, ProtocolError::Format(FormatError::CyclicSidechain { .. })),
        "expected CyclicSidechain, got {err_3hop:?}"
    );
    assert_eq!(
        backend.snapshot().revision_id,
        rev_before,
        "rejected cycle must not advance revision_id"
    );
    assert!(
        rx.try_recv().is_err(),
        "rejected cycle must not broadcast SnapshotUpdated"
    );

    // 2. 2-hop cycle `B <- A` (`A <- B <- A`) MUST also fail cleanly.
    let err_2hop = backend
        .send_command(ProjectCommand::SetTrackSidechain {
            track_id: b.clone(),
            sidechain: Some(SidechainRoute::new(a.clone(), -6.0, 120.0).expect("route")),
        })
        .expect_err("2-hop cycle must be rejected");
    assert!(matches!(
        err_2hop,
        ProtocolError::Format(FormatError::CyclicSidechain { .. })
    ));
    assert_eq!(backend.snapshot().revision_id, rev_before);

    // Undo twice returns cleanly to initial no-sidechain state (proving undo_stack was not polluted!).
    backend.send_command(ProjectCommand::Undo).expect("undo 1");
    backend.send_command(ProjectCommand::Undo).expect("undo 2");
    assert!(!backend.snapshot().can_undo);
    for trk in backend.snapshot().tracks.iter() {
        assert!(trk.sidechain.is_none());
    }
}

#[test]
fn rack_toml_persistence_zero_byte_drift_stale_cleanup_and_track_id_mismatch_guard()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempIsorDir::new("rack_io")?;
    let dir_a = tmp.isor_path("rack_test_a.isor");
    let dir_b = tmp.isor_path("rack_test_b.isor");

    let keys_id = TrackId::new("trk_keys")?;
    let ext_id = TrackId::new("trk_ext")?;
    let fx_sat_id = DeviceId::new("fx_sat")?;

    let mut keys_inst = RackInstrumentSpec::new(
        RackInstrumentKind::Core(CoreInstrumentKind::Keys),
        Some(Arc::from("vintage-mk1-warm")),
        Some(Arc::from(
            "<group> loop_mode=loop_continuous sample=*rhodes\n<region> lokey=0 hikey=127 pitch_keycenter=60 pan=4",
        )),
        BTreeMap::from([("tine_bell".to_owned(), 0.31), ("release_ms".to_owned(), 410.0)]),
    )?;
    let _ = &mut keys_inst;

    let keys_rack = CoreRackSpec::new(
        keys_inst,
        vec![RackFxSpec::new(
            fx_sat_id.clone(),
            RackFxKind::Core(CoreFxKind::TapeSaturator),
            true,
            BTreeMap::from([("drive".to_owned(), 0.35), ("tone".to_owned(), -0.15)]),
        )?],
        vec![MacroBinding::new(
            1,
            "Warmth",
            0.45,
            vec![
                MacroTargetRef::new(
                    MacroTargetDevice::Fx(fx_sat_id),
                    "drive",
                    0.05,
                    0.70,
                )?,
                MacroTargetRef::new(
                    MacroTargetDevice::Instrument,
                    "tine_bell",
                    0.55,
                    0.12, // Inverted range (`min > max`)!
                )?,
            ],
        )?],
    )?;

    let ext_rack = CoreRackSpec::new(
        RackInstrumentSpec::new(
            RackInstrumentKind::parse("clap:com.u-he.diva")?,
            Some(Arc::from("warm-brass")),
            None,
            BTreeMap::from([("cutoff".to_owned(), 0.62)]),
        )?,
        Vec::new(),
        Vec::new(),
    )?;

    let state = SessionState::default()
        .with_title("Rack Persistence Suite")?
        .with_added_track(keys_id.clone(), "Rhodes", TrackKind::Midi, None)?
        .with_added_track(ext_id.clone(), "Diva", TrackKind::Midi, None)?
        .with_track_rack(&keys_id, Some(keys_rack))?
        .with_track_rack(&ext_id, Some(ext_rack))?;

    save_isor_folder(&dir_a, &state)?;
    let keys_rack_path_a = dir_a.join(RACKS_DIR).join("trk_keys.rack.toml");
    let ext_rack_path_a = dir_a.join(RACKS_DIR).join("trk_ext.rack.toml");
    assert!(keys_rack_path_a.is_file());
    assert!(ext_rack_path_a.is_file());

    let loaded = load_isor_folder(&dir_a, DEFAULT_SAMPLE_RATE)?;
    assert_eq!(loaded, state);

    save_isor_folder(&dir_b, &loaded)?;
    for rel in [
        PathBuf::from(SESSION_TOML_FILE),
        PathBuf::from(MIXER_TOML_FILE),
        PathBuf::from(RACKS_DIR).join("trk_keys.rack.toml"),
        PathBuf::from(RACKS_DIR).join("trk_ext.rack.toml"),
    ] {
        assert_eq!(
            fs::read(dir_a.join(&rel))?,
            fs::read(dir_b.join(&rel))?,
            "file {} drifted across save -> load -> save",
            rel.display()
        );
    }

    // Clearing `trk_keys` rack (`rack: None`) and re-saving removes stale `racks/trk_keys.rack.toml`!
    let cleared = loaded.with_track_rack(&keys_id, None)?;
    save_isor_folder(&dir_a, &cleared)?;
    assert!(
        !keys_rack_path_a.exists(),
        "stale racks/trk_keys.rack.toml must be removed when track.rack is cleared to None"
    );
    let reloaded_cleared = load_isor_folder(&dir_a, DEFAULT_SAMPLE_RATE)?;
    assert_eq!(reloaded_cleared, cleared);
    assert!(reloaded_cleared.track(&keys_id).expect("keys").rack.is_none());

    // Mismatched `track_id` inside `racks/trk_ext.rack.toml` returns `SessionError::MismatchedRackTrackId`.
    let tampered = fs::read_to_string(&ext_rack_path_a)?.replace("trk_ext", "trk_wrong");
    fs::write(&ext_rack_path_a, tampered)?;
    let mismatch_err =
        load_isor_folder(&dir_a, DEFAULT_SAMPLE_RATE).expect_err("mismatched track_id must error");
    assert!(
        matches!(mismatch_err, SessionError::MismatchedRackTrackId { .. }),
        "expected MismatchedRackTrackId, got {mismatch_err:?}"
    );

    Ok(())
}

#[test]
fn demo_core_rack_session_covers_4_instruments_5_fx_clips_and_zero_byte_drift_roundtrip()
-> Result<(), Box<dyn std::error::Error>> {
    let demo = build_demo_core_rack_session(DEFAULT_SAMPLE_RATE)?;
    assert_eq!(demo.title().as_ref(), "Midnight Core Showcase");
    assert_eq!(demo.bpm(), 88.0);
    assert_eq!(demo.time_signature(), TimeSignature::COMMON_4_4);
    assert_eq!(demo.scale().root, PitchClass::F);
    assert_eq!(demo.scale().mode, ScaleMode::Aeolian);
    assert_eq!(demo.default_loop_range(), Some(LoopRange::new(1, 5, true)?));
    assert_eq!(demo.tracks().len(), 4);

    // Wrapping in `SessionBackend` exposes `loop_range = 1..5` immediately on `snapshot()`.
    let backend = SessionBackend::new(demo.clone());
    assert_eq!(
        backend.snapshot().transport.loop_range,
        Some(LoopRange::new(1, 5, true)?)
    );

    let mut seen_instruments = BTreeSet::new();
    let mut seen_fx = BTreeSet::new();
    let mut saw_sidechain = false;

    for trk in demo.tracks().iter() {
        assert!(!trk.clips.is_empty(), "demo track '{}' must have MIDI clips", trk.id);
        assert!(
            trk.clips.iter().all(|c| !c.notes.is_empty()),
            "demo track '{}' clips must contain compiled notes",
            trk.id
        );
        assert!(
            trk.score_diagnostics.is_empty(),
            "demo track '{}' must have 0 score/Scale-Lock diagnostics, got {:?}",
            trk.id,
            trk.score_diagnostics
        );

        let rack = trk
            .rack
            .as_ref()
            .expect("demo track must carry an authored CoreRackSpec");
        assert_eq!(rack.macros.len(), 8, "demo track '{}' must expose 8 Smart Macros", trk.id);

        if let RackInstrumentKind::Core(k) = rack.instrument.kind {
            seen_instruments.insert(k);
        }
        for fx in rack.fx_chain.iter() {
            if let RackFxKind::Core(fk) = fx.kind {
                seen_fx.insert(fk);
            }
        }
        if trk.sidechain.is_some() {
            saw_sidechain = true;
        }
    }

    assert_eq!(
        seen_instruments,
        BTreeSet::from(CoreInstrumentKind::ALL),
        "demo session must exercise all 4 Core Instruments"
    );
    assert_eq!(
        seen_fx,
        BTreeSet::from(CoreFxKind::ALL),
        "demo session must exercise all 5 Core FX"
    );
    assert!(saw_sidechain, "demo session must include sidechain routing");

    // Verify 0-byte-drift `.isor/` persistence across `session.toml`, `mixer.toml`, 4 `.score`s, and 4 `.rack.toml`s!
    let tmp = TempIsorDir::new("demo_roundtrip")?;
    let dir_1 = tmp.isor_path("midnight_showcase_1.isor");
    let dir_2 = tmp.isor_path("midnight_showcase_2.isor");

    save_isor_folder(&dir_1, &demo)?;
    let reloaded = load_isor_folder(&dir_1, DEFAULT_SAMPLE_RATE)?;
    assert_eq!(reloaded, demo);

    save_isor_folder(&dir_2, &reloaded)?;

    let mut checked_files = vec![
        PathBuf::from(SESSION_TOML_FILE),
        PathBuf::from(MIXER_TOML_FILE),
    ];
    for id in ["trk_drums", "trk_keys", "trk_bass", "trk_atmos"] {
        checked_files.push(PathBuf::from(SCORES_DIR).join(format!("{id}.score")));
        checked_files.push(PathBuf::from(RACKS_DIR).join(format!("{id}.rack.toml")));
    }

    for rel in checked_files {
        let b1 = fs::read(dir_1.join(&rel))?;
        let b2 = fs::read(dir_2.join(&rel))?;
        assert_eq!(
            b1,
            b2,
            "0-byte-drift violation on demo file {}",
            rel.display()
        );
    }

    Ok(())
}
