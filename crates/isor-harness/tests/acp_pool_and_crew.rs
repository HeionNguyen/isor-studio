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
    AcpHarnessConfig, AcpHarnessKind, BackendEvent, CatalogSearchSamplesArgs,
    CatalogSearchSamplesResult, CrewChatRequest, CrewRole, CrewRoutingMode, CrewTurnEvent, JobId,
    McpToolId, ProjectCommand, QuickChoicePrompt, QuickChoiceReply, SampleCatalogQuery,
    SampleCatalogState, SampleCategory, SampleSearchResponse, StudioBackendHandle, TurnId,
};
use isor_session::{SessionBackend, SessionState, SessionStore, save_isor_folder};
use rmcp::model::{CallToolRequestParams, ClientCapabilities, ClientConfig, Implementation};
use rmcp::service::ServiceExt;
use tokio::net::UnixStream;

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

fn write_test_wav_pcm16_mono(path: &Path, sample_rate: u32, freq_hz: f32, duration_ms: u32) {
    let total_frames = ((u64::from(sample_rate) * u64::from(duration_ms)) / 1000).max(64) as usize;
    let data_bytes = (total_frames * 2) as u32;
    let riff_size = 36 + data_bytes;

    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16_u32.to_le_bytes());
    out.extend_from_slice(&1_u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1_u16.to_le_bytes()); // mono
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    out.extend_from_slice(&2_u16.to_le_bytes());
    out.extend_from_slice(&16_u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());

    let sr = sample_rate as f32;
    for i in 0..total_frames {
        let t = i as f32 / sr;
        let env = (-t * 5.0).exp();
        let sample = (std::f32::consts::TAU * freq_hz * t).sin() * env * 0.7;
        let pcm = (sample.clamp(-1.0, 1.0) * f32::from(i16::MAX)) as i16;
        out.extend_from_slice(&pcm.to_le_bytes());
    }

    std::fs::write(path, out).expect("write synthetic test WAV file");
}

async fn wait_for_catalog_state<F>(
    rx: &async_channel::Receiver<BackendEvent>,
    timeout: Duration,
    mut predicate: F,
) -> SampleCatalogState
where
    F: FnMut(&SampleCatalogState) -> bool,
{
    let deadline = Instant::now() + timeout;
    let mut seen = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for SampleCatalogUpdated; seen so far: {seen:#?}"
        );
        let ev = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out awaiting SampleCatalogUpdated")
            .expect("event channel closed unexpectedly");
        if let BackendEvent::SampleCatalogUpdated(state) = ev {
            if predicate(&state) {
                return state;
            }
            seen.push(state);
        }
    }
}

async fn wait_for_sample_search_results(
    rx: &async_channel::Receiver<BackendEvent>,
    timeout: Duration,
) -> SampleSearchResponse {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for SampleSearchResults"
        );
        let ev = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out awaiting SampleSearchResults")
            .expect("event channel closed unexpectedly");
        if let BackendEvent::SampleSearchResults(response) = ev {
            return response;
        }
    }
}

