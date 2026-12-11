//! Stage 2 integration tests for `isor-harness`:
//! - AST-safe column-1 handoff parser & Direct `@bot` 1-Hop target parser.
//! - Scoped `mcp_servers` isolation (`"isor-mcp-scoped"`, length == 1).
//! - `AcpSessionPool` warm `@producer`, lazy specialist spawn, `idle_ttl` eviction, and harness switching.
//! - Non-blocking `RequestPermissionRequest` -> `QuickChoicePrompt` -> `SelectQuickChoice` & cancel-without-deadlock.
//! - 3-Mode `CrewRouter` & `StudioCrewBackend` (`FastPath`, `ParallelCrew` concurrent execution, `DirectBypass` 1-Hop, hop cap `<= 3`).
//! - Full `AcceptPreview` and `RevertPreview` cycles + `0` orphan OS processes (`ESRCH`) on `shutdown()` and `Drop`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use agent_client_protocol::v1::schema::McpServer;
use isor_core::{ScaleMode, TrackId};
use isor_harness::{
    AcpSessionPool, AcpSessionPoolConfig, HandoffDirective, McpSocketCluster,
    SCOPED_MCP_SERVER_NAME, StudioCrewBackend, StudioCrewConfig, build_scoped_mcp_server,
    default_role_soul, parse_column1_handoffs, parse_user_direct_target,
};
use isor_protocol::{
    AcpHarnessConfig, AcpHarnessKind, BackendEvent, CrewChatRequest, CrewRole, CrewRoutingMode,
    CrewTurnEvent, ProjectCommand, QuickChoicePrompt, QuickChoiceReply, StudioBackendHandle,
    TurnId,
};
use isor_session::{SessionBackend, SessionState, SessionStore, save_isor_folder};

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

fn mock_agent_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_mock-acp-agent"))
}

