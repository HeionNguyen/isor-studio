use std::collections::BTreeMap;
use std::sync::Arc;

use isor_core::{
    AssetId, BarBeat, ClipId, DEFAULT_PPQ, DeviceId, NoteId, Pitch, PitchClass, RevisionId,
    SamplePos, Scale, ScaleMode, SectionId, Tick, TimeSignature, TrackId,
};
use isor_protocol::{
    AbSlot, AcousticMetricsReport, AcousticReport, AcousticWarningKind, AcousticWarningSeverity,
    ActionPill, ActionPillId, ActionPillTarget, AnalysisBounceMetricsArgs, AutomationCurveShape,
    AutomationLaneSnapshot, AutomationPointSpec, BackendEvent, CatalogSearchPluginsArgs,
    CatalogSearchSamplesArgs, ChordSetProgressionArgs, ChordTrackTomlDto, CoreFxKind,
    CoreInstrumentKind, CrewRole, FormatError, InspectRangeArgs, KeySignatureTomlDto,
    LOW_END_MASKING_MAX_HZ, LOW_END_MASKING_MIN_HZ, ListStarterPresetsArgs, LoopRange,
    LowEndMaskingAlert, MacroBinding, MacroTargetDevice, MacroTargetRef, MasterBusTomlDto,
    McpMutationResult, McpToolId, MixerConfigureRoutingArgs, MixerSetStripsArgs, MixerStripTomlDto,
    MixerTomlDto, MixerWriteAutomationArgs, MockStudioBackend, MusicalContextSieve,
    MusicalDiffBarState, MusicalDiffSummary, MusicalSieveQuery, PluginFormatFilter,
    PluginSearchKind, PreviewAcousticUpdate, ProjectCommand, ProtocolError, QuickChoiceOption,
    QuickChoicePrompt, RackConfigureChainArgs, RackFxSpec, RackInstrumentSpec, RackParamUpdate,
    RackSetParamsAndMacrosArgs, ReportQuickChoicesArgs, SIEVE_HEADER_V1, SIEVE_MAX_TOKENS_CAP,
    ScoreClipTransform, ScoreCompileFailureDto, ScoreDeleteClipArgs, ScoreToolDiagnostic,
    ScoreTransformClipArgs, ScoreWriteClipArgs, SectionTomlDto, SectionUpsertMapArgs, SendRoute,
    SessionSetGlobalsArgs, SessionTomlDto, SessionViewSnapshot, SidechainSourceTomlDto,
    SieveAcousticAlert, StarterPresetCategory, StudioBackendHandle,
    TRUE_PEAK_WARNING_THRESHOLD_DBTP, TrackAcousticWarning, TrackKind, TrackManageRosterArgs,
    TrackPeakMetric, TrackSnapshot, TrackTomlDto, TurnId, draft2020_12_object_schema,
    estimate_sieve_tokens, parse_chord_progression_dsl, schemars, serde_json,
    validate_role_isor_write_path,
};

#[test]
fn core_primitives_derive_draft2020_12_json_schemas() {
    #[derive(schemars::JsonSchema)]
    #[allow(dead_code)]
    struct CoreSchemaBundle {
        track_id: TrackId,
        section_id: SectionId,
        clip_id: ClipId,
        device_id: DeviceId,
        asset_id: AssetId,
        note_id: NoteId,
        revision_id: RevisionId,
        pitch_class: PitchClass,
        pitch: Pitch,
        scale_mode: ScaleMode,
        scale: Scale,
        bar_beat: BarBeat,
        time_signature: TimeSignature,
        tick: Tick,
        sample_pos: SamplePos,
    }

    let schema = draft2020_12_object_schema::<CoreSchemaBundle>().expect("core bundle schema");
    assert_eq!(
        schema.get("type").and_then(serde_json::Value::as_str),
        Some("object")
    );
    let props = schema
        .get("properties")
        .and_then(serde_json::Value::as_object)
        .expect("properties map");
    for key in [
        "track_id",
        "section_id",
        "clip_id",
        "device_id",
        "asset_id",
        "note_id",
        "revision_id",
        "pitch_class",
        "pitch",
        "scale_mode",
        "scale",
        "bar_beat",
        "time_signature",
        "tick",
        "sample_pos",
    ] {
        assert!(props.contains_key(key), "missing property {key}");
    }
}

#[test]
fn all_18_mcp_tools_expose_valid_draft2020_12_object_schemas_and_role_matrix() {
    assert_eq!(McpToolId::ALL.len(), 18);

    let mut seen_names = std::collections::BTreeSet::new();
    for tool in McpToolId::ALL {
        let wire = tool.as_str();
        assert!(seen_names.insert(wire), "duplicate tool wire name {wire}");
        assert_eq!(McpToolId::from_wire_name(wire), Some(tool));
        assert!(!tool.description().trim().is_empty());

        let json_roundtrip: McpToolId =
            serde_json::from_value(serde_json::to_value(tool).expect("serialize McpToolId"))
                .expect("deserialize McpToolId");
        assert_eq!(json_roundtrip, tool);

        let schema = tool
            .input_json_schema()
            .expect("Draft 2020-12 object schema");
        assert_eq!(
            schema.get("type").and_then(serde_json::Value::as_str),
            Some("object"),
            "tool {wire} root schema must have type == 'object'"
        );
        assert!(
            !schema.contains_key("title") && !schema.contains_key("description"),
            "tool {wire} root schema must strip top-level title/description"
        );
        assert!(
            schema
                .get("properties")
                .and_then(serde_json::Value::as_object)
                .is_some(),
            "tool {wire} schema must expose an object properties map"
        );
    }
    assert_eq!(McpToolId::from_wire_name("unknown.tool"), None);

    // Role visibility counts: 7 / 6 / 7 / 7
    let producer_tools = McpToolId::tools_for_role(CrewRole::Producer);
    let composer_tools = McpToolId::tools_for_role(CrewRole::Composer);
    let sound_tools = McpToolId::tools_for_role(CrewRole::Sound);
    let mixer_tools = McpToolId::tools_for_role(CrewRole::Mixer);

    assert_eq!(producer_tools.len(), 7);
    assert_eq!(composer_tools.len(), 6);
    assert_eq!(sound_tools.len(), 7);
    assert_eq!(mixer_tools.len(), 7);

    // Shared 3 read-only tools are visible to all 4 roles
    for shared in [
        McpToolId::SessionInspectRange,
        McpToolId::CatalogListStarterPresets,
        McpToolId::SessionReportQuickChoices,
    ] {
        assert_eq!(shared.exclusive_owner(), None);
        assert!(shared.is_read_only());
        assert!(!shared.mutates_preview_state());
        for role in CrewRole::ALL {
            assert!(shared.is_allowed_for(role));
        }
    }

    // Exclusive ownership matrix across the remaining 15 tools
    for tool in McpToolId::ALL {
        if let Some(owner) = tool.exclusive_owner() {
            for role in CrewRole::ALL {
                assert_eq!(
                    tool.is_allowed_for(role),
                    role == owner,
                    "tool {tool} owner={owner:?} role={role:?}"
                );
            }
        }
    }

    // Check expected properties on representative schemas across all 4 roles
    let inspect_schema = McpToolId::SessionInspectRange
        .input_json_schema()
        .expect("schema");
    let inspect_props = inspect_schema["properties"].as_object().expect("props");
    assert!(inspect_props.contains_key("bar_start"));
    assert!(inspect_props.contains_key("bar_end"));
    assert!(inspect_props.contains_key("track_ids"));

    let write_clip_schema = McpToolId::ScoreWriteClip
        .input_json_schema()
        .expect("schema");
    let write_clip_props = write_clip_schema["properties"].as_object().expect("props");
    for field in [
        "track_id",
        "clip_id",
        "bar_start",
        "length_bars",
        "isor_score_dsl",
    ] {
        assert!(write_clip_props.contains_key(field));
    }

    let rack_schema = McpToolId::RackConfigureChain
        .input_json_schema()
        .expect("schema");
    let rack_props = rack_schema["properties"].as_object().expect("props");
    for field in ["track_id", "instrument_spec", "fx_chain_specs"] {
        assert!(rack_props.contains_key(field));
    }

    let auto_schema = McpToolId::MixerWriteAutomation
        .input_json_schema()
        .expect("schema");
    let auto_props = auto_schema["properties"].as_object().expect("props");
    for field in ["track_id", "target_param", "curve_points"] {
        assert!(auto_props.contains_key(field));
    }
}