#[tokio::test]
async fn studio_crew_backend_folder_rescan_query_cancel_and_zero_orphan_shutdown() {
    let proj_dir = temp_project_dir("catalog-crew-be");
    let sample_dir = proj_dir.join("sample_pack_a");
    let cancel_dir = proj_dir.join("sample_pack_cancel");
    std::fs::create_dir_all(&sample_dir).expect("create sample_pack_a");
    std::fs::create_dir_all(&cancel_dir).expect("create sample_pack_cancel");

    write_test_wav_pcm16_mono(
        &sample_dir.join("punchy_kick_90bpm_Fm.wav"),
        48_000,
        62.0,
        220,
    );
    write_test_wav_pcm16_mono(
        &sample_dir.join("crisp_snare_90bpm.wav"),
        48_000,
        340.0,
        180,
    );
    write_test_wav_pcm16_mono(
        &sample_dir.join("warm_rhodes_90bpm_Fm.wav"),
        48_000,
        440.0,
        240,
    );

    // Populate a larger secondary folder so explicit rescan + CancelJob exercises cancellation.
    for idx in 0..24_u32 {
        write_test_wav_pcm16_mono(
            &cancel_dir.join(format!("bulk_loop_{idx:02}_120bpm.wav")),
            48_000,
            220.0 + (idx as f32) * 15.0,
            400,
        );
    }

    let db_path = proj_dir.join("studio_catalog.db");
    let session = open_saved_session_backend(&proj_dir);
    let harness_cfg = AcpHarnessConfig::for_kind(AcpHarnessKind::AgyAcp)
        .with_command_override(mock_agent_bin(), Vec::new())
        .expect("override mock-acp-agent");

    let crew = StudioCrewBackend::boot(
        Arc::clone(&session),
        StudioCrewConfig::new(harness_cfg.clone())
            .with_mcp_bridge_exe(mock_agent_bin())
            .with_catalog_db_path(&db_path),
    )
    .await
    .expect("boot StudioCrewBackend with live SQLite catalog");
    let events = crew.subscribe_events();

    // 1. AddSampleFolder -> registers folder, emits SampleCatalogUpdated, and runs background scan.
    crew.send_command(ProjectCommand::AddSampleFolder {
        path: sample_dir.clone(),
    })
    .expect("AddSampleFolder succeeds");

    let after_add = wait_for_catalog_state(&events, Duration::from_secs(10), |s| {
        !s.status.is_scanning && s.status.indexed_samples == 3
    })
    .await;
    assert_eq!(after_add.folders.len(), 1);
    let folder_id_a = after_add.folders[0].folder_id.clone();
    assert_eq!(after_add.folders[0].indexed_count, 3);
    assert!(after_add.folders[0].last_scanned_epoch_ms.is_some());

    // 2. Shared catalog handle is IMMEDIATELY searchable via `@sound`'s live Unix MCP socket.
    let sound_stream = UnixStream::connect(crew.socket_path(CrewRole::Sound))
        .await
        .expect("connect to @sound MCP socket");
    let sound_client = ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("catalog-crew-sound-test", "0.1.0"),
    )
    .serve(sound_stream)
    .await
    .expect("handshake @sound MCP client");

    let mcp_args = CatalogSearchSamplesArgs::new(
        "kick",
        Some("kick".to_owned()),
        Some(90.0),
        Some("Fm".to_owned()),
        8,
    )
    .unwrap();
    let mcp_args_map = match serde_json::to_value(&mcp_args).expect("serialize args") {
        serde_json::Value::Object(map) => map,
        other => panic!("expected object map, got {other:?}"),
    };
    let mcp_res = sound_client
        .call_tool(
            CallToolRequestParams::new(McpToolId::CatalogSearchSamples.as_str())
                .with_arguments(mcp_args_map),
        )
        .await
        .expect("@sound MCP catalog.search_samples call");
    assert_ne!(mcp_res.is_error, Some(true));
    let mcp_parsed: CatalogSearchSamplesResult = serde_json::from_value(
        mcp_res
            .structured_content
            .clone()
            .expect("structured_content present"),
    )
    .expect("decode CatalogSearchSamplesResult");
    assert_eq!(mcp_parsed.matches.len(), 1);
    assert!(
        mcp_parsed.matches[0]
            .path
            .ends_with("punchy_kick_90bpm_Fm.wav")
    );
    assert!(mcp_parsed.matches[0].sha256.is_some());
    assert!(mcp_parsed.matches[0].integrated_lufs.is_some());
    let _ = sound_client.cancel().await;

    // 3. QuerySampleCatalog runs off-thread and emits BackendEvent::SampleSearchResults.
    let query = SampleCatalogQuery::new(
        "rhodes",
        Some(SampleCategory::Keys),
        Some(90.0),
        Some("Fm".to_owned()),
        16,
    )
    .unwrap();
    crew.send_command(ProjectCommand::QuerySampleCatalog(query.clone()))
        .expect("QuerySampleCatalog succeeds");
    let search_resp = wait_for_sample_search_results(&events, Duration::from_secs(5)).await;
    assert_eq!(search_resp.query, query);
    assert_eq!(search_resp.matches.len(), 1);
    assert!(
        search_resp.matches[0]
            .path
            .ends_with("warm_rhodes_90bpm_Fm.wav")
    );
    assert!(search_resp.matches[0].spectral_centroid_hz.is_some());
    assert!(search_resp.matches[0].crest_factor_db.is_some());

    // 4. Add second folder directly to DB, then trigger explicit RescanSampleCatalog + CancelJob.
    let folder_id_cancel = {
        let db = crew.catalog_db().lock().expect("lock catalog db");
        db.add_folder(&cancel_dir)
            .expect("add bulk folder")
            .folder_id
    };
    let rescan_job = JobId::new(77);
    crew.send_command(ProjectCommand::RescanSampleCatalog {
        job_id: Some(rescan_job),
    })
    .expect("RescanSampleCatalog succeeds");
    crew.send_command(ProjectCommand::CancelJob { job_id: rescan_job })
        .expect("CancelJob for active catalog scan returns Ok(())");

    let after_cancel = wait_for_catalog_state(&events, Duration::from_secs(10), |s| {
        !s.status.is_scanning && s.status.active_job_id.is_none()
    })
    .await;
    assert!(!after_cancel.status.is_scanning);
    assert!(after_cancel.status.active_job_id.is_none());

    // Benign late / unknown CancelJob must still return Ok(()).
    crew.send_command(ProjectCommand::CancelJob {
        job_id: JobId::new(99_999),
    })
    .expect("unknown CancelJob is a benign no-op");

    // 5. RemoveSampleFolder cascades deletes and emits SampleCatalogUpdated.
    crew.send_command(ProjectCommand::RemoveSampleFolder {
        folder_id: folder_id_cancel,
    })
    .expect("RemoveSampleFolder cancel_dir");
    let after_remove_cancel = wait_for_catalog_state(&events, Duration::from_secs(5), |s| {
        s.folders.len() == 1 && s.folders[0].folder_id == folder_id_a
    })
    .await;
    assert_eq!(after_remove_cancel.status.indexed_samples, 3);

    crew.send_command(ProjectCommand::RemoveSampleFolder {
        folder_id: folder_id_a,
    })
    .expect("RemoveSampleFolder sample_dir");
    let after_remove_all =
        wait_for_catalog_state(&events, Duration::from_secs(5), |s| s.folders.is_empty()).await;
    assert_eq!(after_remove_all.status.indexed_samples, 0);

    // 6. Explicit shutdown() while ACP producer + catalog scan are active -> 0 orphan processes/sockets.
    crew.warm_producer().await.expect("warm @producer");
    let pids_shutdown = crew.active_pids();
    assert!(!pids_shutdown.is_empty());
    let sock_paths_shutdown: Vec<PathBuf> = [
        CrewRole::Producer,
        CrewRole::Composer,
        CrewRole::Sound,
        CrewRole::Mixer,
    ]
    .into_iter()
    .map(|r| crew.socket_path(r).to_path_buf())
    .collect();
    crew.send_command(ProjectCommand::RescanSampleCatalog {
        job_id: Some(JobId::new(88)),
    })
    .expect("start rescan prior to shutdown");
    crew.shutdown()
        .await
        .expect("clean StudioCrewBackend shutdown");
    assert!(!crew.is_catalog_scan_active());
    for (_, pid) in pids_shutdown {
        assert!(
            wait_for_pid_esrch(pid, Duration::from_secs(5)).await,
            "ACP process {pid} survived explicit shutdown"
        );
    }
    for sock in sock_paths_shutdown {
        assert!(
            !sock.exists(),
            "socket {} survived shutdown",
            sock.display()
        );
    }

    // 7. Raw Drop without calling shutdown().await while ACP + catalog scan are active -> 0 orphans.
    let db_path_drop = proj_dir.join("studio_catalog_drop.db");
    let session2 = open_saved_session_backend(&proj_dir);
    let crew_drop = StudioCrewBackend::boot(
        Arc::clone(&session2),
        StudioCrewConfig::new(harness_cfg)
            .with_mcp_bridge_exe(mock_agent_bin())
            .with_catalog_db_path(&db_path_drop),
    )
    .await
    .expect("boot second StudioCrewBackend for raw drop check");
    crew_drop.warm_producer().await.expect("warm @producer #2");
    let pids_drop = crew_drop.active_pids();
    assert!(!pids_drop.is_empty());
    let sock_paths_drop: Vec<PathBuf> = [
        CrewRole::Producer,
        CrewRole::Composer,
        CrewRole::Sound,
        CrewRole::Mixer,
    ]
    .into_iter()
    .map(|r| crew_drop.socket_path(r).to_path_buf())
    .collect();
    crew_drop
        .send_command(ProjectCommand::AddSampleFolder {
            path: cancel_dir.clone(),
        })
        .expect("start background scan prior to raw drop");

    // Raw drop joins the scan worker cleanly and terminates all ACP subprocess groups & sockets.
    drop(crew_drop);

    for (_, pid) in pids_drop {
        assert!(
            wait_for_pid_esrch(pid, Duration::from_secs(5)).await,
            "ACP process {pid} survived raw drop"
        );
    }
    for sock in sock_paths_drop {
        assert!(
            !sock.exists(),
            "socket {} survived raw drop",
            sock.display()
        );
    }

    let _ = std::fs::remove_dir_all(&proj_dir);
}