fn temp_project_dir(label: &str) -> PathBuf {
    let pid = std::process::id();
    let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = PathBuf::from(format!("/tmp/isor-s2-{label}-{pid:x}-{seq:x}.isor"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp project dir");
    dir
}

fn open_saved_session_backend(proj_dir: &Path) -> Arc<SessionBackend> {
    let init_state = SessionState::default();
    save_isor_folder(proj_dir, &init_state).expect("save initial .isor project");
    let mut store = SessionStore::new(init_state);
    let _ = store.mark_project_saved(proj_dir.to_path_buf());
    Arc::new(SessionBackend::from_store(store))
}

fn is_pid_reaped_esrch(pid: u32) -> bool {
    let Ok(raw_pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: signal `0` probes process existence without sending a signal.
    let rc = unsafe { libc::kill(raw_pid, 0) };
    rc == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

async fn wait_for_pid_esrch(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if is_pid_reaped_esrch(pid) {
            return true;
        }
        if Instant::now() >= deadline {
            return is_pid_reaped_esrch(pid);
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

async fn wait_for_turn_completed(
    rx: &async_channel::Receiver<BackendEvent>,
    target_turn: TurnId,
    timeout: Duration,
) -> Vec<BackendEvent> {
    let mut collected = Vec::new();
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for TurnCompleted({target_turn}); collected so far: {collected:#?}"
        );
        let ev = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out awaiting BackendEvent")
            .expect("event channel closed unexpectedly");
        let is_done =
            matches!(ev, BackendEvent::TurnCompleted { turn_id } if turn_id == target_turn);
        collected.push(ev);
        if is_done {
            return collected;
        }
    }
}

async fn wait_for_quick_choice_prompt(
    rx: &async_channel::Receiver<BackendEvent>,
    target_turn: TurnId,
    timeout: Duration,
) -> (QuickChoicePrompt, Vec<BackendEvent>) {
    let mut collected = Vec::new();
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for QuickChoicesReported on {target_turn}"
        );
        let ev = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out awaiting QuickChoicesReported")
            .expect("event channel closed");
        if let BackendEvent::QuickChoicesReported(ref prompt) = ev
            && prompt.turn_id == Some(target_turn)
        {
            let found = prompt.clone();
            collected.push(ev);
            return (found, collected);
        }
        collected.push(ev);
    }
}

#[test]
fn handoff_parser_ast_safety_and_direct_target_parsing() {
    // 1. Inline backticks, mid-line mentions, and indented mentions must be ignored.
    let prose_only = "\
Locked 108 BPM in A minor and told `@composer` and `@sound` about the structure.
`@composer` should stay in C4..C6 while @sound handles pads.
  @composer Indented line is not column 1
\t@mixer Tab-indented line is not column 1";
    assert!(parse_column1_handoffs(prose_only).is_empty());

    // 2. Fenced code blocks (` ``` ` and `~~~`) containing column-1 `@composer` must be ignored.
    let fenced_backticks = "\
Example delegation block:
```markdown
@composer Write 8-bar melody
@sound Configure synth
```";
    assert!(parse_column1_handoffs(fenced_backticks).is_empty());

    let fenced_tildes = "\
~~~text
@mixer Balance LUFS
~~~
";
    assert!(parse_column1_handoffs(fenced_tildes).is_empty());

    let unclosed_fence = "\
```
@composer Inside unclosed fence";
    assert!(parse_column1_handoffs(unclosed_fence).is_empty());

    // 3. Non-trailing column-1 mentions followed by trailing prose must be ignored.
    let non_trailing = "\
@composer Early mention before trailing explanation
Wait — let's finish locking the chord chart first.";
    assert!(parse_column1_handoffs(non_trailing).is_empty());

    // 4. Trailing multi-target parallel handoff with deduplication & `@producer` self-loop rejection.
    let valid_parallel = "\
Locked session contract with `@composer` and `@sound`.

```text
@mixer Ignored example inside fence
```

All globals staged; handing off now:
@composer Write 4-bar synthwave lead and sub-bass clips
@sound: Configure retro poly lead and sub-bass racks
@producer Attempted self-handoff loop must be dropped
@composer Duplicate target should be deduplicated preserving first instruction
";
    let parsed = parse_column1_handoffs(valid_parallel);
    assert_eq!(
        parsed,
        vec![
            HandoffDirective::new(
                CrewRole::Composer,
                "Write 4-bar synthwave lead and sub-bass clips"
            ),
            HandoffDirective::new(
                CrewRole::Sound,
                "Configure retro poly lead and sub-bass racks"
            ),
        ]
    );

    // 5. Direct `@bot` 1-Hop target parser.
    assert_eq!(
        parse_user_direct_target("@composer Write a Rhodes intro"),
        Some((CrewRole::Composer, "Write a Rhodes intro".to_owned()))
    );
    assert_eq!(
        parse_user_direct_target("  @sound: Warm up the tape drive"),
        Some((CrewRole::Sound, "Warm up the tape drive".to_owned()))
    );
    assert_eq!(
        parse_user_direct_target("@mixer"),
        Some((CrewRole::Mixer, String::new()))
    );
    assert_eq!(parse_user_direct_target("@producer Set 120 BPM"), None);
    assert_eq!(
        parse_user_direct_target("`@composer` what tools do you own?"),
        None
    );
    assert_eq!(
        parse_user_direct_target("Please ask @composer to transpose +2"),
        None
    );

    // 6. Default `SOUL.md` personas exist and cover all 4 disjoint `.isor/` files.
    assert!(default_role_soul(CrewRole::Producer).contains("session.toml"));
    assert!(default_role_soul(CrewRole::Composer).contains("scores/*.score"));
    assert!(default_role_soul(CrewRole::Sound).contains("racks/*.rack.toml"));
    assert!(default_role_soul(CrewRole::Mixer).contains("mixer.toml"));
}

#[test]
fn scoped_mcp_server_descriptor_enforces_single_embedded_stdio_server() {
    let bridge_exe = mock_agent_bin();
    let sock = PathBuf::from("/tmp/isor-test-p.sock");
    let mcp = build_scoped_mcp_server(CrewRole::Producer, &bridge_exe, &sock)
        .expect("build scoped MCP server");

    match mcp {
        McpServer::Stdio(stdio) => {
            assert_eq!(stdio.name, SCOPED_MCP_SERVER_NAME);
            assert_eq!(stdio.command, bridge_exe);
            assert!(stdio.command.is_absolute());
            assert_eq!(
                stdio.args,
                vec![
                    "mcp-stdio".to_owned(),
                    "--socket".to_owned(),
                    "/tmp/isor-test-p.sock".to_owned()
                ]
            );
            assert!(
                stdio
                    .env
                    .iter()
                    .any(|e| e.name == "ISOR_SESSION_SOCKET" && e.value == "/tmp/isor-test-p.sock")
            );
            assert!(
                stdio
                    .env
                    .iter()
                    .any(|e| e.name == "ISOR_CREW_ROLE" && e.value == "producer")
            );
        }
        other => panic!("expected McpServer::Stdio, got {other:?}"),
    }

    // Relative bridge path must be rejected by validation.
    let bad = build_scoped_mcp_server(CrewRole::Producer, Path::new("relative/isor-cli"), &sock);
    assert!(bad.is_err());
}

#[tokio::test]
async fn pool_warm_producer_lazy_specialists_idle_ttl_eviction_and_harness_switch() {
    let proj_dir = temp_project_dir("pool-ttl");
    let session = open_saved_session_backend(&proj_dir);

    let harness_cfg = AcpHarnessConfig::for_kind(AcpHarnessKind::AgyAcp)
        .with_command_override(mock_agent_bin(), Vec::new())
        .expect("override mock-acp-agent")
        .with_idle_ttl_ms(90)
        .expect("fast 90ms idle_ttl")
        .with_shutdown_grace_ms(200)
        .expect("200ms shutdown grace");

    let crew = StudioCrewBackend::boot(
        Arc::clone(&session),
        StudioCrewConfig::new(harness_cfg)
            .with_mcp_bridge_exe(mock_agent_bin())
            .with_warm_producer_on_boot(true),
    )
    .await
    .expect("boot StudioCrewBackend with warm @producer");
    let events_rx = crew.subscribe_events();

    // 1. `@producer` is pre-warmed on boot; specialists are lazy (unspawned).
    assert!(crew.is_role_warm(CrewRole::Producer));
    assert!(!crew.is_role_warm(CrewRole::Composer));
    assert!(!crew.is_role_warm(CrewRole::Sound));
    assert!(!crew.is_role_warm(CrewRole::Mixer));
    let initial_pids = crew.active_pids();
    assert_eq!(initial_pids.len(), 1);
    let producer_pid_1 = initial_pids[0].1;

    // Second `warm_producer` reuses the already-warm session.
    assert!(
        !crew
            .warm_producer()
            .await
            .expect("idempotent warm_producer")
    );

    // 2. Direct 1-Hop turn on `@sound` lazy-spawns `@sound` without touching `@composer` or `@mixer`.
    let turn_1 = crew
        .submit_chat_turn(CrewChatRequest::new("@sound Audit starter presets", None).unwrap())
        .expect("submit direct @sound turn");
    let _ = wait_for_turn_completed(&events_rx, turn_1, Duration::from_secs(5)).await;

    assert!(crew.is_role_warm(CrewRole::Producer));
    assert!(crew.is_role_warm(CrewRole::Sound));
    assert!(!crew.is_role_warm(CrewRole::Composer));
    let sound_pid = crew
        .active_pids()
        .into_iter()
        .find(|(r, _)| *r == CrewRole::Sound)
        .expect("@sound pid present")
        .1;

    // 3. Wait past `idle_ttl_ms = 90ms`: background reaper evicts `@sound` (reaping OS pid -> ESRCH)
    //    while `@producer` stays warm on the exact same OS pid!
    let evict_deadline = Instant::now() + Duration::from_secs(2);
    while crew.is_role_warm(CrewRole::Sound) && Instant::now() < evict_deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        !crew.is_role_warm(CrewRole::Sound),
        "@sound should be evicted after idle_ttl"
    );
    assert!(
        wait_for_pid_esrch(sound_pid, Duration::from_secs(1)).await,
        "evicted @sound pid {sound_pid} should be reaped (ESRCH)"
    );
    assert!(
        crew.is_role_warm(CrewRole::Producer),
        "@producer must stay warm across idle_ttl sweeps"
    );
    assert_eq!(
        crew.active_pids(),
        vec![(CrewRole::Producer, producer_pid_1)]
    );

    // 4. Switch harness (`AgyAcp` -> `Codex`) via `ProjectCommand::SetAcpHarness`:
    //    old `@producer` process is terminated cleanly and next turn runs under `Codex`.
    crew.send_command(ProjectCommand::SetAcpHarness(AcpHarnessKind::Codex))
        .expect("SetAcpHarness(Codex)");
    assert_eq!(session.selected_harness(), AcpHarnessKind::Codex);
    assert!(
        wait_for_pid_esrch(producer_pid_1, Duration::from_secs(2)).await,
        "old @producer pid {producer_pid_1} should be terminated on harness switch"
    );

    let turn_2 = crew
        .submit_chat_turn(CrewChatRequest::new("Set tempo to 116 BPM", None).unwrap())
        .expect("submit fast-path turn on Codex");
    let turn_2_events = wait_for_turn_completed(&events_rx, turn_2, Duration::from_secs(5)).await;
    assert!(turn_2_events.iter().any(|ev| matches!(
        ev,
        BackendEvent::CrewTurn(CrewTurnEvent::TurnRouted {
            turn_id,
            harness: AcpHarnessKind::Codex,
            mode: CrewRoutingMode::FastPath,
            initial_role: CrewRole::Producer,
        }) if *turn_id == turn_2
    )));
    assert_eq!(session.snapshot().transport.bpm, 116.0);

    let producer_pid_2 = crew
        .active_pids()
        .into_iter()
        .find(|(r, _)| *r == CrewRole::Producer)
        .expect("new Codex @producer pid")
        .1;
    assert_ne!(producer_pid_1, producer_pid_2);

    crew.shutdown().await.expect("clean shutdown");
    assert!(wait_for_pid_esrch(producer_pid_2, Duration::from_secs(1)).await);
    let _ = std::fs::remove_dir_all(&proj_dir);
}

#[tokio::test]
async fn non_blocking_permission_quick_choice_resolution_and_cancel_without_deadlock() {
    let proj_dir = temp_project_dir("quick-choice");
    let session = open_saved_session_backend(&proj_dir);

    let harness_cfg = AcpHarnessConfig::for_kind(AcpHarnessKind::AgyAcp)
        .with_command_override(mock_agent_bin(), Vec::new())
        .expect("override mock-acp-agent");
    let crew = StudioCrewBackend::boot(
        Arc::clone(&session),
        StudioCrewConfig::new(harness_cfg).with_mcp_bridge_exe(mock_agent_bin()),
    )
    .await
    .expect("boot StudioCrewBackend");
    let events_rx = crew.subscribe_events();

    // 1. ACP `RequestPermissionRequest` translates into non-blocking `QuickChoicesReported` +
    //    `CrewTurnEvent::QuickChoiceRequested` and resolves when `SelectQuickChoice` is dispatched.
    let turn_1 = crew
        .submit_chat_turn(
            CrewChatRequest::new("Please request_permission before changing tempo", None).unwrap(),
        )
        .expect("submit permission turn");

    let (prompt_1, pre_events) =
        wait_for_quick_choice_prompt(&events_rx, turn_1, Duration::from_secs(5)).await;
    assert_eq!(prompt_1.role, CrewRole::Producer);
    assert!(
        prompt_1
            .options
            .iter()
            .any(|opt| opt.id.as_ref() == "opt_lofi_86")
    );

    let reply = QuickChoiceReply::new(
        Some(turn_1),
        CrewRole::Producer,
        "opt_lofi_86",
        "Midnight Lo-Fi (86 BPM)",
    )
    .expect("valid QuickChoiceReply");
    crew.send_command(ProjectCommand::SelectQuickChoice(reply.clone()))
        .expect("dispatch SelectQuickChoice");

    let mut post_events = wait_for_turn_completed(&events_rx, turn_1, Duration::from_secs(5)).await;
    let mut all_turn_1 = pre_events;
    all_turn_1.append(&mut post_events);

    assert!(all_turn_1.iter().any(|ev| matches!(
        ev,
        BackendEvent::CrewTurn(CrewTurnEvent::QuickChoiceRequested(p)) if p.turn_id == Some(turn_1)
    )));
    assert!(all_turn_1.iter().any(|ev| matches!(
        ev,
        BackendEvent::CrewTurn(CrewTurnEvent::TurnFinished { turn_id, .. }) if *turn_id == turn_1
    )));
    assert_eq!(session.snapshot().transport.bpm, 86.0);
    assert_eq!(session.recorded_quick_choice_replies(), vec![reply]);

    // 2. Cancelling a turn mid-permission via `CancelCrewTurn` resolves immediately without deadlock.
    let turn_2 = crew
        .submit_chat_turn(CrewChatRequest::new("Please request_permission again", None).unwrap())
        .expect("submit cancellable permission turn");
    let _ = wait_for_quick_choice_prompt(&events_rx, turn_2, Duration::from_secs(5)).await;

    crew.send_command(ProjectCommand::CancelCrewTurn {
        turn_id: Some(turn_2),
    })
    .expect("dispatch CancelCrewTurn");

    let cancel_events = wait_for_turn_completed(&events_rx, turn_2, Duration::from_secs(3)).await;
    assert!(cancel_events.iter().any(|ev| matches!(
        ev,
        BackendEvent::CrewTurn(CrewTurnEvent::TurnFailed { turn_id, .. }) if *turn_id == turn_2
    )));
    assert_eq!(session.cancelled_turn_ids(), vec![Some(turn_2)]);

    // 3. Non-blocking MCP `session.report_quick_choices` also emits both `QuickChoicesReported`
    //    and `CrewTurnEvent::QuickChoiceRequested` while finishing the turn non-blockingly.
    let turn_3 = crew
        .submit_chat_turn(
            CrewChatRequest::new("I have an ambiguous vibe_choices idea", None).unwrap(),
        )
        .expect("submit MCP quick_choices turn");
    let turn_3_events = wait_for_turn_completed(&events_rx, turn_3, Duration::from_secs(5)).await;
    assert!(turn_3_events.iter().any(|ev| matches!(
        ev,
        BackendEvent::QuickChoicesReported(p) if p.turn_id == Some(turn_3)
    )));
    assert!(turn_3_events.iter().any(|ev| matches!(
        ev,
        BackendEvent::CrewTurn(CrewTurnEvent::QuickChoiceRequested(p)) if p.turn_id == Some(turn_3)
    )));

    let pids: Vec<u32> = crew.active_pids().into_iter().map(|(_, p)| p).collect();
    crew.shutdown().await.expect("clean shutdown");
    for pid in pids {
        assert!(wait_for_pid_esrch(pid, Duration::from_secs(1)).await);
    }
    let _ = std::fs::remove_dir_all(&proj_dir);
}

#[tokio::test]
async fn three_routing_modes_parallel_timing_accept_revert_and_hop_cap() {
    let proj_dir = temp_project_dir("three-modes");
    let session = open_saved_session_backend(&proj_dir);

    let harness_cfg = AcpHarnessConfig::for_kind(AcpHarnessKind::AgyAcp)
        .with_command_override(mock_agent_bin(), Vec::new())
        .expect("override mock-acp-agent")
        .with_max_handoff_hops(3)
        .expect("max_handoff_hops = 3");

    let crew = StudioCrewBackend::boot(
        Arc::clone(&session),
        StudioCrewConfig::new(harness_cfg).with_mcp_bridge_exe(mock_agent_bin()),
    )
    .await
    .expect("boot StudioCrewBackend");
    let events_rx = crew.subscribe_events();

    // === MODE 1: Fast-Path (`@producer` mutates globals, inline `@composer` backtick ignored) ===
    let t_fast = crew
        .submit_chat_turn(CrewChatRequest::new("Change tempo to 92 BPM in C minor", None).unwrap())
        .expect("submit FastPath turn");
    let fast_events = wait_for_turn_completed(&events_rx, t_fast, Duration::from_secs(5)).await;
    assert!(fast_events.iter().any(|ev| matches!(
        ev,
        BackendEvent::CrewTurn(CrewTurnEvent::TurnFinished {
            turn_id,
            mode: CrewRoutingMode::FastPath,
            completed_roles,
            has_pending_preview: true,
        }) if *turn_id == t_fast && completed_roles.as_ref() == [CrewRole::Producer]
    )));
    assert!(!crew.is_role_warm(CrewRole::Composer));
    assert!(!crew.is_role_warm(CrewRole::Sound));
    assert_eq!(session.snapshot().transport.bpm, 92.0);
    assert_eq!(session.snapshot().transport.scale.mode, ScaleMode::Aeolian);

    // Revert the Fast-Path preview so base_state returns to pristine 120 BPM.
    crew.send_command(ProjectCommand::RevertPreview)
        .expect("revert fast-path preview");
    assert!(!session.snapshot().has_pending_preview);
    assert_eq!(session.snapshot().transport.bpm, 120.0);

    // === MODE 2: Parallel Crew Orchestration + Concurrent `@composer` & `@sound` Timing + `AcceptPreview` ===
    // Pre-warm `@composer`, `@sound`, and `@mixer` so subprocess cold-start is excluded from wave timing.
    let _ = crew.pool().acquire_role(CrewRole::Composer).await.unwrap();
    let _ = crew.pool().acquire_role(CrewRole::Sound).await.unwrap();
    let _ = crew.pool().acquire_role(CrewRole::Mixer).await.unwrap();

    let t_parallel = crew
        .submit_chat_turn(
            CrewChatRequest::new(
                "Build a full crew 108 BPM synthwave verse [delay_ms=250]",
                None,
            )
            .unwrap(),
        )
        .expect("submit ParallelCrew turn");

    let mut parallel_events = Vec::new();
    let mut hop1_at: Option<Instant> = None;
    let mut hop2_at: Option<Instant> = None;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "timed out awaiting ParallelCrew turn");
        let ev = tokio::time::timeout(remaining, events_rx.recv())
            .await
            .expect("await event")
            .expect("channel open");
        let now = Instant::now();
        if let BackendEvent::CrewTurn(CrewTurnEvent::HandoffTriggered { turn_id, hop, .. }) = &ev
            && *turn_id == t_parallel
        {
            if *hop == 1 {
                hop1_at = Some(now);
            } else if *hop == 2 {
                hop2_at = Some(now);
            }
        }
        let done = matches!(ev, BackendEvent::TurnCompleted { turn_id } if turn_id == t_parallel);
        parallel_events.push(ev);
        if done {
            break;
        }
    }

    // 1. Topological concurrency proof: both `@composer` and `@sound` spawn/enter their wave BEFORE
    //    either specialist completes (impossible under sequential execution).
    let pos_spawn_composer = parallel_events
        .iter()
        .position(|ev| {
            matches!(
                ev,
                BackendEvent::CrewTurn(CrewTurnEvent::RoleSpawned {
                    turn_id,
                    role: CrewRole::Composer,
                    ..
                }) if *turn_id == t_parallel
            )
        })
        .expect("RoleSpawned(Composer)");
    let pos_spawn_sound = parallel_events
        .iter()
        .position(|ev| {
            matches!(
                ev,
                BackendEvent::CrewTurn(CrewTurnEvent::RoleSpawned {
                    turn_id,
                    role: CrewRole::Sound,
                    ..
                }) if *turn_id == t_parallel
            )
        })
        .expect("RoleSpawned(Sound)");
    let pos_complete_composer = parallel_events
        .iter()
        .position(|ev| {
            matches!(
                ev,
                BackendEvent::CrewTurn(CrewTurnEvent::RoleCompleted {
                    turn_id,
                    role: CrewRole::Composer,
                    ..
                }) if *turn_id == t_parallel
            )
        })
        .expect("RoleCompleted(Composer)");
    let pos_complete_sound = parallel_events
        .iter()
        .position(|ev| {
            matches!(
                ev,
                BackendEvent::CrewTurn(CrewTurnEvent::RoleCompleted {
                    turn_id,
                    role: CrewRole::Sound,
                    ..
                }) if *turn_id == t_parallel
            )
        })
        .expect("RoleCompleted(Sound)");
    assert!(
        pos_spawn_composer < pos_complete_sound && pos_spawn_sound < pos_complete_composer,
        "expected @composer and @sound to overlap concurrently (spawn positions {pos_spawn_composer},{pos_spawn_sound} vs complete positions {pos_complete_composer},{pos_complete_sound})"
    );

    // 2. Wall-clock wave overlap proof: `@composer` (250ms) + `@sound` (250ms) wave completes well
    //    under sequential `500ms` (`hop1 -> hop2` excludes `@mixer` offline DSP bounce).
    let wave_elapsed = hop2_at
        .expect("hop 2 timestamp")
        .saturating_duration_since(hop1_at.expect("hop 1 timestamp"));
    assert!(
        wave_elapsed < Duration::from_millis(470),
        "expected concurrent @composer + @sound wave (< 470ms vs >= 500ms sequential), took {wave_elapsed:?}"
    );
    assert!(parallel_events.iter().any(|ev| matches!(
        ev,
        BackendEvent::CrewTurn(CrewTurnEvent::HandoffTriggered {
            turn_id,
            from: CrewRole::Producer,
            targets,
            parallel: true,
            hop: 1,
        }) if *turn_id == t_parallel
            && targets.as_ref() == [CrewRole::Composer, CrewRole::Sound]
    )));
    assert!(parallel_events.iter().any(|ev| matches!(
        ev,
        BackendEvent::CrewTurn(CrewTurnEvent::HandoffTriggered {
            turn_id,
            targets,
            parallel: false,
            hop: 2,
            ..
        }) if *turn_id == t_parallel && targets.as_ref() == [CrewRole::Mixer]
    )));
    assert!(parallel_events.iter().any(|ev| matches!(
        ev,
        BackendEvent::CrewTurn(CrewTurnEvent::TurnFinished {
            turn_id,
            mode: CrewRoutingMode::ParallelCrew,
            completed_roles,
            has_pending_preview: true,
        }) if *turn_id == t_parallel
            && completed_roles.as_ref()
                == [
                    CrewRole::Producer,
                    CrewRole::Composer,
                    CrewRole::Sound,
                    CrewRole::Mixer
                ]
    )));

    // Verify preview state contains tracks, compiled score clips, Core Rack + Smart Macros,
    // mixer strip headroom/HPF, and offline BS.1770 acoustic metrics on MusicalDiffSummary.
    let preview_snap = session.snapshot();
    assert!(preview_snap.has_pending_preview);
    assert!(!preview_snap.can_undo);
    assert_eq!(preview_snap.transport.bpm, 108.0);
    assert_eq!(preview_snap.tracks.len(), 2);
    let diff = preview_snap
        .pending_diff
        .as_ref()
        .expect("pending MusicalDiffSummary");
    assert!(diff.integrated_lufs.is_some());
    assert!(diff.true_peak_dbtp.is_some());

    // Verify staged `.isor-cache/preview/` files across all 4 disjoint role domains.
    assert!(proj_dir.join(".isor-cache/preview/session.toml").exists());
    assert!(
        proj_dir
            .join(".isor-cache/preview/scores/trk_lead.score")
            .exists()
    );
    assert!(
        proj_dir
            .join(".isor-cache/preview/racks/trk_lead.rack.toml")
            .exists()
    );
    assert!(proj_dir.join(".isor-cache/preview/mixer.toml").exists());

    // Commit via `AcceptPreview` and verify committed `base_state`.
    crew.send_command(ProjectCommand::AcceptPreview)
        .expect("AcceptPreview");
    let committed_snap = session.snapshot();
    assert!(!committed_snap.has_pending_preview);
    assert!(committed_snap.can_undo);
    assert_eq!(committed_snap.transport.bpm, 108.0);
    let trk_lead_id = TrackId::new("trk_lead").unwrap();
    let lead_trk = committed_snap
        .tracks
        .iter()
        .find(|t| t.id == trk_lead_id)
        .expect("committed trk_lead");
    assert_eq!(lead_trk.clips.len(), 1);
    assert!(!lead_trk.clips[0].notes.is_empty());
    assert_eq!(lead_trk.gain_db, -4.5);
    assert_eq!(lead_trk.hpf_hz, Some(125.0));
    assert!(
        lead_trk
            .resolved_rack()
            .macro_for_slot(1)
            .is_some_and(|m| m.label.as_ref() == "Warmth")
    );

    // === Second Parallel Crew Cycle + `RevertPreview` 100% Rollback ===
    let committed_base_before = session.base_state();
    let t_revert = crew
        .submit_chat_turn(CrewChatRequest::new("Arrange a 126 BPM synthwave chorus", None).unwrap())
        .expect("submit second ParallelCrew turn");
    let _ = wait_for_turn_completed(&events_rx, t_revert, Duration::from_secs(10)).await;
    assert!(session.snapshot().has_pending_preview);
    assert_eq!(session.snapshot().transport.bpm, 126.0);
    assert_eq!(session.base_state().bpm(), 108.0);

    crew.send_command(ProjectCommand::RevertPreview)
        .expect("RevertPreview");
    assert!(!session.snapshot().has_pending_preview);
    assert_eq!(session.snapshot().transport.bpm, 108.0);
    assert_eq!(session.base_state(), committed_base_before);
    assert!(!proj_dir.join(".isor-cache/preview").exists());

    // === MODE 3: Direct `@bot` 1-Hop Bypass (without waking `@producer`) ===
    let t_direct = crew
        .submit_chat_turn(CrewChatRequest::new("@composer Refresh 4-bar lead motif", None).unwrap())
        .expect("submit DirectBypass turn");
    let direct_events = wait_for_turn_completed(&events_rx, t_direct, Duration::from_secs(5)).await;
    assert!(direct_events.iter().any(|ev| matches!(
        ev,
        BackendEvent::CrewTurn(CrewTurnEvent::TurnRouted {
            turn_id,
            mode: CrewRoutingMode::DirectBypass,
            initial_role: CrewRole::Composer,
            ..
        }) if *turn_id == t_direct
    )));
    assert!(direct_events.iter().any(|ev| matches!(
        ev,
        BackendEvent::CrewTurn(CrewTurnEvent::TurnFinished {
            turn_id,
            mode: CrewRoutingMode::DirectBypass,
            completed_roles,
            has_pending_preview: true,
        }) if *turn_id == t_direct && completed_roles.as_ref() == [CrewRole::Composer]
    )));
    assert!(!direct_events.iter().any(|ev| matches!(
        ev,
        BackendEvent::CrewTurn(CrewTurnEvent::HandoffTriggered { turn_id, .. })
            if *turn_id == t_direct
    )));
    crew.send_command(ProjectCommand::RevertPreview)
        .expect("clean revert after DirectBypass");

    // === Hop Cap Verification (`max_handoff_hops <= 3`) ===
    let t_hop_cap = crew
        .submit_chat_turn(
            CrewChatRequest::new("[hop_loop] stress test infinite delegation", None).unwrap(),
        )
        .expect("submit hop_loop turn");
    let hop_events = wait_for_turn_completed(&events_rx, t_hop_cap, Duration::from_secs(10)).await;
    let recorded_hops: Vec<u8> =
        hop_events
            .iter()
            .filter_map(|ev| match ev {
                BackendEvent::CrewTurn(CrewTurnEvent::HandoffTriggered {
                    turn_id, hop, ..
                }) if *turn_id == t_hop_cap => Some(*hop),
                _ => None,
            })
            .collect();
    assert_eq!(recorded_hops, vec![1, 2, 3]);
    assert!(hop_events.iter().any(|ev| matches!(
        ev,
        BackendEvent::CrewTurn(CrewTurnEvent::TurnFinished { turn_id, .. })
            if *turn_id == t_hop_cap
    )));

    let all_pids: Vec<u32> = crew.active_pids().into_iter().map(|(_, p)| p).collect();
    crew.shutdown()
        .await
        .expect("clean StudioCrewBackend shutdown");
    for pid in all_pids {
        assert!(wait_for_pid_esrch(pid, Duration::from_secs(1)).await);
    }
    let _ = std::fs::remove_dir_all(&proj_dir);
}