#[test]
fn crew_role_parsing_and_isor_write_path_security_matrix() {
    assert_eq!(CrewRole::Producer.as_str(), "producer");
    assert_eq!(CrewRole::Composer.mention_tag(), "@composer");
    assert_eq!(CrewRole::Sound.owned_isor_glob(), "racks/*.rack.toml");
    assert_eq!(CrewRole::Mixer.owned_isor_glob(), "mixer.toml");

    assert_eq!(CrewRole::parse_role("producer"), Ok(CrewRole::Producer));
    assert_eq!(CrewRole::parse_role("  @CoMpOsEr "), Ok(CrewRole::Composer));
    assert_eq!(CrewRole::parse_role("@SOUND"), Ok(CrewRole::Sound));
    assert_eq!(CrewRole::parse_role("MIXER"), Ok(CrewRole::Mixer));
    assert!(matches!(
        CrewRole::parse_role("@mastering"),
        Err(FormatError::UnknownCrewRole(_))
    ));

    // Positive ownership matrix
    assert_eq!(
        validate_role_isor_write_path(CrewRole::Producer, "session.toml"),
        Ok(())
    );
    assert_eq!(
        validate_role_isor_write_path(CrewRole::Composer, "scores/trk_drums.score"),
        Ok(())
    );
    assert_eq!(
        validate_role_isor_write_path(CrewRole::Sound, "racks/trk_rhodes.rack.toml"),
        Ok(())
    );
    assert_eq!(
        validate_role_isor_write_path(CrewRole::Mixer, "mixer.toml"),
        Ok(())
    );

    // Cross-role rejections (@composer denied mixer.toml, racks/*, session.toml, etc.)
    for forbidden in ["mixer.toml", "racks/trk.rack.toml", "session.toml"] {
        assert!(!CrewRole::Composer.can_write_isor_path(forbidden));
        assert!(matches!(
            validate_role_isor_write_path(CrewRole::Composer, forbidden),
            Err(ProtocolError::PermissionDenied {
                role: CrewRole::Composer,
                ..
            })
        ));
    }
    assert!(matches!(
        validate_role_isor_write_path(CrewRole::Producer, "mixer.toml"),
        Err(ProtocolError::PermissionDenied {
            role: CrewRole::Producer,
            ..
        })
    ));
    assert!(matches!(
        validate_role_isor_write_path(CrewRole::Sound, "scores/trk.score"),
        Err(ProtocolError::PermissionDenied {
            role: CrewRole::Sound,
            ..
        })
    ));
    assert!(matches!(
        validate_role_isor_write_path(CrewRole::Mixer, "session.toml"),
        Err(ProtocolError::PermissionDenied {
            role: CrewRole::Mixer,
            ..
        })
    ));

    // Nested subdirectory & empty-stem rejections
    for bad_sub in [
        "scores/sub/a.score",
        "scores/.score",
        "scores/a.toml",
        "racks/sub/a.rack.toml",
        "racks/.rack.toml",
        "racks/a.score",
    ] {
        for role in CrewRole::ALL {
            assert!(
                validate_role_isor_write_path(role, bad_sub).is_err(),
                "role {role} must reject '{bad_sub}'"
            );
        }
    }

    // Path traversal, absolute path, backslash, and NUL byte rejections
    for unsafe_path in [
        "../session.toml",
        "scores/../mixer.toml",
        "/tmp/session.toml",
        "scores\\trk.score",
        "scores/trk\0.score",
        "",
        " session.toml ",
    ] {
        for role in CrewRole::ALL {
            assert!(
                matches!(
                    validate_role_isor_write_path(role, unsafe_path),
                    Err(ProtocolError::Format(
                        FormatError::InvalidRelativePath { .. }
                    ))
                ),
                "role {role} must reject traversal/unsafe path '{unsafe_path:?}'"
            );
        }
    }
}

#[test]
fn chord_progression_dsl_parses_bar_durations_and_sub_bar_divisions() {
    let (end_bar, events) = parse_chord_progression_dsl(9, "Fm9:2 | Cm7:2 | DbMaj7:2 | C7alt:2", 4)
        .expect("valid 8-bar progression");
    assert_eq!(end_bar, 17);
    assert_eq!(events.len(), 4);
    assert_eq!(events[0].position, BarBeat::new(9, 1, 0));
    assert_eq!(events[0].symbol.as_ref(), "Fm9");
    assert_eq!(events[1].position, BarBeat::new(11, 1, 0));
    assert_eq!(events[1].symbol.as_ref(), "Cm7");
    assert_eq!(events[2].position, BarBeat::new(13, 1, 0));
    assert_eq!(events[2].symbol.as_ref(), "DbMaj7");
    assert_eq!(events[3].position, BarBeat::new(15, 1, 0));
    assert_eq!(events[3].symbol.as_ref(), "C7alt");

    // Default 1-bar duration + sub-bar harmonic rhythm
    let (end_bar_sub, sub_events) =
        parse_chord_progression_dsl(1, "Dm7 G7 | CMaj7", 4).expect("sub-bar chords");
    assert_eq!(end_bar_sub, 3);
    assert_eq!(sub_events.len(), 3);
    assert_eq!(sub_events[0].position, BarBeat::new(1, 1, 0));
    assert_eq!(sub_events[1].position, BarBeat::new(1, 3, 0));
    assert_eq!(sub_events[2].position, BarBeat::new(2, 1, 0));

    // Rejections
    assert!(parse_chord_progression_dsl(0, "Fm9:2", 4).is_err());
    assert!(parse_chord_progression_dsl(1, "   ", 4).is_err());
    assert!(parse_chord_progression_dsl(1, "Fm9:0", 4).is_err());
    assert!(parse_chord_progression_dsl(1, "Fm9:2 | ", 4).is_err());
    assert!(parse_chord_progression_dsl(1, "123bad:2", 4).is_err());
    assert!(parse_chord_progression_dsl(1, "Dm7 G7 Am7", 4).is_err());
}