#[tokio::test]
async fn catalog_remove_folder_during_wal_scan_has_zero_fk_errors_and_indexes_remaining_folder() {
    let proj_dir = temp_project_dir("catalog-rm-during-scan");
    let folder_a = proj_dir.join("pack_alpha_remove");
    let folder_b = proj_dir.join("pack_beta_keep");
    std::fs::create_dir_all(&folder_a).expect("create pack_alpha_remove");
    std::fs::create_dir_all(&folder_b).expect("create pack_beta_keep");

    for idx in 0..48_u32 {
        write_test_wav_pcm16_mono(
            &folder_a.join(format!("alpha_remove_kick_{idx:02}_120bpm.wav")),
            48_000,
            65.0 + (idx as f32),
            260,
        );
    }
    for idx in 0..16_u32 {
        write_test_wav_pcm16_mono(
            &folder_b.join(format!("beta_keep_snare_{idx:02}_120bpm.wav")),
            48_000,
            240.0 + (idx as f32) * 3.0,
            220,
        );
    }

    let db_path = proj_dir.join("wal_concurrent_remove.db");
    let session = open_saved_session_backend(&proj_dir);
    let harness_cfg = AcpHarnessConfig::for_kind(AcpHarnessKind::AgyAcp)
        .with_command_override(mock_agent_bin(), Vec::new())
        .expect("override mock-acp-agent");

    let crew = StudioCrewBackend::boot(
        Arc::clone(&session),
        StudioCrewConfig::new(harness_cfg)
            .with_mcp_bridge_exe(mock_agent_bin())
            .with_catalog_db_path(&db_path),
    )
    .await
    .expect("boot StudioCrewBackend");
    let events = crew.subscribe_events();

    let (folder_a_id, folder_b_id) = {
        let db = crew.catalog_db().lock().expect("lock catalog db");
        let a = db.add_folder(&folder_a).expect("add folder_a").folder_id;
        let b = db.add_folder(&folder_b).expect("add folder_b").folder_id;
        (a, b)
    };

    // Start a tracked WAL scan across both folders, then remove folder_a while scanning is active.
    crew.send_command(ProjectCommand::RescanSampleCatalog {
        job_id: Some(JobId::new(301)),
    })
    .expect("start WAL rescan");

    let _ = wait_for_catalog_state(&events, Duration::from_secs(5), |s| s.status.is_scanning).await;

    crew.send_command(ProjectCommand::RemoveSampleFolder {
        folder_id: folder_a_id.clone(),
    })
    .expect("RemoveSampleFolder during active WAL scan succeeds");

    // Collect every SampleCatalogUpdated until the follow-up incremental scan finishes indexing
    // folder_b completely. Zero FK errors and zero resurrection of folder_a must occur.
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut saw_folder_a_removed = false;

    let final_state = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for remaining folder_b to finish indexing"
        );
        let ev = tokio::time::timeout(remaining, events.recv())
            .await
            .expect("timed out awaiting BackendEvent")
            .expect("event channel closed");
        if let BackendEvent::SampleCatalogUpdated(state) = ev {
            assert_eq!(
                state.status.error_count, 0,
                "concurrent RemoveSampleFolder must not produce SQLite FK errors: {state:#?}"
            );
            assert!(
                state.status.last_error.is_none(),
                "unexpected last_error during concurrent RemoveSampleFolder: {state:#?}"
            );

            let has_a = state.folders.iter().any(|f| f.folder_id == folder_a_id);
            if saw_folder_a_removed {
                assert!(
                    !has_a,
                    "removed folder_a must never resurrect in later SampleCatalogUpdated events: {state:#?}"
                );
            } else if !has_a {
                saw_folder_a_removed = true;
            }

            if saw_folder_a_removed
                && !state.status.is_scanning
                && state.folders.len() == 1
                && state.folders[0].folder_id == folder_b_id
                && state.status.indexed_samples == 16
            {
                break state;
            }
        }
    };

    assert_eq!(final_state.folders.len(), 1);
    assert_eq!(final_state.folders[0].folder_id, folder_b_id);
    assert_eq!(final_state.folders[0].indexed_count, 16);
    assert_eq!(final_state.status.indexed_samples, 16);

    // Ensure no trailing stale event resurrects folder_a.
    tokio::time::sleep(Duration::from_millis(100)).await;
    while let Ok(ev) = events.try_recv() {
        if let BackendEvent::SampleCatalogUpdated(state) = ev {
            assert_eq!(state.status.error_count, 0);
            assert!(state.status.last_error.is_none());
            assert!(
                state.folders.iter().all(|f| f.folder_id != folder_a_id),
                "stale trailing event resurrected removed folder_a: {state:#?}"
            );
        }
    }

    // Querying confirms only folder_b samples exist in FTS5.
    let q_keep = SampleCatalogQuery::new("beta_keep_snare", None, None, None, 32).unwrap();
    crew.send_command(ProjectCommand::QuerySampleCatalog(q_keep))
        .expect("query kept samples");
    let keep_resp = wait_for_sample_search_results(&events, Duration::from_secs(5)).await;
    assert_eq!(keep_resp.matches.len(), 16);

    let q_removed = SampleCatalogQuery::new("alpha_remove_kick", None, None, None, 32).unwrap();
    crew.send_command(ProjectCommand::QuerySampleCatalog(q_removed))
        .expect("query removed samples");
    let removed_resp = wait_for_sample_search_results(&events, Duration::from_secs(5)).await;
    assert!(removed_resp.matches.is_empty());

    crew.shutdown().await.expect("clean shutdown");
    let _ = std::fs::remove_dir_all(&proj_dir);
}