#[tokio::test]
async fn zero_orphan_processes_on_explicit_shutdown_and_raw_drop() {
    let proj_dir = temp_project_dir("zero-orphans");
    let session = open_saved_session_backend(&proj_dir);

    let cluster = McpSocketCluster::bind_temp(Arc::clone(&session))
        .await
        .expect("bind McpSocketCluster");

    let harness_cfg = AcpHarnessConfig::for_kind(AcpHarnessKind::AgyAcp)
        .with_command_override(mock_agent_bin(), Vec::new())
        .expect("override mock-acp-agent");

    let pool_cfg = AcpSessionPoolConfig::new(
        harness_cfg,
        proj_dir.clone(),
        mock_agent_bin(),
        cluster.socket_paths().clone(),
    )
    .expect("valid AcpSessionPoolConfig");

    let pool = AcpSessionPool::new(pool_cfg);
    {
        let _p = pool
            .acquire_role(CrewRole::Producer)
            .await
            .expect("spawn @producer");
        let _c = pool
            .acquire_role(CrewRole::Composer)
            .await
            .expect("spawn @composer");
    }

    let pids_before_drop: Vec<u32> = pool.active_pids().into_iter().map(|(_, pid)| pid).collect();
    assert_eq!(pids_before_drop.len(), 2);

    // Drop `AcpSessionPool` directly WITHOUT calling `shutdown_all().await` to verify RAII
    // `ProcessGroupGuard` + `waitpid` leaves zero orphan or zombie processes.
    drop(pool);

    for pid in pids_before_drop {
        assert!(
            wait_for_pid_esrch(pid, Duration::from_secs(2)).await,
            "pid {pid} survived AcpSessionPool Drop!"
        );
    }

    let sock_paths: Vec<PathBuf> = cluster
        .socket_paths()
        .iter()
        .map(|(_, p)| p.clone())
        .collect();
    cluster.shutdown().await.expect("shutdown cluster");
    for sock in sock_paths {
        assert!(!sock.exists());
    }
    let _ = std::fs::remove_dir_all(&proj_dir);
}

