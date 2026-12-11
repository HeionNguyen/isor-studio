use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;

use isor_protocol::{
    AcpHarnessConfig, AcpHarnessKind, BackendEvent, CrewChatRequest, CrewRole, CrewRoutingMode,
    CrewTurnEvent, DEFAULT_ACP_IDLE_TTL_MS, DEFAULT_ACP_SHUTDOWN_GRACE_MS,
    DEFAULT_MAX_CREW_HANDOFF_HOPS, FormatError, MAX_ACP_IDLE_TTL_MS, MAX_ACP_SHUTDOWN_GRACE_MS,
    MAX_CREW_HANDOFF_HOPS, MIN_ACP_IDLE_TTL_MS, MIN_ACP_SHUTDOWN_GRACE_MS, MIN_CREW_HANDOFF_HOPS,
    MockStudioBackend, ProjectCommand, ProtocolError, ProviderKind, QuickChoiceOption,
    QuickChoicePrompt, QuickChoiceReply, StudioBackendHandle, TurnId, schemars, serde_json,
};

#[test]
fn provider_and_acp_harness_kind_metadata_and_parsing() -> Result<(), FormatError> {
    assert_eq!(ProviderKind::default(), ProviderKind::AcpCli);
    assert_eq!(ProviderKind::AcpCli.as_str(), "acp_cli");
    assert_eq!(ProviderKind::AcpCli.to_string(), "acp_cli");
    let provider_json = serde_json::to_string(&ProviderKind::AcpCli)
        .map_err(|_| FormatError::InvalidJsonSchema("provider serialize"))?;
    assert_eq!(provider_json, "\"acp_cli\"");

    assert_eq!(AcpHarnessKind::default(), AcpHarnessKind::AgyAcp);
    assert_eq!(
        AcpHarnessKind::all(),
        [
            AcpHarnessKind::AgyAcp,
            AcpHarnessKind::Codex,
            AcpHarnessKind::ClaudeCode,
        ]
    );

    assert_eq!(AcpHarnessKind::AgyAcp.as_str(), "agy_acp");
    assert_eq!(
        AcpHarnessKind::AgyAcp.display_label(),
        "Antigravity (agy acp)"
    );
    assert_eq!(AcpHarnessKind::AgyAcp.short_label(), "agy acp");
    assert_eq!(AcpHarnessKind::AgyAcp.default_program(), "agy");
    assert_eq!(AcpHarnessKind::AgyAcp.default_args(), &["acp"]);

    assert_eq!(AcpHarnessKind::Codex.as_str(), "codex");
    assert_eq!(AcpHarnessKind::Codex.display_label(), "Codex CLI (codex)");
    assert_eq!(AcpHarnessKind::Codex.short_label(), "codex");
    assert_eq!(AcpHarnessKind::Codex.default_program(), "codex");
    assert!(AcpHarnessKind::Codex.default_args().is_empty());

    assert_eq!(AcpHarnessKind::ClaudeCode.as_str(), "claude_code");
    assert_eq!(
        AcpHarnessKind::ClaudeCode.display_label(),
        "Claude Code (claude-code)"
    );
    assert_eq!(AcpHarnessKind::ClaudeCode.short_label(), "claude-code");
    assert_eq!(AcpHarnessKind::ClaudeCode.default_program(), "claude-code");
    assert!(AcpHarnessKind::ClaudeCode.default_args().is_empty());

    assert_eq!(
        AcpHarnessKind::parse_kind("agy_acp")?,
        AcpHarnessKind::AgyAcp
    );
    assert_eq!(
        AcpHarnessKind::parse_kind("agy acp")?,
        AcpHarnessKind::AgyAcp
    );
    assert_eq!(AcpHarnessKind::from_str("Codex")?, AcpHarnessKind::Codex);
    assert_eq!(
        AcpHarnessKind::from_str("claude-code")?,
        AcpHarnessKind::ClaudeCode
    );
    assert!(AcpHarnessKind::parse_kind("   ").is_err());
    assert!(AcpHarnessKind::parse_kind("unknown-cli").is_err());

    for kind in AcpHarnessKind::all() {
        let encoded = serde_json::to_string(&kind)
            .map_err(|_| FormatError::InvalidJsonSchema("harness serialize"))?;
        let decoded: AcpHarnessKind = serde_json::from_str(&encoded)
            .map_err(|_| FormatError::InvalidJsonSchema("harness deserialize"))?;
        assert_eq!(decoded, kind);
    }

    Ok(())
}