#[tokio::test]
async fn catalog_locked_broadcasts_prevent_stale_progress_clobber_and_late_is_scanning_false() {
    let proj_dir = temp_project_dir("catalog-broadcast-order");
    let folder_a = proj_dir.join("pack_a_bulk");
    let folder_b = proj_dir.join("pack_b_added_mid_scan");
    std::fs::create_dir_all(&folder_a).expect("create pack_a_bulk");
    std::fs::create_dir_all(&folder_b).expect("create pack_b_added_mid_scan");

    // > 64 files in folder_a so multiple 64-file progress ticks fire during WAL scanning.
    for idx in 0..80_u32 {
        write_test_wav_pcm16_mono(
            &folder_a.join(format!("bulk_kick_{idx:02}_124bpm.wav")),
            48_000,
            70.0 + (idx as f32),
            160,
        );
    }
    for idx in 0..4_u32 {
        write_test_wav_pcm16_mono(
            &folder_b.join(format!("mid_add_clap_{idx:02}_124bpm.wav")),
            48_000,
            420.0 + (idx as f32) * 10.0,
            160,
        );
    }

    let db_path = proj_dir.join("broadcast_order.db");
    let session = open_saved_session_backend(&proj_dir);
    let harness_cfg = AcpHarnessConfig::for_kind(AcpHarnessKind::AgyAcp)
        .with_command_override(mock_agent_bin(), Vec::new())
        .expect("override mock-acp-agent");

    let crew = StudioCrewBackend::boot(
        Arc::clone(&session),
        StudioCrewConfig::new(harness_cfg)
            .with_mcp_bridge_exe(mock_agent_bin())
            .with_catalog_db_path(&db_path),
    )
    .await
    .expect("boot StudioCrewBackend");
    let events = crew.subscribe_events();

    {
        let db = crew.catalog_db().lock().expect("lock catalog db");
        let _ = db.add_folder(&folder_a).expect("add folder_a");
    }

    // 1. Start tracked RescanSampleCatalog, then concurrently AddSampleFolder(folder_b) mid-scan.
    //    Progress ticks on the WAL scan must read live folders and never clobber folder_b away,
    //    and scan #1 finishing while scan #2 is queued must never emit a premature `is_scanning = false`.
    let job_1 = JobId::new(401);
    crew.send_command(ProjectCommand::RescanSampleCatalog {
        job_id: Some(job_1),
    })
    .expect("enqueue tracked scan #1");
    let started = wait_for_catalog_state(&events, Duration::from_secs(5), |s| {
        s.status.is_scanning && s.status.active_job_id == Some(job_1)
    })
    .await;
    assert_eq!(started.folders.len(), 1);

    crew.send_command(ProjectCommand::AddSampleFolder {
        path: folder_b.clone(),
    })
    .expect("AddSampleFolder mid-scan succeeds");

    // Collect all SampleCatalogUpdated events until all scans complete.
    let mut updates = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for scans to settle; seen: {updates:#?}"
        );
        let ev = tokio::time::timeout(remaining, events.recv())
            .await
            .expect("timed out awaiting SampleCatalogUpdated")
            .expect("event channel closed");
        if let BackendEvent::SampleCatalogUpdated(state) = ev {
            let done = !state.status.is_scanning
                && state.folders.len() == 2
                && state.status.indexed_samples == 84;
            updates.push(state);
            if done {
                break;
            }
        }
    }

    let mut saw_two_folders = false;
    for (idx, state) in updates.iter().enumerate() {
        assert_eq!(state.status.error_count, 0);
        if saw_two_folders {
            assert_eq!(
                state.folders.len(),
                2,
                "stale progress tick clobbered newly added folder_b at event #{idx}: {state:#?}"
            );
        } else if state.folders.len() == 2 {
            saw_two_folders = true;
        }
        // Any non-final update emitted while folder_b's queued scan is still pending must not
        // falsely drop `is_scanning` to `false` and then flip back to `true`.
        if idx + 1 < updates.len() && saw_two_folders {
            assert!(
                state.status.is_scanning,
                "premature is_scanning=false emitted before queued scan finished at event #{idx}: {updates:#?}"
            );
        }
    }
    assert!(saw_two_folders);

    // 2. Back-to-back tracked scans: Scan #2 enqueued while Scan #1 is active must never be
    //    clobbered by a late `is_scanning = false` from Scan #1.
    let job_a = JobId::new(501);
    let job_b = JobId::new(502);
    crew.send_command(ProjectCommand::RescanSampleCatalog {
        job_id: Some(job_a),
    })
    .expect("enqueue back-to-back scan A");
    crew.send_command(ProjectCommand::RescanSampleCatalog {
        job_id: Some(job_b),
    })
    .expect("enqueue back-to-back scan B");

    let mut b2b_events = Vec::new();
    let deadline_b2b = Instant::now() + Duration::from_secs(10);
    loop {
        let remaining = deadline_b2b.saturating_duration_since(Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for back-to-back scans"
        );
        match tokio::time::timeout(Duration::from_millis(200).min(remaining), events.recv()).await {
            Ok(Ok(BackendEvent::SampleCatalogUpdated(state))) => {
                b2b_events.push(state);
            }
            Ok(Ok(_)) => {}
            Ok(Err(_)) => panic!("event channel closed unexpectedly"),
            Err(_) => {
                if !crew.is_catalog_scan_active()
                    && b2b_events.last().is_some_and(|s| !s.status.is_scanning)
                {
                    break;
                }
            }
        }
    }

    assert!(!b2b_events.is_empty());
    // Once `job_b` is active, there must be no `is_scanning = false` followed later by
    // `is_scanning = true` (which would indicate Scan A emitted a late `false` over Scan B).
    let mut saw_job_b_active = false;
    let mut saw_false_after_job_b = false;
    for state in &b2b_events {
        if state.status.is_scanning && state.status.active_job_id == Some(job_b) {
            assert!(
                !saw_false_after_job_b,
                "late is_scanning=false clobbered active job_b: {b2b_events:#?}"
            );
            saw_job_b_active = true;
        } else if saw_job_b_active && !state.status.is_scanning {
            saw_false_after_job_b = true;
        } else if saw_false_after_job_b {
            assert!(
                !state.status.is_scanning,
                "scanning resumed after premature is_scanning=false: {b2b_events:#?}"
            );
        }
    }
    assert!(
        b2b_events
            .last()
            .is_some_and(|s| !s.status.is_scanning && s.status.active_job_id.is_none())
    );

    crew.shutdown().await.expect("clean shutdown");
    let _ = std::fs::remove_dir_all(&proj_dir);
}