#[tokio::test]
async fn raw_drop_studio_crew_backend_reaps_subprocesses_grandchildren_and_sockets() {
    let proj_dir = temp_project_dir("raw-drop-crew");
    let grandchild_dir = proj_dir.join("grandchildren");
    std::fs::create_dir_all(&grandchild_dir).expect("create grandchild pid dir");
    let session = open_saved_session_backend(&proj_dir);

    let harness_cfg = AcpHarnessConfig::for_kind(AcpHarnessKind::AgyAcp)
        .with_command_override(
            mock_agent_bin(),
            vec![
                "--grandchild-dir".to_owned(),
                grandchild_dir.to_string_lossy().into_owned(),
            ],
        )
        .expect("override mock-acp-agent with --grandchild-dir");

    let crew = StudioCrewBackend::boot(
        Arc::clone(&session),
        StudioCrewConfig::new(harness_cfg)
            .with_mcp_bridge_exe(mock_agent_bin())
            .with_warm_producer_on_boot(true),
    )
    .await
    .expect("boot StudioCrewBackend");
    let events_rx = crew.subscribe_events();

    // Also spawn `@composer` via a direct turn, then start an in-flight `@producer` permission turn
    // so raw `drop(crew)` exercises active worker loop + live child PIDs + live grandchild PIDs + sockets.
    let t_composer = crew
        .submit_chat_turn(CrewChatRequest::new("@composer Write a 4-bar lead motif", None).unwrap())
        .expect("submit @composer turn");
    let _ = wait_for_turn_completed(&events_rx, t_composer, Duration::from_secs(5)).await;

    let t_inflight = crew
        .submit_chat_turn(
            CrewChatRequest::new("Please request_permission before changing tempo", None).unwrap(),
        )
        .expect("submit in-flight permission turn");
    let _ = wait_for_quick_choice_prompt(&events_rx, t_inflight, Duration::from_secs(5)).await;
    assert_eq!(
        crew.orchestrator().active_cluster_turn_id(),
        Some(t_inflight)
    );

    let runtime_dir = crew.runtime_dir().to_path_buf();
    let sock_paths: Vec<PathBuf> = [
        CrewRole::Producer,
        CrewRole::Composer,
        CrewRole::Sound,
        CrewRole::Mixer,
    ]
    .into_iter()
    .map(|role| crew.socket_path(role).to_path_buf())
    .collect();
    for sock in &sock_paths {
        assert!(sock.exists(), "expected socket {} to exist", sock.display());
    }

    let child_pids: Vec<u32> = crew.active_pids().into_iter().map(|(_, p)| p).collect();
    assert_eq!(child_pids.len(), 2, "expected warm @producer and @composer");

    let mut grandchild_pids = Vec::new();
    for role_slug in ["producer", "composer"] {
        let pid_path = grandchild_dir.join(format!("{role_slug}.grandchild.pid"));
        let deadline = Instant::now() + Duration::from_secs(2);
        while !pid_path.exists() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let raw = std::fs::read_to_string(&pid_path).expect("read grandchild pid file");
        let gpid: u32 = raw.trim().parse().expect("parse grandchild pid");
        assert!(
            !is_pid_reaped_esrch(gpid),
            "grandchild pid {gpid} should be alive before drop"
        );
        grandchild_pids.push(gpid);
    }

    // Drop `StudioCrewBackend` directly WITHOUT awaiting `crew.shutdown().await`.
    drop(crew);

    for pid in child_pids {
        assert!(
            wait_for_pid_esrch(pid, Duration::from_secs(2)).await,
            "ACP child pid {pid} survived raw StudioCrewBackend drop!"
        );
    }
    for gpid in grandchild_pids {
        assert!(
            wait_for_pid_esrch(gpid, Duration::from_secs(2)).await,
            "ACP grandchild pid {gpid} survived raw StudioCrewBackend drop!"
        );
    }
    for sock in &sock_paths {
        assert!(
            !sock.exists(),
            "socket {} leaked after raw StudioCrewBackend drop!",
            sock.display()
        );
    }
    assert!(
        !runtime_dir.exists(),
        "temp runtime_dir {} leaked after raw StudioCrewBackend drop!",
        runtime_dir.display()
    );

    let _ = std::fs::remove_dir_all(&proj_dir);
}