#[test]
fn serde_try_from_enforces_domain_bounds_across_tool_args_sieve_pills_and_routing() {
    // 1. InspectRangeArgs
    assert!(
        serde_json::from_value::<InspectRangeArgs>(serde_json::json!({
            "bar_start": 5,
            "bar_end": 5
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<InspectRangeArgs>(serde_json::json!({
            "bar_start": 0,
            "bar_end": 4
        }))
        .is_err()
    );
    let valid_inspect: InspectRangeArgs = serde_json::from_value(serde_json::json!({
        "bar_start": 1,
        "bar_end": 9
    }))
    .expect("valid inspect");
    assert_eq!(valid_inspect.bar_start, 1);
    assert_eq!(valid_inspect.bar_end, 9);

    // 2. ListStarterPresetsArgs
    let presets_args: ListStarterPresetsArgs =
        serde_json::from_value(serde_json::json!({"category": "groove"})).expect("valid category");
    assert_eq!(presets_args.category, Some(StarterPresetCategory::Groove));

    // 3. ReportQuickChoicesArgs & QuickChoicePrompt
    assert!(
        serde_json::from_value::<ReportQuickChoicesArgs>(serde_json::json!({
            "question": "Pick style",
            "options": []
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<QuickChoicePrompt>(serde_json::json!({
            "role": "producer",
            "question": "   ",
            "options": [{"id": "a", "label": "Warm"}]
        }))
        .is_err()
    );
    // 7 options rejected (cap is 6)
    let seven_opts: Vec<serde_json::Value> = (1..=7)
        .map(|i| serde_json::json!({"id": format!("opt_{i}"), "label": format!("Option {i}")}))
        .collect();
    assert!(
        serde_json::from_value::<QuickChoicePrompt>(serde_json::json!({
            "role": "producer",
            "question": "Which groove?",
            "options": seven_opts
        }))
        .is_err()
    );
    // Duplicate option ID rejected
    assert!(
        serde_json::from_value::<QuickChoicePrompt>(serde_json::json!({
            "role": "producer",
            "question": "Which groove?",
            "options": [
                {"id": "dup", "label": "A"},
                {"id": "dup", "label": "B"}
            ]
        }))
        .is_err()
    );

    // 4. SessionSetGlobalsArgs
    assert!(serde_json::from_value::<SessionSetGlobalsArgs>(serde_json::json!({})).is_err());
    assert!(
        serde_json::from_value::<SessionSetGlobalsArgs>(serde_json::json!({"bpm": 1200.0}))
            .is_err()
    );
    assert!(
        serde_json::from_value::<SessionSetGlobalsArgs>(serde_json::json!({"time_sig": "4/3"}))
            .is_err()
    );
    assert!(
        serde_json::from_value::<SessionSetGlobalsArgs>(serde_json::json!({"key_root": "H#"}))
            .is_err()
    );
    let globals: SessionSetGlobalsArgs = serde_json::from_value(serde_json::json!({
        "bpm": 86.0,
        "time_sig": "6/8",
        "key_root": "Bb",
        "scale_mode": "aeolian",
        "scale_lock": true
    }))
    .expect("valid globals");
    assert_eq!(
        globals.parsed_time_signature().expect("ts"),
        Some(TimeSignature::new(6, 8).expect("6/8"))
    );
    assert_eq!(
        globals.parsed_key_root().expect("root"),
        Some(PitchClass::As)
    );

    // 5. SectionUpsertMapArgs (empty and overlapping rejected; unsorted gets sorted)
    assert!(
        serde_json::from_value::<SectionUpsertMapArgs>(serde_json::json!({"sections": []}))
            .is_err()
    );
    assert!(
        serde_json::from_value::<SectionUpsertMapArgs>(serde_json::json!({
            "sections": [
                {"id": "sec_a", "name": "Intro", "bar_start": 1, "length_bars": 4},
                {"id": "sec_b", "name": "Verse", "bar_start": 4, "length_bars": 8}
            ]
        }))
        .is_err()
    );
    let sorted_map: SectionUpsertMapArgs = serde_json::from_value(serde_json::json!({
        "sections": [
            {"id": "sec_b", "name": "Verse", "bar_start": 5, "length_bars": 8, "energy_hint": "medium"},
            {"id": "sec_a", "name": "Intro", "bar_start": 1, "length_bars": 4, "energy_hint": "low"}
        ]
    }))
    .expect("valid section map");
    assert_eq!(sorted_map.sections[0].id.as_str(), "sec_a");
    assert_eq!(
        sorted_map.sections[1].energy_hint.as_deref(),
        Some("medium")
    );

    // 6. ChordSetProgressionArgs (meter-independent Deserialize + meter-aware parse_events) & 7. TrackManageRosterArgs
    let triple_args: ChordSetProgressionArgs = serde_json::from_value(serde_json::json!({
        "bar_start": 5,
        "chords_dsl": "Fm9 Bb7 EbMaj7 | Cm7"
    }))
    .expect("3-chords/bar progression must deserialize without assuming 4/4 meter");
    let roundtripped_triple: ChordSetProgressionArgs = serde_json::from_value(
        serde_json::to_value(&triple_args).expect("serialize ChordSetProgressionArgs"),
    )
    .expect("roundtrip ChordSetProgressionArgs");
    assert_eq!(roundtripped_triple, triple_args);

    let (end_bar_3_4, events_3_4) = roundtripped_triple
        .parse_events(3)
        .expect("3-chords/bar valid in 3/4");
    assert_eq!(end_bar_3_4, 7);
    assert_eq!(events_3_4.len(), 4);
    assert_eq!(events_3_4[0].position, BarBeat::new(5, 1, 0));
    assert_eq!(events_3_4[0].symbol.as_ref(), "Fm9");
    assert_eq!(events_3_4[1].position, BarBeat::new(5, 2, 0));
    assert_eq!(events_3_4[1].symbol.as_ref(), "Bb7");
    assert_eq!(events_3_4[2].position, BarBeat::new(5, 3, 0));
    assert_eq!(events_3_4[2].symbol.as_ref(), "EbMaj7");
    assert_eq!(events_3_4[3].position, BarBeat::new(6, 1, 0));
    assert_eq!(events_3_4[3].symbol.as_ref(), "Cm7");

    let (end_bar_6_8, events_6_8) = roundtripped_triple
        .parse_events(6)
        .expect("3-chords/bar valid in 6/8");
    assert_eq!(end_bar_6_8, 7);
    assert_eq!(events_6_8.len(), 4);
    assert_eq!(events_6_8[0].position, BarBeat::new(5, 1, 0));
    assert_eq!(events_6_8[1].position, BarBeat::new(5, 3, 0));
    assert_eq!(events_6_8[2].position, BarBeat::new(5, 5, 0));
    assert_eq!(events_6_8[3].position, BarBeat::new(6, 1, 0));

    assert!(
        matches!(
            roundtripped_triple.parse_events(4),
            Err(FormatError::InvalidChordEvent {
                reason: "sub-bar chord count must evenly divide beats_per_bar",
                ..
            })
        ),
        "3-chords/bar must fail parse_events(4) in 4/4 meter"
    );

    assert!(
        serde_json::from_value::<ChordSetProgressionArgs>(serde_json::json!({
            "bar_start": 1,
            "chords_dsl": ""
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<ChordSetProgressionArgs>(serde_json::json!({
            "bar_start": 0,
            "chords_dsl": "Fm9 Bb7 EbMaj7 | Cm7"
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<ChordSetProgressionArgs>(serde_json::json!({
            "bar_start": 1,
            "chords_dsl": "Fm9 123bad EbMaj7 | Cm7"
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<ChordSetProgressionArgs>(serde_json::json!({
            "bar_start": 1,
            "chords_dsl": "Fm9 | | Cm7"
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<ChordSetProgressionArgs>(serde_json::json!({
            "bar_start": 1,
            "chords_dsl": "Fm9:0 | Cm7"
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<ChordSetProgressionArgs>(serde_json::json!({
            "bar_start": u32::MAX,
            "chords_dsl": "Fm9"
        }))
        .is_err()
    );
    let thirty_three_chords = vec!["Cm7"; 33].join(" ");
    assert!(
        serde_json::from_value::<ChordSetProgressionArgs>(serde_json::json!({
            "bar_start": 1,
            "chords_dsl": thirty_three_chords
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<TrackManageRosterArgs>(serde_json::json!({"ops": []})).is_err()
    );
    assert!(
        serde_json::from_value::<TrackManageRosterArgs>(serde_json::json!({
            "ops": [{"op": "create_track", "track_id": "trk_1", "name": "   ", "kind": "midi"}]
        }))
        .is_err()
    );
    let roster_ok: TrackManageRosterArgs = serde_json::from_value(serde_json::json!({
        "ops": [
            {"op": "create_track", "track_id": "trk_bass", "name": "Sub Bass", "kind": "midi", "register_hint": "C1-C2"},
            {"op": "set_register_hint", "track_id": "trk_bass", "register_hint": "C1-C3"}
        ]
    }))
    .expect("valid roster ops");
    assert_eq!(roster_ok.ops.len(), 2);

    // 8–10. Score tool args & diagnostic payloads
    assert!(
        serde_json::from_value::<ScoreWriteClipArgs>(serde_json::json!({
            "track_id": "trk_keys",
            "clip_id": "clip_1",
            "bar_start": 1,
            "length_bars": 4,
            "isor_score_dsl": "   "
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<ScoreTransformClipArgs>(serde_json::json!({
            "track_id": "trk_keys",
            "clip_id": "clip_1",
            "transform": {"kind": "quantize", "resolution": "sixteenth", "strength": 1.5}
        }))
        .is_err()
    );
    assert!(serde_json::from_value::<ScoreTransformClipArgs>(serde_json::json!({
        "track_id": "trk_keys",
        "clip_id": "clip_1",
        "transform": {"kind": "velocity_scale", "factor": 1.2, "min_velocity": 100, "max_velocity": 50}
    }))
    .is_err());
    let tx_ok: ScoreTransformClipArgs = serde_json::from_value(serde_json::json!({
        "track_id": "trk_keys",
        "clip_id": "clip_1",
        "transform": {"kind": "transpose", "semitones": -12}
    }))
    .expect("valid transpose");
    assert_eq!(
        tx_ok.transform,
        ScoreClipTransform::Transpose { semitones: -12 }
    );
    let del_ok: ScoreDeleteClipArgs = serde_json::from_value(serde_json::json!({
        "track_id": "trk_keys",
        "clip_id": "clip_1"
    }))
    .expect("valid delete clip");
    assert_eq!(del_ok.clip_id.as_str(), "clip_1");
    assert!(
        serde_json::from_value::<ScoreCompileFailureDto>(serde_json::json!({
            "track_id": "trk_keys",
            "clip_id": "clip_1",
            "diagnostics": []
        }))
        .is_err()
    );
    let fail_dto = ScoreCompileFailureDto::new(
        TrackId::new("trk_keys").expect("id"),
        ClipId::new("clip_1").expect("id"),
        vec![
            ScoreToolDiagnostic::new(
                4,
                12,
                "Pitch F#4 violates F Aeolian Scale-Lock",
                Some("F4".to_owned()),
            )
            .expect("diag"),
        ],
    )
    .expect("compile failure dto");
    assert_eq!(
        fail_dto.diagnostics[0].suggested_pitch.as_deref(),
        Some("F4")
    );

    // 11–14. Catalog & Rack tool args
    let sample_args: CatalogSearchSamplesArgs =
        serde_json::from_value(serde_json::json!({"query": "kick"})).expect("default limit 8");
    assert_eq!(sample_args.limit, 8);
    assert!(
        serde_json::from_value::<CatalogSearchSamplesArgs>(serde_json::json!({
            "query": "kick",
            "limit": 65
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<CatalogSearchPluginsArgs>(serde_json::json!({
            "query": "  ",
            "kind": "instrument"
        }))
        .is_err()
    );
    let plugin_args: CatalogSearchPluginsArgs = serde_json::from_value(serde_json::json!({
        "query": "diva",
        "kind": "instrument",
        "format": "clap"
    }))
    .expect("plugin search args");
    assert_eq!(plugin_args.kind, PluginSearchKind::Instrument);
    assert_eq!(plugin_args.format, Some(PluginFormatFilter::Clap));

    // RackConfigureChainArgs rejects duplicate FX DeviceIds
    let inst = RackInstrumentSpec::core(CoreInstrumentKind::Keys);
    let fx_1 = RackFxSpec::core(
        DeviceId::new("fx_eq").expect("id"),
        CoreFxKind::ParametricEq4,
        true,
    )
    .expect("fx");
    assert!(
        RackConfigureChainArgs::new(
            TrackId::new("trk_keys").expect("id"),
            inst,
            vec![fx_1.clone(), fx_1]
        )
        .is_err()
    );

    // RackSetParamsAndMacrosArgs rejects empty and > 8 or duplicate macro slots
    assert!(
        serde_json::from_value::<RackSetParamsAndMacrosArgs>(serde_json::json!({
            "track_id": "trk_keys"
        }))
        .is_err()
    );
    let mac_dup = MacroBinding::new(
        1,
        "Warmth",
        0.5,
        vec![
            MacroTargetRef::new(MacroTargetDevice::Instrument, "cutoff_hz", 200.0, 4000.0)
                .expect("ref"),
        ],
    )
    .expect("macro");
    assert!(
        RackSetParamsAndMacrosArgs::new(
            TrackId::new("trk_keys").expect("id"),
            vec![
                RackParamUpdate::new(MacroTargetDevice::Instrument, "cutoff_hz", 1200.0)
                    .expect("upd")
            ],
            vec![mac_dup.clone(), mac_dup]
        )
        .is_err()
    );

    // 15–18. Analysis & Mixer tool args + SendRoute / AutomationLaneSnapshot
    let bounce_args: AnalysisBounceMetricsArgs = serde_json::from_value(serde_json::json!({
        "bar_start": 9,
        "bar_end": 17
    }))
    .expect("default include_per_track = true");
    assert!(bounce_args.include_per_track);
    assert!(
        serde_json::from_value::<AnalysisBounceMetricsArgs>(serde_json::json!({
            "bar_start": 9,
            "bar_end": 9
        }))
        .is_err()
    );
    let report = AcousticMetricsReport::new(
        9,
        17,
        -13.2,
        -11.5,
        -1.1,
        0,
        vec![
            TrackPeakMetric::new(TrackId::new("trk_drums").expect("id"), -3.2, -9.5).expect("peak"),
        ],
        vec![
            LowEndMaskingAlert::new(
                TrackId::new("trk_drums").expect("id"),
                TrackId::new("trk_bass").expect("id"),
                (45, 110),
                13,
                17,
                "Apply HPF or sidechain ducking",
            )
            .expect("masking"),
        ],
    )
    .expect("valid acoustic report");
    assert_eq!(report.low_end_masking_pairs.len(), 1);

    // MixerSetStripsArgs rejects both hpf_hz and clear_hpf = true, and no-op patch
    assert!(
        serde_json::from_value::<MixerSetStripsArgs>(serde_json::json!({
            "updates": [{"track_id": "trk_1", "hpf_hz": 120.0, "clear_hpf": true}]
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<MixerSetStripsArgs>(serde_json::json!({
            "updates": [{"track_id": "trk_1"}]
        }))
        .is_err()
    );
    let strips_ok: MixerSetStripsArgs = serde_json::from_value(serde_json::json!({
        "updates": [{"track_id": "trk_1", "gain_db": -3.5, "pan": -0.25, "hpf_hz": 120.0}]
    }))
    .expect("valid mixer strip patch");
    assert_eq!(strips_ok.updates[0].gain_db, Some(-3.5));

    // Self-send rejected across MixerSendSpec, SendRoute::new_for_source, TrackSnapshot, and MixerStripTomlDto
    assert!(
        serde_json::from_value::<MixerConfigureRoutingArgs>(serde_json::json!({
            "sends": [{"source_track": "trk_1", "bus_track": "trk_1", "level_db": -6.0}]
        }))
        .is_err()
    );
    assert!(matches!(
        SendRoute::new_for_source(
            &TrackId::new("trk_1").expect("id"),
            TrackId::new("trk_1").expect("id"),
            -6.0,
            false
        ),
        Err(FormatError::SelfSend(_))
    ));
    assert!(
        serde_json::from_value::<TrackSnapshot>(serde_json::json!({
            "id": "trk_1",
            "name": "Lead",
            "kind": "midi",
            "gain_db": 0.0,
            "pan": 0.0,
            "mute": false,
            "solo": false,
            "sends": [{"bus_track_id": "trk_1", "level_db": -6.0, "pre_fader": false}]
        }))
        .is_err()
    );
    let routing_ok: MixerConfigureRoutingArgs = serde_json::from_value(serde_json::json!({
        "sends": [{"source_track": "trk_keys", "bus_track": "bus_verb", "level_db": -9.0, "pre_fader": false}],
        "sidechain_links": [{"source_track": "trk_drums", "target_track": "trk_bass", "amount_db": -6.5}]
    }))
    .expect("valid routing");
    assert_eq!(routing_ok.sidechain_links[0].resolved_release_ms(), 120.0);

    // AutomationLaneSnapshot & MixerWriteAutomationArgs validation
    assert!(
        serde_json::from_value::<AutomationLaneSnapshot>(serde_json::json!({
            "target_param": "",
            "points": [{"bar": 1, "beat": 1, "tick": 0, "value": 0.5}]
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<AutomationLaneSnapshot>(serde_json::json!({
            "target_param": "gain_db",
            "points": []
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<MixerWriteAutomationArgs>(serde_json::json!({
            "track_id": "trk_1",
            "target_param": "gain_db",
            "curve_points": [
                {"bar": 1, "beat": 1, "tick": 0, "value": -6.0, "shape": "linear"},
                {"bar": 1, "beat": 1, "tick": 0, "value": -3.0, "shape": "smooth"}
            ]
        }))
        .is_err()
    );
    let auto_ok: MixerWriteAutomationArgs = serde_json::from_value(serde_json::json!({
        "track_id": "trk_1",
        "target_param": "macro.1",
        "curve_points": [
            {"bar": 5, "beat": 1, "tick": 0, "value": 0.8, "shape": "smooth"},
            {"bar": 1, "beat": 1, "tick": 0, "value": 0.2, "shape": "linear"}
        ]
    }))
    .expect("valid automation args");
    assert_eq!(auto_ok.curve_points[0].bar, 1);
    assert_eq!(auto_ok.curve_points[1].bar, 5);

    // MusicalSieveQuery & MusicalContextSieve bounds
    assert!(
        serde_json::from_value::<MusicalSieveQuery>(serde_json::json!({"max_tokens": 401}))
            .is_err()
    );
    assert!(
        serde_json::from_value::<MusicalSieveQuery>(serde_json::json!({"max_tokens": 32})).is_err()
    );
    let default_query: MusicalSieveQuery =
        serde_json::from_value(serde_json::json!({})).expect("default sieve query");
    assert_eq!(default_query.max_tokens, SIEVE_MAX_TOKENS_CAP);

    let alert = SieveAcousticAlert::new(
        "low_end_masking",
        Some((45, 110)),
        vec![
            TrackId::new("trk_drums").expect("id"),
            TrackId::new("trk_rhodes").expect("id"),
        ],
        Some((13, 17)),
        "suggest HPF @ 130Hz on trk_rhodes",
    )
    .expect("valid alert");
    assert_eq!(alert.band_hz, Some((45, 110)));

    let canonical_sieve_md = format!(
        "{SIEVE_HEADER_V1}\n\
         [SESSION] name=\"midnight-lofi\" rev=14 bpm=86.0 sig=4/4 key=\"F Minor (locked)\"\n\
         [FOCUS] bars=9..17 selected_tracks=[\"trk_rhodes\"] loop=on\n\
         [SECTIONS] Intro(1..5) | Verse1(5..13) | Chorus1(13..21)\n\
         [CHORDS 9..17] 9:Fm9 | 11:Cm7 | 13:DbMaj7 | 15:C7alt\n\
         [TRACKS]\n\
         - trk_drums (\"BoomBap Kit\") | inst=core.inst.drum | score=8bars | gain=-2.5dB pan=C"
    );
    let est = estimate_sieve_tokens(&canonical_sieve_md);
    assert!(est > 20 && est <= SIEVE_MAX_TOKENS_CAP);
    let valid_sieve = MusicalContextSieve::new(
        RevisionId::new(14),
        LoopRange::new(9, 17, true).expect("loop"),
        vec![TrackId::new("trk_rhodes").expect("id")],
        1,
        0,
        canonical_sieve_md.clone(),
    )
    .expect("valid sieve");
    assert_eq!(valid_sieve.estimated_tokens, est);

    // Reject missing header & > 400 tokens on MusicalContextSieve
    assert!(
        serde_json::from_value::<MusicalContextSieve>(serde_json::json!({
            "schema_version": 1,
            "revision_id": 14,
            "focus_bars": {"start_bar": 9, "end_bar": 17, "enabled": true},
            "included_track_count": 1,
            "truncated_track_count": 0,
            "estimated_tokens": 42,
            "markdown": "[SESSION] missing header"
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<MusicalContextSieve>(serde_json::json!({
            "schema_version": 1,
            "revision_id": 14,
            "focus_bars": {"start_bar": 9, "end_bar": 17, "enabled": true},
            "included_track_count": 1,
            "truncated_track_count": 0,
            "estimated_tokens": 401,
            "markdown": canonical_sieve_md
        }))
        .is_err()
    );
    let oversized_md = format!("{SIEVE_HEADER_V1}\n{}", "word ".repeat(500));
    assert!(estimate_sieve_tokens(&oversized_md) > SIEVE_MAX_TOKENS_CAP);
    assert!(
        MusicalContextSieve::new(
            RevisionId::new(1),
            LoopRange::new(1, 5, false).expect("loop"),
            Vec::new(),
            0,
            0,
            oversized_md
        )
        .is_err()
    );

    // ActionPill & McpMutationResult validation
    assert!(serde_json::from_value::<ActionPillId>(serde_json::json!(0)).is_err());
    assert!(
        serde_json::from_value::<ActionPill>(serde_json::json!({
            "id": 1,
            "role": "composer",
            "tool": "mixer.set_strips",
            "summary": "Illegal cross-role pill"
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<ActionPill>(serde_json::json!({
            "id": 1,
            "role": "composer",
            "tool": "score.write_clip",
            "summary": "Missing track for clip target",
            "target": {"clip_id": "clip_1"}
        }))
        .is_err()
    );

    let pill = ActionPill::new(
        ActionPillId::FIRST,
        Some(TurnId::new(3)),
        CrewRole::Composer,
        McpToolId::ScoreWriteClip,
        "Wrote 8-bar Rhodes voicings",
        ActionPillTarget::default()
            .with_bar_range(LoopRange::new(9, 17, true).expect("loop"))
            .with_clip(
                TrackId::new("trk_rhodes").expect("id"),
                ClipId::new("clip_verse").expect("id"),
            ),
        Some(RevisionId::new(15)),
    )
    .expect("valid pill");
    assert_eq!(pill.id.debug_selector(), "action-pill-1");
    assert_eq!(pill.id.next().as_u64(), 2);

    let mutation = McpMutationResult::new(
        McpToolId::ScoreWriteClip,
        CrewRole::Composer,
        RevisionId::new(15),
        "Wrote 8-bar Rhodes voicings",
        pill,
        Some("scores/trk_rhodes.score".to_owned()),
    )
    .expect("valid mutation result");
    assert_eq!(
        mutation.staged_file.as_deref(),
        Some("scores/trk_rhodes.score")
    );
}

#[test]
fn toml_pretty_roundtrip_succeeds_for_session_energy_hint_and_mixer_sends_automation_sidechain() {
    let sec_intro = SectionTomlDto::new(
        SectionId::new("sec_intro").expect("id"),
        "Intro",
        1,
        4,
        "#4F6D7A",
    )
    .expect("intro")
    .with_energy_hint("low_ambient")
    .expect("energy hint");
    let sec_drop = SectionTomlDto::new(
        SectionId::new("sec_drop").expect("id"),
        "Chorus",
        5,
        8,
        "#E06D53",
    )
    .expect("chorus")
    .with_energy_hint(Some("peak_full".to_owned()))
    .expect("energy hint");

    let trk_drums = TrackTomlDto::new(
        TrackId::new("trk_drums").expect("id"),
        "Drums",
        TrackKind::Midi,
        Some("percussion".to_owned()),
        Some("scores/trk_drums.score".to_owned()),
        Some("racks/trk_drums.rack.toml".to_owned()),
    )
    .expect("drums");
    let trk_bass = TrackTomlDto::new(
        TrackId::new("trk_bass").expect("id"),
        "Bass",
        TrackKind::Midi,
        Some("C1-C2".to_owned()),
        Some("scores/trk_bass.score".to_owned()),
        Some("racks/trk_bass.rack.toml".to_owned()),
    )
    .expect("bass");
    let bus_verb = TrackTomlDto::new(
        TrackId::new("bus_reverb").expect("id"),
        "Lush Verb Bus",
        TrackKind::Bus,
        None,
        None,
        Some("racks/bus_reverb.rack.toml".to_owned()),
    )
    .expect("bus");

    let session_dto = SessionTomlDto::new(
        "Midnight Lo-Fi",
        86.0,
        TimeSignature::COMMON_4_4,
        DEFAULT_PPQ,
        KeySignatureTomlDto::new("F", ScaleMode::Aeolian, true).expect("key"),
        vec![sec_intro, sec_drop],
        ChordTrackTomlDto {
            events: vec!["5.1: Fm9".to_owned(), "7.1: Cm7".to_owned()],
        },
        vec![trk_drums, trk_bass, bus_verb],
    )
    .expect("session dto");

    let session_toml =
        toml::to_string_pretty(&session_dto).expect("session toml::to_string_pretty");
    assert!(session_toml.contains("energy_hint = \"low_ambient\""));
    assert!(session_toml.contains("energy_hint = \"peak_full\""));
    let parsed_session: SessionTomlDto =
        toml::from_str(&session_toml).expect("roundtrip session.toml");
    assert_eq!(parsed_session, session_dto);
    let song_sec = parsed_session.sections[1]
        .to_song_section()
        .expect("to_song_section");
    assert_eq!(song_sec.energy_hint.as_deref(), Some("peak_full"));
    assert_eq!(
        SectionTomlDto::from_song_section(&song_sec),
        parsed_session.sections[1]
    );

    // MixerTomlDto with sidechain_source + sends + automation_lanes on the same strip
    let bass_strip = MixerStripTomlDto::new(
        TrackId::new("trk_bass").expect("id"),
        -3.0,
        0.0,
        false,
        false,
        Some(30.0),
        Some(
            SidechainSourceTomlDto::new(TrackId::new("trk_drums").expect("id"), -6.0, 140.0)
                .expect("sidechain"),
        ),
    )
    .expect("bass strip")
    .with_sends(vec![
        SendRoute::new(TrackId::new("bus_reverb").expect("id"), -12.5, false).expect("send"),
    ])
    .expect("with_sends")
    .with_automation_lanes(vec![
        AutomationLaneSnapshot::new(
            "gain_db",
            vec![
                AutomationPointSpec::new(1, 1, 0, -6.0, AutomationCurveShape::Linear)
                    .expect("pt 1"),
                AutomationPointSpec::new(5, 1, 0, -3.0, AutomationCurveShape::Smooth)
                    .expect("pt 2"),
            ],
        )
        .expect("lane"),
    ])
    .expect("with_automation_lanes");

    let mixer_dto = MixerTomlDto::new(
        MasterBusTomlDto::new(0.0, -1.0).expect("master"),
        vec![bass_strip],
    )
    .expect("mixer dto");

    let mixer_toml = toml::to_string_pretty(&mixer_dto)
        .expect("mixer toml::to_string_pretty must never trigger ValueAfterTable");
    let parsed_mixer: MixerTomlDto = toml::from_str(&mixer_toml).expect("roundtrip mixer.toml");
    assert_eq!(parsed_mixer, mixer_dto);

    // TrackSnapshot also serializes cleanly with sends & automation_lanes via TOML
    let mut track_snap = TrackSnapshot::new(
        TrackId::new("trk_bass").expect("id"),
        "Bass",
        TrackKind::Midi,
    )
    .expect("track snap");
    track_snap.sends = Arc::from(parsed_mixer.strips[0].sends.clone());
    track_snap.automation_lanes = Arc::from(parsed_mixer.strips[0].automation_lanes.clone());
    track_snap.validate().expect("track snap valid");
    let track_toml = toml::to_string_pretty(&track_snap).expect("track snap pretty toml");
    let parsed_track_snap: TrackSnapshot = toml::from_str(&track_toml).expect("parse track snap");
    assert_eq!(parsed_track_snap, track_snap);
}

#[test]
fn mock_studio_backend_handles_new_commands_action_pills_quick_choices_and_diff_bar_state() {
    let trk_keys_id = TrackId::new("trk_keys").expect("id");
    let bus_verb_id = TrackId::new("bus_verb").expect("id");

    let trk_keys =
        TrackSnapshot::new(trk_keys_id.clone(), "Rhodes", TrackKind::Midi).expect("keys");
    let bus_verb =
        TrackSnapshot::new(bus_verb_id.clone(), "Reverb Bus", TrackKind::Bus).expect("bus");

    let initial = SessionViewSnapshot {
        tracks: Arc::from([Arc::new(trk_keys), Arc::new(bus_verb)]),
        ..SessionViewSnapshot::default()
    };

    let backend = MockStudioBackend::new(initial);
    let rx = backend.subscribe_events();
    // Drain initial SnapshotUpdated event
    let first_evt = rx.try_recv().expect("initial snapshot event");
    assert!(matches!(first_evt, BackendEvent::SnapshotUpdated(_)));

    let clean_diff = MusicalDiffBarState::from_snapshot(&backend.snapshot());
    assert!(!clean_diff.visible);
    assert!(!clean_diff.undo_redo_locked);
    assert!(!clean_diff.has_peak_warning);

    // 1. SetTrackRegisterHint, SetTrackSends, UpsertTrackAutomation on base_state
    backend
        .send_command(ProjectCommand::SetTrackRegisterHint {
            track_id: trk_keys_id.clone(),
            register_hint: Some("C3-C5".to_owned()),
        })
        .expect("set register hint");
    assert!(
        backend
            .send_command(ProjectCommand::SetTrackSends {
                track_id: trk_keys_id.clone(),
                sends: vec![SendRoute::new(trk_keys_id.clone(), -6.0, false).expect("route")],
            })
            .is_err(),
        "self-send must be rejected"
    );
    backend
        .send_command(ProjectCommand::SetTrackSends {
            track_id: trk_keys_id.clone(),
            sends: vec![SendRoute::new(bus_verb_id.clone(), -8.5, true).expect("route")],
        })
        .expect("set sends");

    let lane_v1 = AutomationLaneSnapshot::new(
        "gain_db",
        vec![AutomationPointSpec::new(1, 1, 0, -4.0, AutomationCurveShape::Linear).expect("pt")],
    )
    .expect("lane v1");
    backend
        .send_command(ProjectCommand::UpsertTrackAutomation {
            track_id: trk_keys_id.clone(),
            lane: lane_v1,
        })
        .expect("upsert automation v1");

    let lane_v2 = AutomationLaneSnapshot::new(
        "gain_db",
        vec![
            AutomationPointSpec::new(1, 1, 0, -6.0, AutomationCurveShape::Linear).expect("pt1"),
            AutomationPointSpec::new(5, 1, 0, -2.0, AutomationCurveShape::Smooth).expect("pt2"),
        ],
    )
    .expect("lane v2");
    backend
        .send_command(ProjectCommand::UpsertTrackAutomation {
            track_id: trk_keys_id.clone(),
            lane: lane_v2,
        })
        .expect("upsert automation v2");

    let snap_after_base = backend.snapshot();
    assert_eq!(
        snap_after_base.tracks[0].register_hint.as_deref(),
        Some("C3-C5")
    );
    assert_eq!(snap_after_base.tracks[0].sends.len(), 1);
    assert_eq!(snap_after_base.tracks[0].sends[0].level_db, -8.5);
    assert!(snap_after_base.tracks[0].sends[0].pre_fader);
    assert_eq!(snap_after_base.tracks[0].automation_lanes.len(), 1);
    assert_eq!(
        snap_after_base.tracks[0].automation_lanes[0].points.len(),
        2
    );
    assert!(snap_after_base.can_undo);

    // 2. Preview branch + acoustic metrics + Undo/Redo lock + MusicalDiffBarState
    assert!(
        backend
            .set_preview_acoustic_metrics(Some(-12.0), Some(-1.0), 0)
            .is_err(),
        "setting preview acoustic metrics without active preview must fail"
    );
    backend
        .send_command(ProjectCommand::BeginPreview {
            summary: "@mixer balanced Chorus loudness".to_owned(),
        })
        .expect("begin preview");
    assert!(backend.send_command(ProjectCommand::Undo).is_err());
    assert!(backend.send_command(ProjectCommand::Redo).is_err());

    backend
        .set_preview_acoustic_metrics(Some(-11.8), Some(0.4), 12)
        .expect("set preview metrics");
    let preview_snap = backend.snapshot();
    assert!(!preview_snap.can_undo);
    assert!(!preview_snap.can_redo);
    assert_eq!(preview_snap.active_ab_slot, AbSlot::PreviewB);

    let diff_bar = MusicalDiffBarState::from_snapshot(&preview_snap);
    assert!(diff_bar.visible);
    assert!(diff_bar.undo_redo_locked);
    assert_eq!(diff_bar.summary.as_ref(), "@mixer balanced Chorus loudness");
    assert_eq!(diff_bar.integrated_lufs, Some(-11.8));
    assert_eq!(diff_bar.true_peak_dbtp, Some(0.4));
    assert_eq!(diff_bar.clipped_samples, 12);
    assert!(diff_bar.has_peak_warning);

    // Safe metrics clear peak warning
    backend
        .set_preview_acoustic_metrics(Some(-13.5), Some(-1.0), 0)
        .expect("set safe metrics");
    let safe_diff_bar = MusicalDiffBarState::from_snapshot(&backend.snapshot());
    assert!(!safe_diff_bar.has_peak_warning);

    // 3. Emit ActionPill and QuickChoicePrompt events
    while rx.try_recv().is_ok() {}
    let pill = ActionPill::new(
        ActionPillId::FIRST,
        Some(TurnId::new(1)),
        CrewRole::Mixer,
        McpToolId::MixerSetStrips,
        "Trimmed Rhodes -2.0 dB and set HPF @ 130 Hz",
        ActionPillTarget::default()
            .with_bar_range(LoopRange::new(9, 17, true).expect("loop"))
            .with_track(trk_keys_id.clone()),
        Some(backend.snapshot().revision_id),
    )
    .expect("pill");
    backend.emit_action_pill(pill.clone());

    let prompt = QuickChoicePrompt::new(
        Some(TurnId::new(1)),
        CrewRole::Producer,
        "Choose Chorus drum feel:",
        vec![
            QuickChoiceOption::new(
                "boom_bap",
                "Classic Boom-Bap",
                Some(Arc::from("Laid-back 58% swing")),
            )
            .expect("opt1"),
            QuickChoiceOption::new("half_time", "Half-Time Trap", None).expect("opt2"),
        ],
    )
    .expect("prompt");
    backend.emit_quick_choices(prompt.clone());

    assert_eq!(backend.recorded_action_pills(), vec![pill.clone()]);
    assert_eq!(backend.recorded_quick_choices(), vec![prompt.clone()]);
    assert_eq!(rx.try_recv(), Ok(BackendEvent::ActionPillAdded(pill)));
    assert_eq!(
        rx.try_recv(),
        Ok(BackendEvent::QuickChoicesReported(prompt))
    );

    // 4. AcceptPreview unlocks Undo and hides MusicalDiffBarState; removing bus cleans dangling sends
    backend
        .send_command(ProjectCommand::AcceptPreview)
        .expect("accept preview");
    let accepted = backend.snapshot();
    assert!(!accepted.has_pending_preview);
    assert!(accepted.can_undo);
    assert!(!MusicalDiffBarState::from_snapshot(&accepted).visible);

    backend
        .send_command(ProjectCommand::RemoveTrack {
            track_id: bus_verb_id,
        })
        .expect("remove bus track");
    assert!(backend.snapshot().tracks[0].sends.is_empty());

    let _ = BTreeMap::<String, f64>::new();
}

#[test]
fn slice08_acoustic_report_ab_diff_deltas_warnings_and_backward_compat() {
    assert_eq!(TRUE_PEAK_WARNING_THRESHOLD_DBTP, -0.3);
    assert_eq!(LOW_END_MASKING_MIN_HZ, 40);
    assert_eq!(LOW_END_MASKING_MAX_HZ, 160);

    let trk_drums = TrackId::new("trk_drums").expect("drums id");
    let trk_bass = TrackId::new("trk_bass").expect("bass id");
    let trk_keys = TrackId::new("trk_keys").expect("keys id");

    // 1. Backward-compatible deserialization of legacy JSON without Slice 08 optional fields
    let legacy_peak: TrackPeakMetric =
        serde_json::from_str(r#"{"track_id":"trk_drums","peak_dbfs":-2.4,"rms_dbfs":-9.1}"#)
            .expect("legacy TrackPeakMetric");
    assert_eq!(legacy_peak.true_peak_dbtp, None);
    assert_eq!(legacy_peak.clipped_samples, 0);
    assert!(!legacy_peak.is_clipping());

    let legacy_mask: LowEndMaskingAlert = serde_json::from_str(
        r#"{"track_a":"trk_drums","track_b":"trk_bass","band_hz":[45,140],"bar_start":1,"bar_end":5,"suggestion":"HPF"}"#,
    )
    .expect("legacy LowEndMaskingAlert");
    assert_eq!(legacy_mask.peak_clash_hz, None);
    assert_eq!(legacy_mask.overlap_db, None);

    let legacy_diff: MusicalDiffSummary = serde_json::from_str(
        r#"{"base_revision":1,"preview_revision":2,"summary":"Legacy diff","integrated_lufs":-14.0,"true_peak_dbtp":-1.0,"clipped_samples":0}"#,
    )
    .expect("legacy MusicalDiffSummary");
    assert_eq!(legacy_diff.lufs_delta(), None);
    assert_eq!(legacy_diff.true_peak_delta_dbtp(), None);
    assert!(!legacy_diff.has_peak_warning());
    assert!(!legacy_diff.has_low_end_masking());

    // 2. Spectral masking validation (`40..=160 Hz`) and `TrackPeakMetric::is_clipping()` (`-0.3 dBTP`)
    assert!(
        LowEndMaskingAlert::new(
            trk_drums.clone(),
            trk_bass.clone(),
            (40, 160),
            1,
            5,
            "Apply HPF"
        )
        .expect("alert")
        .with_spectral_details(Some(25.0), Some(-12.0))
        .is_err(),
        "peak_clash_hz below 40 Hz must fail validation"
    );
    assert!(
        LowEndMaskingAlert::new(
            trk_drums.clone(),
            trk_bass.clone(),
            (40, 160),
            1,
            5,
            "Apply HPF"
        )
        .expect("alert")
        .with_spectral_details(Some(200.0), Some(-12.0))
        .is_err(),
        "peak_clash_hz above 160 Hz must fail validation"
    );
    assert!(
        TrackAcousticWarning::new(
            trk_drums.clone(),
            AcousticWarningKind::Clipping,
            AcousticWarningSeverity::Critical,
            "   "
        )
        .is_err(),
        "blank TrackAcousticWarning detail must fail validation"
    );

    let drums_hot =
        TrackPeakMetric::new_detailed(trk_drums.clone(), -0.5, -6.0, Some(-0.2), 0).expect("hot");
    assert!(
        drums_hot.is_clipping(),
        "true_peak_dbtp > -0.3 dBTP must flag clipping"
    );
    let bass_safe =
        TrackPeakMetric::new_detailed(trk_bass.clone(), -3.0, -10.5, Some(-0.3), 0).expect("safe");
    assert!(
        !bass_safe.is_clipping(),
        "true_peak_dbtp == -0.3 dBTP with 0 clips must not flag clipping"
    );

    // 3. Unified `AcousticReport` + `PreviewAcousticUpdate::from_reports` + `MockStudioBackend`
    let base_report: AcousticReport = AcousticReport::new(
        1,
        5,
        -15.9,
        -14.5,
        -0.2,
        4,
        vec![drums_hot.clone()],
        Vec::new(),
    )
    .expect("base report");

    let masking = LowEndMaskingAlert::new(
        trk_drums.clone(),
        trk_bass.clone(),
        (40, 160),
        1,
        5,
        "Apply HPF @ 120Hz or sidechain ducking on trk_bass",
    )
    .expect("masking")
    .with_spectral_details(Some(60.0), Some(-14.2))
    .expect("spectral details");

    let preview_report: AcousticReport = AcousticReport::new(
        1,
        5,
        -14.1,
        -12.8,
        -1.1,
        0,
        vec![drums_hot, bass_safe],
        vec![masking],
    )
    .expect("preview report");

    assert!(!preview_report.has_peak_warning());
    assert!(preview_report.has_low_end_masking());
    assert_eq!(preview_report.clipping_track_ids(), vec![trk_drums.clone()]);
    assert_eq!(
        preview_report.masking_track_ids(),
        vec![trk_drums.clone(), trk_bass.clone()]
    );
    let warnings = preview_report.track_warnings();
    assert!(warnings.iter().any(|w| {
        w.track_id == trk_drums
            && w.kind == AcousticWarningKind::TruePeakOver
            && w.severity == AcousticWarningSeverity::Critical
    }));
    assert!(warnings.iter().any(|w| {
        w.track_id == trk_bass
            && w.kind == AcousticWarningKind::LowEndMasking
            && w.severity == AcousticWarningSeverity::Warning
    }));

    let initial = SessionViewSnapshot {
        tracks: Arc::from([
            Arc::new(TrackSnapshot::new(trk_drums.clone(), "Drums", TrackKind::Midi).expect("d")),
            Arc::new(TrackSnapshot::new(trk_bass.clone(), "Bass", TrackKind::Midi).expect("b")),
            Arc::new(TrackSnapshot::new(trk_keys.clone(), "Keys", TrackKind::Midi).expect("k")),
        ]),
        ..SessionViewSnapshot::default()
    };
    let backend = MockStudioBackend::new(initial);
    backend
        .send_command(ProjectCommand::BeginPreview {
            summary: "@mixer balanced chorus".to_owned(),
        })
        .expect("begin preview");
    backend
        .set_preview_acoustic_reports(&preview_report, Some(&base_report))
        .expect("apply preview reports");

    let snap = backend.snapshot();
    let diff = snap.pending_diff.as_ref().expect("pending diff");
    assert_eq!(diff.integrated_lufs, Some(-14.1));
    assert_eq!(diff.base_integrated_lufs, Some(-15.9));
    assert_eq!(diff.lufs_delta(), Some(1.8));
    assert_eq!(diff.true_peak_dbtp, Some(-1.1));
    assert_eq!(diff.base_true_peak_dbtp, Some(-0.2));
    assert_eq!(diff.true_peak_delta_dbtp(), Some(-0.9));
    assert_eq!(diff.low_end_masking_count, 1);
    assert!(diff.has_low_end_masking());
    assert!(diff.has_peak_warning());
    assert!(!diff.has_master_peak_warning());
    assert!(diff.is_track_clipping(&trk_drums));
    assert!(!diff.is_track_clipping(&trk_keys));
    assert!(diff.is_track_masking(&trk_drums));
    assert!(diff.is_track_masking(&trk_bass));
    assert!(!diff.is_track_masking(&trk_keys));

    let bar_state = MusicalDiffBarState::from_snapshot(&snap);
    assert_eq!(bar_state.lufs_delta, Some(1.8));
    assert_eq!(bar_state.true_peak_delta_dbtp, Some(-0.9));
    assert!(bar_state.has_peak_warning);
    assert!(bar_state.has_low_end_masking_warning);
    assert_eq!(bar_state.low_end_masking_count, 1);
    assert!(bar_state.low_end_masking_summary.is_some());

    // Authoritative recomputation on wire deserialization (tampered booleans/deltas ignored)
    let mut tampered = serde_json::to_value(&bar_state).expect("serialize bar state");
    tampered["has_peak_warning"] = serde_json::json!(false);
    tampered["has_low_end_masking_warning"] = serde_json::json!(false);
    tampered["lufs_delta"] = serde_json::json!(99.0);
    let roundtrip: MusicalDiffBarState =
        serde_json::from_value(tampered).expect("deserialize bar state");
    assert_eq!(roundtrip, bar_state);

    // Clean PreviewAcousticUpdate clears all warnings
    backend
        .set_preview_acoustic_update(PreviewAcousticUpdate {
            integrated_lufs: Some(-14.0),
            true_peak_dbtp: Some(-1.2),
            clipped_samples: 0,
            base_integrated_lufs: Some(-15.5),
            base_true_peak_dbtp: Some(-0.4),
            low_end_masking_count: 0,
            low_end_masking_summary: None,
            clipping_tracks: Vec::new(),
            masking_tracks: Vec::new(),
        })
        .expect("apply clean update");
    let clean_bar = MusicalDiffBarState::from_snapshot(&backend.snapshot());
    assert!(!clean_bar.has_peak_warning);
    assert!(!clean_bar.has_low_end_masking_warning);
    assert_eq!(clean_bar.lufs_delta, Some(1.5));
    assert_eq!(clean_bar.true_peak_delta_dbtp, Some(-0.8));
}