#[tokio::test]
async fn catalog_query_sequence_fencing_never_emits_stale_search_after_newer_query() {
    let proj_dir = temp_project_dir("catalog-query-fence");
    let sample_dir = proj_dir.join("pack_query_fence");
    std::fs::create_dir_all(&sample_dir).expect("create pack_query_fence");

    for idx in 0..12_u32 {
        write_test_wav_pcm16_mono(
            &sample_dir.join(format!("punchy_kick_{idx:02}_120bpm.wav")),
            48_000,
            60.0 + (idx as f32),
            120,
        );
        write_test_wav_pcm16_mono(
            &sample_dir.join(format!("crisp_snare_{idx:02}_120bpm.wav")),
            48_000,
            320.0 + (idx as f32),
            120,
        );
        write_test_wav_pcm16_mono(
            &sample_dir.join(format!("bright_hat_{idx:02}_120bpm.wav")),
            48_000,
            2400.0 + (idx as f32) * 5.0,
            100,
        );
        write_test_wav_pcm16_mono(
            &sample_dir.join(format!("deep_sub_bass_{idx:02}_120bpm.wav")),
            48_000,
            45.0 + (idx as f32),
            150,
        );
    }

    let db_path = proj_dir.join("query_fence.db");
    let session = open_saved_session_backend(&proj_dir);
    let harness_cfg = AcpHarnessConfig::for_kind(AcpHarnessKind::AgyAcp)
        .with_command_override(mock_agent_bin(), Vec::new())
        .expect("override mock-acp-agent");

    let crew = StudioCrewBackend::boot(
        Arc::clone(&session),
        StudioCrewConfig::new(harness_cfg)
            .with_mcp_bridge_exe(mock_agent_bin())
            .with_catalog_db_path(&db_path),
    )
    .await
    .expect("boot StudioCrewBackend");
    let events = crew.subscribe_events();

    crew.send_command(ProjectCommand::AddSampleFolder {
        path: sample_dir.clone(),
    })
    .expect("AddSampleFolder");
    let _ = wait_for_catalog_state(&events, Duration::from_secs(15), |s| {
        !s.status.is_scanning && s.status.indexed_samples == 48
    })
    .await;

    let burst_terms = [
        "k",
        "ki",
        "kic",
        "kick",
        "s",
        "sn",
        "sna",
        "snare",
        "h",
        "ha",
        "hat",
        "b",
        "ba",
        "bas",
        "bass",
        "deep_sub_bass",
    ];

    for _round in 0..5 {
        for term in burst_terms {
            let q = SampleCatalogQuery::new(term, None, None, None, 32).unwrap();
            crew.send_command(ProjectCommand::QuerySampleCatalog(q))
                .expect("dispatch rapid QuerySampleCatalog");
        }

        let mut received_indices: Vec<usize> = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for final fenced query result; received: {received_indices:?}"
            );
            let ev = tokio::time::timeout(remaining, events.recv())
                .await
                .expect("timed out awaiting SampleSearchResults")
                .expect("event channel closed");
            if let BackendEvent::SampleSearchResults(resp) = ev {
                let idx = burst_terms
                    .iter()
                    .position(|term| *term == resp.query.query.as_str())
                    .expect("received query must belong to burst");
                if let Some(&prev) = received_indices.last() {
                    assert!(
                        idx > prev,
                        "stale query '{}' (idx={idx}) emitted after newer query '{}' (idx={prev})",
                        resp.query.query,
                        burst_terms[prev]
                    );
                }
                received_indices.push(idx);
                if idx == burst_terms.len() - 1 {
                    assert_eq!(resp.matches.len(), 12);
                    break;
                }
            }
        }

        // Drain briefly to verify no older blocked task emits late after the latest query finished.
        tokio::time::sleep(Duration::from_millis(40)).await;
        while let Ok(ev) = events.try_recv() {
            if let BackendEvent::SampleSearchResults(resp) = ev {
                panic!(
                    "unexpected stale SampleSearchResults emitted after latest query: {:?}",
                    resp.query
                );
            }
        }
    }

    crew.shutdown().await.expect("clean shutdown");
    let _ = std::fs::remove_dir_all(&proj_dir);
}