#[tokio::test]
async fn scoped_turn_cancel_foreign_quick_choice_rejection_and_shared_cluster_turn_id() {
    let proj_dir = temp_project_dir("scoped-cancel-qc");
    let session = open_saved_session_backend(&proj_dir);

    let harness_cfg = AcpHarnessConfig::for_kind(AcpHarnessKind::AgyAcp)
        .with_command_override(mock_agent_bin(), Vec::new())
        .expect("override mock-acp-agent");
    let crew = StudioCrewBackend::boot(
        Arc::clone(&session),
        StudioCrewConfig::new(harness_cfg).with_mcp_bridge_exe(mock_agent_bin()),
    )
    .await
    .expect("boot StudioCrewBackend");
    let events_rx = crew.subscribe_events();

    // 1. Start `turn_1` (blocks non-blockingly on ACP `RequestPermissionRequest`) and queue `turn_2` behind it.
    let turn_1 = crew
        .submit_chat_turn(
            CrewChatRequest::new("Please request_permission before changing tempo", None).unwrap(),
        )
        .expect("submit turn_1");
    let _ = wait_for_quick_choice_prompt(&events_rx, turn_1, Duration::from_secs(5)).await;
    assert_eq!(crew.orchestrator().active_cluster_turn_id(), Some(turn_1));

    let turn_2 = crew
        .submit_chat_turn(CrewChatRequest::new("Change tempo to 132 BPM", None).unwrap())
        .expect("queue turn_2");

    // 2. Cancelling an unrelated/unknown TurnId AND cancelling queued `turn_2` must NOT cancel active `turn_1`.
    crew.send_command(ProjectCommand::CancelCrewTurn {
        turn_id: Some(TurnId::new(999_999)),
    })
    .expect("cancel unknown turn_id");
    crew.send_command(ProjectCommand::CancelCrewTurn {
        turn_id: Some(turn_2),
    })
    .expect("cancel queued turn_2");

    // 3. Clicking a foreign/unrecognized Quick-Choice option ID (e.g. from an advisory MCP prompt)
    //    must return `false` and leave `turn_1`'s pending ACP permission request intact!
    let foreign_reply = QuickChoiceReply::new(
        Some(turn_1),
        CrewRole::Producer,
        "choice_foreign_mcp_chip",
        "Unrelated Vibe Chip",
    )
    .expect("valid foreign QuickChoiceReply");
    assert!(
        !crew.orchestrator().resolve_quick_choice(&foreign_reply),
        "foreign option_id must not resolve pending ACP permission prompt"
    );

    // 4. Selecting a valid option ID on `turn_1` now resolves `turn_1` cleanly to 86.0 BPM,
    //    proving neither the foreign Quick-Choice nor `CancelCrewTurn(turn_2)` disturbed `turn_1`!
    let valid_reply = QuickChoiceReply::new(
        Some(turn_1),
        CrewRole::Producer,
        "opt_lofi_86",
        "Midnight Lo-Fi (86 BPM)",
    )
    .expect("valid QuickChoiceReply");
    crew.send_command(ProjectCommand::SelectQuickChoice(valid_reply))
        .expect("resolve turn_1 with valid option_id");

    let turn_1_events = wait_for_turn_completed(&events_rx, turn_1, Duration::from_secs(5)).await;
    assert!(turn_1_events.iter().any(|ev| matches!(
        ev,
        BackendEvent::CrewTurn(CrewTurnEvent::TurnFinished { turn_id, .. }) if *turn_id == turn_1
    )));
    assert_eq!(session.snapshot().transport.bpm, 86.0);

    // 5. Queued `turn_2` immediately drains as cancelled without altering the 86.0 BPM state,
    //    and the shared `McpSocketCluster` active turn cell returns to `None` (`0`).
    let turn_2_events = wait_for_turn_completed(&events_rx, turn_2, Duration::from_secs(5)).await;
    assert!(turn_2_events.iter().any(|ev| matches!(
        ev,
        BackendEvent::CrewTurn(CrewTurnEvent::TurnFailed { turn_id, .. }) if *turn_id == turn_2
    )));
    assert_eq!(session.snapshot().transport.bpm, 86.0);
    assert_eq!(crew.orchestrator().active_cluster_turn_id(), None);

    // Verify `ActionPill` stamped by `McpSocketCluster` during `turn_1` carries `Some(turn_1)`.
    assert!(
        session
            .recorded_action_pills()
            .iter()
            .any(|pill| pill.turn_id == Some(turn_1)),
        "expected McpSocketCluster to stamp active turn_1 onto emitted ActionPill"
    );

    crew.shutdown().await.expect("clean shutdown");
    let _ = std::fs::remove_dir_all(&proj_dir);
}