#[test]
fn acp_harness_config_validation_and_serde_roundtrip() -> Result<(), FormatError> {
    let default_cfg = AcpHarnessConfig::default();
    assert_eq!(default_cfg.kind, AcpHarnessKind::AgyAcp);
    assert_eq!(default_cfg.idle_ttl_ms, DEFAULT_ACP_IDLE_TTL_MS);
    assert_eq!(default_cfg.shutdown_grace_ms, DEFAULT_ACP_SHUTDOWN_GRACE_MS);
    assert_eq!(default_cfg.max_handoff_hops, DEFAULT_MAX_CREW_HANDOFF_HOPS);
    assert_eq!(default_cfg.effective_program(), PathBuf::from("agy"));
    assert_eq!(default_cfg.effective_args(), vec!["acp".to_owned()]);

    let overridden = AcpHarnessConfig::for_kind(AcpHarnessKind::AgyAcp)
        .with_command_override(
            "/usr/local/bin/mock-acp-agent",
            vec!["--mode".to_owned(), "fast".to_owned()],
        )?
        .with_idle_ttl_ms(MIN_ACP_IDLE_TTL_MS)?;
    assert_eq!(
        overridden.effective_program(),
        PathBuf::from("/usr/local/bin/mock-acp-agent")
    );
    assert_eq!(
        overridden.effective_args(),
        vec!["--mode".to_owned(), "fast".to_owned()]
    );

    let json = serde_json::to_string(&overridden)
        .map_err(|_| FormatError::InvalidJsonSchema("config serialize"))?;
    let roundtripped: AcpHarnessConfig = serde_json::from_str(&json)
        .map_err(|_| FormatError::InvalidJsonSchema("config deserialize"))?;
    assert_eq!(roundtripped, overridden);

    // Minimal JSON payload uses defaults and validates cleanly.
    let minimal: AcpHarnessConfig = serde_json::from_str(r#"{"kind":"codex"}"#)
        .map_err(|_| FormatError::InvalidJsonSchema("minimal config deserialize"))?;
    assert_eq!(minimal.kind, AcpHarnessKind::Codex);
    assert_eq!(minimal.effective_program(), PathBuf::from("codex"));
    assert!(minimal.effective_args().is_empty());

    // Invalid command_override (empty / whitespace)
    assert!(
        AcpHarnessConfig::for_kind(AcpHarnessKind::Codex)
            .with_command_override("", Vec::new())
            .is_err()
    );
    assert!(
        AcpHarnessConfig::for_kind(AcpHarnessKind::Codex)
            .with_command_override("   ", Vec::new())
            .is_err()
    );
    assert!(
        serde_json::from_str::<AcpHarnessConfig>(r#"{"kind":"codex","command_override":""}"#)
            .is_err()
    );

    // Invalid idle_ttl_ms bounds
    assert!(
        AcpHarnessConfig::for_kind(AcpHarnessKind::AgyAcp)
            .with_idle_ttl_ms(MIN_ACP_IDLE_TTL_MS - 1)
            .is_err()
    );
    assert!(
        AcpHarnessConfig::for_kind(AcpHarnessKind::AgyAcp)
            .with_idle_ttl_ms(MAX_ACP_IDLE_TTL_MS + 1)
            .is_err()
    );
    assert!(
        serde_json::from_str::<AcpHarnessConfig>(r#"{"kind":"agy_acp","idle_ttl_ms":5}"#).is_err()
    );

    // Invalid shutdown_grace_ms bounds
    assert!(
        AcpHarnessConfig::new(
            AcpHarnessKind::Codex,
            None,
            Vec::new(),
            DEFAULT_ACP_IDLE_TTL_MS,
            MIN_ACP_SHUTDOWN_GRACE_MS - 1,
            DEFAULT_MAX_CREW_HANDOFF_HOPS,
        )
        .is_err()
    );
    assert!(
        AcpHarnessConfig::new(
            AcpHarnessKind::Codex,
            None,
            Vec::new(),
            DEFAULT_ACP_IDLE_TTL_MS,
            MAX_ACP_SHUTDOWN_GRACE_MS + 1,
            DEFAULT_MAX_CREW_HANDOFF_HOPS,
        )
        .is_err()
    );
    assert!(
        serde_json::from_str::<AcpHarnessConfig>(r#"{"kind":"codex","shutdown_grace_ms":999999}"#)
            .is_err()
    );

    // Invalid max_handoff_hops bounds
    assert!(
        AcpHarnessConfig::new(
            AcpHarnessKind::ClaudeCode,
            None,
            Vec::new(),
            DEFAULT_ACP_IDLE_TTL_MS,
            DEFAULT_ACP_SHUTDOWN_GRACE_MS,
            MIN_CREW_HANDOFF_HOPS - 1,
        )
        .is_err()
    );
    assert!(
        AcpHarnessConfig::new(
            AcpHarnessKind::ClaudeCode,
            None,
            Vec::new(),
            DEFAULT_ACP_IDLE_TTL_MS,
            DEFAULT_ACP_SHUTDOWN_GRACE_MS,
            MAX_CREW_HANDOFF_HOPS + 1,
        )
        .is_err()
    );
    assert!(
        serde_json::from_str::<AcpHarnessConfig>(r#"{"kind":"claude_code","max_handoff_hops":0}"#)
            .is_err()
    );
    assert!(
        serde_json::from_str::<AcpHarnessConfig>(r#"{"kind":"claude_code","max_handoff_hops":9}"#)
            .is_err()
    );

    Ok(())
}

#[test]
fn quick_choice_reply_and_crew_chat_request_validation() -> Result<(), FormatError> {
    let reply = QuickChoiceReply::new(
        Some(TurnId::new(7)),
        CrewRole::Producer,
        "  opt_synthwave  ",
        "  80s Synthwave (108 BPM)  ",
    )?;
    assert_eq!(reply.option_id.as_ref(), "opt_synthwave");
    assert_eq!(reply.option_label.as_ref(), "80s Synthwave (108 BPM)");

    let reply_json = serde_json::to_string(&reply)
        .map_err(|_| FormatError::InvalidJsonSchema("reply serialize"))?;
    let reply_rt: QuickChoiceReply = serde_json::from_str(&reply_json)
        .map_err(|_| FormatError::InvalidJsonSchema("reply deserialize"))?;
    assert_eq!(reply_rt, reply);

    assert!(QuickChoiceReply::new(None, CrewRole::Producer, "", "Valid").is_err());
    assert!(QuickChoiceReply::new(None, CrewRole::Producer, "   ", "Valid").is_err());
    assert!(QuickChoiceReply::new(None, CrewRole::Producer, "opt_1", "   ").is_err());
    assert!(
        serde_json::from_str::<QuickChoiceReply>(
            r#"{"role":"producer","option_id":"  ","option_label":"Lo-Fi"}"#
        )
        .is_err()
    );
    assert!(
        serde_json::from_str::<QuickChoiceReply>(
            r#"{"role":"producer","option_id":"lofi","option_label":""}"#
        )
        .is_err()
    );

    let chat_req =
        CrewChatRequest::new("Build an 8-bar synthwave verse", Some(CrewRole::Composer))?;
    let chat_json = serde_json::to_string(&chat_req)
        .map_err(|_| FormatError::InvalidJsonSchema("chat serialize"))?;
    let chat_rt: CrewChatRequest = serde_json::from_str(&chat_json)
        .map_err(|_| FormatError::InvalidJsonSchema("chat deserialize"))?;
    assert_eq!(chat_rt, chat_req);

    assert!(CrewChatRequest::new("", None).is_err());
    assert!(CrewChatRequest::new("  \n\t  ", Some(CrewRole::Sound)).is_err());
    assert!(serde_json::from_str::<CrewChatRequest>(r#"{"prompt":""}"#).is_err());
    assert!(serde_json::from_str::<CrewChatRequest>(r#"{"prompt":"   "}"#).is_err());

    Ok(())
}

#[test]
fn crew_turn_event_variants_roundtrip_and_reject_invalid_payloads() -> Result<(), FormatError> {
    let turn_id = TurnId::new(42);
    let prompt = QuickChoicePrompt::new(
        Some(turn_id),
        CrewRole::Producer,
        "Select drum feel",
        vec![
            QuickChoiceOption::new("opt_tight", "Tight 16th", None)?,
            QuickChoiceOption::new("opt_swung", "MPC Swing 58%", Some(Arc::from("Warm pocket")))?,
        ],
    )?;

    let valid_events = vec![
        CrewTurnEvent::TurnRouted {
            turn_id,
            mode: CrewRoutingMode::ParallelCrew,
            initial_role: CrewRole::Producer,
            harness: AcpHarnessKind::AgyAcp,
        },
        CrewTurnEvent::RoleSpawned {
            turn_id,
            role: CrewRole::Producer,
            reused_warm: true,
        },
        CrewTurnEvent::RoleMessageChunk {
            turn_id,
            role: CrewRole::Producer,
            text: Arc::from(" `@composer` will write chords\n"),
            is_thought: false,
        },
        CrewTurnEvent::RoleToolActivity {
            turn_id,
            role: CrewRole::Producer,
            tool_name: Arc::from("session.set_globals"),
            status: Arc::from("completed"),
        },
        CrewTurnEvent::HandoffTriggered {
            turn_id,
            from: CrewRole::Producer,
            targets: Arc::from([CrewRole::Composer, CrewRole::Sound]),
            parallel: true,
            hop: 1,
        },
        CrewTurnEvent::RoleCompleted {
            turn_id,
            role: CrewRole::Composer,
            summary: Arc::from(""),
        },
        CrewTurnEvent::QuickChoiceRequested(prompt),
        CrewTurnEvent::TurnFinished {
            turn_id,
            mode: CrewRoutingMode::ParallelCrew,
            completed_roles: Arc::from([
                CrewRole::Producer,
                CrewRole::Composer,
                CrewRole::Sound,
                CrewRole::Mixer,
            ]),
            has_pending_preview: true,
        },
        CrewTurnEvent::TurnFailed {
            turn_id,
            role: Some(CrewRole::Mixer),
            message: Arc::from("ACP subprocess exited unexpectedly"),
        },
    ];

    for event in &valid_events {
        event.validate()?;
        assert_eq!(event.turn_id(), Some(turn_id));
        let json = serde_json::to_string(event)
            .map_err(|_| FormatError::InvalidJsonSchema("CrewTurnEvent serialize"))?;
        let decoded: CrewTurnEvent = serde_json::from_str(&json)
            .map_err(|_| FormatError::InvalidJsonSchema("CrewTurnEvent deserialize"))?;
        assert_eq!(&decoded, event);
    }

    // Schema generation must succeed cleanly for CrewTurnEvent and AcpHarnessConfig.
    let event_schema = schemars::schema_for!(CrewTurnEvent);
    assert!(event_schema.as_object().is_some());
    let cfg_schema = schemars::schema_for!(AcpHarnessConfig);
    assert!(cfg_schema.as_object().is_some());

    // Invalid serde payloads rejected by #[serde(try_from = "RawCrewTurnEvent")]
    let invalid_payloads = [
        r#"{"kind":"role_message_chunk","turn_id":1,"role":"producer","text":"","is_thought":false}"#,
        r#"{"kind":"role_tool_activity","turn_id":1,"role":"sound","tool_name":"  ","status":"running"}"#,
        r#"{"kind":"role_tool_activity","turn_id":1,"role":"sound","tool_name":"rack.configure_chain","status":""}"#,
        r#"{"kind":"handoff_triggered","turn_id":1,"from":"producer","targets":[],"parallel":false,"hop":1}"#,
        r#"{"kind":"handoff_triggered","turn_id":1,"from":"producer","targets":["composer"],"parallel":false,"hop":0}"#,
        r#"{"kind":"handoff_triggered","turn_id":1,"from":"producer","targets":["composer"],"parallel":false,"hop":9}"#,
        r#"{"kind":"quick_choice_requested","turn_id":1,"role":"producer","question":"Pick one","options":[]}"#,
        r#"{"kind":"turn_finished","turn_id":1,"mode":"fast_path","completed_roles":[],"has_pending_preview":false}"#,
        r#"{"kind":"turn_failed","turn_id":1,"role":"mixer","message":"   "}"#,
    ];
    for bad in invalid_payloads {
        assert!(
            serde_json::from_str::<CrewTurnEvent>(bad).is_err(),
            "expected invalid CrewTurnEvent JSON to fail deserialization: {bad}"
        );
    }

    Ok(())
}

#[test]
fn mock_studio_backend_harness_quick_choice_cancel_and_turn_events() -> Result<(), ProtocolError> {
    let backend = MockStudioBackend::default();
    let rx = backend.subscribe_events();

    // Drain initial SnapshotUpdated emitted on subscription.
    let initial = rx
        .try_recv()
        .map_err(|_| ProtocolError::InvalidCommand("missing initial snapshot".to_owned()))?;
    assert!(matches!(initial, BackendEvent::SnapshotUpdated(_)));
    assert_eq!(backend.selected_harness(), AcpHarnessKind::AgyAcp);

    // 1. SetAcpHarness updates selected_harness and broadcasts HarnessSelected.
    backend.send_command(ProjectCommand::SetAcpHarness(AcpHarnessKind::Codex))?;
    assert_eq!(backend.selected_harness(), AcpHarnessKind::Codex);
    let ev = rx
        .try_recv()
        .map_err(|_| ProtocolError::InvalidCommand("missing HarnessSelected event".to_owned()))?;
    assert_eq!(ev, BackendEvent::HarnessSelected(AcpHarnessKind::Codex));
    assert!(rx.try_recv().is_err());

    // Direct helper emit_harness_selected also updates and broadcasts.
    backend.emit_harness_selected(AcpHarnessKind::ClaudeCode);
    assert_eq!(backend.selected_harness(), AcpHarnessKind::ClaudeCode);
    let ev2 = rx
        .try_recv()
        .map_err(|_| ProtocolError::InvalidCommand("missing HarnessSelected event 2".to_owned()))?;
    assert_eq!(
        ev2,
        BackendEvent::HarnessSelected(AcpHarnessKind::ClaudeCode)
    );

    // 2. SelectQuickChoice records validated reply and rejects empty option_id.
    let reply = QuickChoiceReply::new(
        Some(TurnId::new(3)),
        CrewRole::Producer,
        "opt_arpeggio",
        "16th Note Juno Arp",
    )?;
    backend.send_command(ProjectCommand::SelectQuickChoice(reply.clone()))?;
    assert_eq!(backend.recorded_quick_choice_replies(), vec![reply]);

    let invalid_reply = QuickChoiceReply {
        turn_id: None,
        role: CrewRole::Producer,
        option_id: Arc::from("   "),
        option_label: Arc::from("Label"),
    };
    assert!(
        backend
            .send_command(ProjectCommand::SelectQuickChoice(invalid_reply))
            .is_err()
    );
    assert_eq!(backend.recorded_quick_choice_replies().len(), 1);

    // 3. CancelCrewTurn records specific turn IDs and active-turn None.
    backend.send_command(ProjectCommand::CancelCrewTurn {
        turn_id: Some(TurnId::new(3)),
    })?;
    backend.send_command(ProjectCommand::CancelCrewTurn { turn_id: None })?;
    assert_eq!(
        backend.cancelled_turn_ids(),
        vec![Some(TurnId::new(3)), None]
    );

    // 4. emit_crew_turn_event broadcasts BackendEvent::CrewTurn via force_send.
    let turn_event = CrewTurnEvent::TurnRouted {
        turn_id: TurnId::new(3),
        mode: CrewRoutingMode::DirectBypass,
        initial_role: CrewRole::Sound,
        harness: AcpHarnessKind::ClaudeCode,
    };
    backend.emit_crew_turn_event(turn_event.clone());
    let ev3 = rx
        .try_recv()
        .map_err(|_| ProtocolError::InvalidCommand("missing CrewTurn event".to_owned()))?;
    assert_eq!(ev3, BackendEvent::CrewTurn(turn_event.clone()));
    assert_eq!(backend.recorded_crew_turn_events(), vec![turn_event]);

    Ok(())
}