#[tokio::test]
async fn subscribe_events_hydrates_persisted_catalog_on_restart_and_skips_empty_db() {
    let proj_dir = temp_project_dir("catalog-startup-hydrate");
    let sample_dir = proj_dir.join("persisted_pack");
    std::fs::create_dir_all(&sample_dir).expect("create persisted_pack");

    write_test_wav_pcm16_mono(
        &sample_dir.join("persisted_kick_110bpm.wav"),
        48_000,
        62.0,
        180,
    );
    write_test_wav_pcm16_mono(
        &sample_dir.join("persisted_snare_110bpm.wav"),
        48_000,
        320.0,
        180,
    );
    write_test_wav_pcm16_mono(
        &sample_dir.join("persisted_hat_110bpm.wav"),
        48_000,
        3800.0,
        140,
    );

    let db_path = proj_dir.join("persisted_catalog.db");
    let harness_cfg = AcpHarnessConfig::for_kind(AcpHarnessKind::AgyAcp)
        .with_command_override(mock_agent_bin(), Vec::new())
        .expect("override mock-acp-agent");

    // 1. Fresh empty DB: subscribe_events() must NOT emit spurious SampleCatalogUpdated.
    let session_1 = open_saved_session_backend(&proj_dir);
    let crew_1 = StudioCrewBackend::boot(
        Arc::clone(&session_1),
        StudioCrewConfig::new(harness_cfg.clone())
            .with_mcp_bridge_exe(mock_agent_bin())
            .with_catalog_db_path(&db_path),
    )
    .await
    .expect("boot initial StudioCrewBackend");
    let events_1 = crew_1.subscribe_events();

    tokio::time::sleep(Duration::from_millis(80)).await;
    while let Ok(ev) = events_1.try_recv() {
        assert!(
            !matches!(ev, BackendEvent::SampleCatalogUpdated(_)),
            "empty fresh DB should not emit SampleCatalogUpdated on subscribe_events()"
        );
    }

    // Populate persisted catalog and cleanly shut down.
    crew_1
        .send_command(ProjectCommand::AddSampleFolder {
            path: sample_dir.clone(),
        })
        .expect("AddSampleFolder");
    let indexed = wait_for_catalog_state(&events_1, Duration::from_secs(10), |s| {
        !s.status.is_scanning && s.status.indexed_samples == 3
    })
    .await;
    assert_eq!(indexed.folders.len(), 1);
    let persisted_folder_id = indexed.folders[0].folder_id.clone();
    crew_1.shutdown().await.expect("shutdown first instance");

    // 2. Restart a brand-new StudioCrewBackend against the same persisted catalog.db.
    //    Subscribing via subscribe_events() alone must hydrate folders & sample count.
    let session_2 = open_saved_session_backend(&proj_dir);
    let crew_2 = StudioCrewBackend::boot(
        Arc::clone(&session_2),
        StudioCrewConfig::new(harness_cfg)
            .with_mcp_bridge_exe(mock_agent_bin())
            .with_catalog_db_path(&db_path),
    )
    .await
    .expect("boot restarted StudioCrewBackend");
    let events_2 = crew_2.subscribe_events();

    let hydrated =
        wait_for_catalog_state(&events_2, Duration::from_secs(5), |s| !s.folders.is_empty()).await;
    assert!(!hydrated.status.is_scanning);
    assert!(hydrated.status.active_job_id.is_none());
    assert_eq!(hydrated.status.indexed_samples, 3);
    assert_eq!(hydrated.folders.len(), 1);
    assert_eq!(hydrated.folders[0].folder_id, persisted_folder_id);
    assert_eq!(hydrated.folders[0].indexed_count, 3);

    crew_2
        .shutdown()
        .await
        .expect("shutdown restarted instance");
    let _ = std::fs::remove_dir_all(&proj_dir);
}