#[test]
fn pool_config_rejects_duplicate_roles_empty_paths_and_shared_socket_paths() {
    let harness_cfg = AcpHarnessConfig::for_kind(AcpHarnessKind::AgyAcp);
    let cwd = PathBuf::from("/tmp/isor-pool-cfg-test.isor");
    let bridge = mock_agent_bin();

    // 1. Duplicate role (`Producer` twice, `Mixer` missing) -> rejected.
    let dup_roles = [
        (CrewRole::Producer, PathBuf::from("/tmp/p.sock")),
        (CrewRole::Composer, PathBuf::from("/tmp/c.sock")),
        (CrewRole::Sound, PathBuf::from("/tmp/s.sock")),
        (CrewRole::Producer, PathBuf::from("/tmp/p2.sock")),
    ];
    assert!(
        AcpSessionPoolConfig::new(harness_cfg.clone(), cwd.clone(), bridge.clone(), dup_roles)
            .is_err()
    );

    // 2. Empty socket path -> rejected.
    let empty_sock = [
        (CrewRole::Producer, PathBuf::from("/tmp/p.sock")),
        (CrewRole::Composer, PathBuf::new()),
        (CrewRole::Sound, PathBuf::from("/tmp/s.sock")),
        (CrewRole::Mixer, PathBuf::from("/tmp/m.sock")),
    ];
    assert!(
        AcpSessionPoolConfig::new(harness_cfg.clone(), cwd.clone(), bridge.clone(), empty_sock)
            .is_err()
    );

    // 3. Two distinct roles sharing the exact same socket path -> rejected.
    let shared_sock_path = [
        (CrewRole::Producer, PathBuf::from("/tmp/p.sock")),
        (CrewRole::Composer, PathBuf::from("/tmp/p.sock")),
        (CrewRole::Sound, PathBuf::from("/tmp/s.sock")),
        (CrewRole::Mixer, PathBuf::from("/tmp/m.sock")),
    ];
    assert!(
        AcpSessionPoolConfig::new(
            harness_cfg.clone(),
            cwd.clone(),
            bridge.clone(),
            shared_sock_path,
        )
        .is_err()
    );

    // 4. All 4 distinct roles (even in reverse order) with distinct non-empty paths -> accepted.
    let valid_permuted = [
        (CrewRole::Mixer, PathBuf::from("/tmp/m.sock")),
        (CrewRole::Sound, PathBuf::from("/tmp/s.sock")),
        (CrewRole::Composer, PathBuf::from("/tmp/c.sock")),
        (CrewRole::Producer, PathBuf::from("/tmp/p.sock")),
    ];
    let cfg = AcpSessionPoolConfig::new(harness_cfg, cwd, bridge, valid_permuted)
        .expect("4 distinct roles with distinct non-empty paths must succeed");
    assert_eq!(
        cfg.socket_for_role(CrewRole::Producer),
        Path::new("/tmp/p.sock")
    );
    assert_eq!(
        cfg.socket_for_role(CrewRole::Composer),
        Path::new("/tmp/c.sock")
    );
    assert_eq!(
        cfg.socket_for_role(CrewRole::Sound),
        Path::new("/tmp/s.sock")
    );
    assert_eq!(
        cfg.socket_for_role(CrewRole::Mixer),
        Path::new("/tmp/m.sock")
    );
}
