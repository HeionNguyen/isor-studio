//! Real-backend end-to-end integration verification for `StudioCrewBackend`, `AcpSessionPool`,
//! 3-mode `CrewRouter`, `McpSocketCluster`, real `mock-acp-agent` OS subprocesses, headless
//! `AudioEngine` / `RtProcessor` A/B preview sync, and headless GPUI `IsorWorkspace` Zone 4
//! streaming Studio Crew turns, Action Pills, non-blocking Quick-Choice Chips, ACP CLI Harness
//! switching, `AcceptPreview` / `RevertPreview`, and `0` orphan OS processes (`ESRCH`).

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use gpui::{
    Bounds, Entity, Modifiers, Pixels, Point, TestAppContext, VisualTestContext, point, px, size,
};
use isor_core::{ClipId, DEFAULT_SAMPLE_RATE, PitchClass, ScaleMode, TrackId};
use isor_engine::{AudioEngine, CROSSFADE_SAMPLES, DEFAULT_BUFFER_FRAMES};
use isor_harness::{
    ALL_CREW_ROLES, MAX_MCP_SOCKET_PATH_BYTES, ProcessGroupGuard, StudioCrewBackend,
    StudioCrewConfig,
};
use isor_protocol::{
    AbSlot, AcpHarnessConfig, AcpHarnessKind, CrewChatRequest, CrewRole, CrewRoutingMode,
    CrewTurnEvent, EngineBridge, LoopRange, ProjectCommand,
};
use isor_session::{
    SessionBackend, SessionState, build_demo_core_rack_session, load_isor_folder,
    preview_staging_dir, save_isor_folder,
};
use isor_workspace::{
    AB_ACCEPT_BTN_SELECTOR, AB_ACOUSTIC_METRICS_SELECTOR, AB_REVERT_BTN_SELECTOR,
    AB_SLOT_A_BTN_SELECTOR, AB_SLOT_B_BTN_SELECTOR, AB_UNDO_LOCK_BADGE_SELECTOR,
    CREW_CHAT_INPUT_SELECTOR, CREW_HARNESS_MENU_SELECTOR, CREW_HARNESS_SELECTOR,
    CREW_STREAM_FEED_SELECTOR, ChatEntry, IsorWorkspace, STICKY_AB_BAR_SELECTOR,
    action_pill_selector, crew_harness_option_selector,
};

const ISOR_CACHE_DIR_NAME: &str = ".isor-cache";

static TEMP_DIR_SEQ: AtomicU64 = AtomicU64::new(1);
static MOCK_ACP_AGENT_BIN: OnceLock<PathBuf> = OnceLock::new();
static ISOR_CLI_BIN: OnceLock<PathBuf> = OnceLock::new();

struct TempIsorProjectDir {
    root: PathBuf,
}

impl TempIsorProjectDir {
    fn new(tag: &str) -> Self {
        let seq = TEMP_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let root = std::env::temp_dir().join(format!("isor_acp_crew_e2e_{tag}_{pid}_{seq}"));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("create temporary E2E root directory");
        Self { root }
    }

    fn project_path(&self, folder_name: &str) -> PathBuf {
        self.root.join(folder_name)
    }
}

impl Drop for TempIsorProjectDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// Resolves a workspace binary living alongside `isor-studio` in the active Cargo target profile
/// directory, compiling it on demand when tests are invoked with `-p isor-app` standalone.
fn resolve_workspace_bin(
    cell: &'static OnceLock<PathBuf>,
    pkg: &str,
    bin_name: &str,
) -> &'static Path {
    cell.get_or_init(|| {
        let studio_bin = PathBuf::from(env!("CARGO_BIN_EXE_isor-studio"));
        let profile_dir = studio_bin
            .parent()
            .expect("CARGO_BIN_EXE_isor-studio has parent profile directory");
        let exe_name = format!("{bin_name}{}", std::env::consts::EXE_SUFFIX);
        let candidate = profile_dir.join(&exe_name);
        if candidate.is_file() {
            return candidate;
        }

        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .expect("resolve workspace root from crates/isor-app");
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"));
        let is_release = profile_dir
            .file_name()
            .is_some_and(|dir_name| dir_name == "release");

        let mut build_cmd = Command::new(cargo);
        build_cmd
            .current_dir(workspace_root)
            .args(["build", "-p", pkg, "--bin", bin_name, "--locked"]);
        if is_release {
            build_cmd.arg("--release");
        }
        if let Some(target_dir) = profile_dir.parent() {
            build_cmd.env("CARGO_TARGET_DIR", target_dir);
        }
        let status = build_cmd
            .status()
            .expect("build workspace helper binary for standalone -p isor-app test execution");
        assert!(
            status.success(),
            "cargo build -p {pkg} --bin {bin_name} failed with {status}"
        );
        assert!(
            candidate.is_file(),
            "expected built binary at '{}'",
            candidate.display()
        );
        candidate
    })
    .as_path()
}

fn resolve_mock_acp_agent_bin() -> &'static Path {
    resolve_workspace_bin(&MOCK_ACP_AGENT_BIN, "isor-harness", "mock-acp-agent")
}

fn resolve_isor_cli_bin() -> &'static Path {
    resolve_workspace_bin(&ISOR_CLI_BIN, "isor-cli", "isor-cli")
}

/// Recursively snapshots committed `<name>.isor/` project files on disk while excluding transient
/// `.isor-cache/` preview staging artifacts.
fn collect_committed_isor_files(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        let mut entries: Vec<_> = fs::read_dir(dir)
            .expect("read .isor project directory")
            .map(|entry| entry.expect("dir entry"))
            .collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            if path
                .file_name()
                .is_some_and(|name| name == ISOR_CACHE_DIR_NAME)
            {
                continue;
            }
            let meta = entry.metadata().expect("stat .isor project entry");
            if meta.is_dir() {
                walk(base, &path, out);
            } else if meta.is_file() {
                let rel = path
                    .strip_prefix(base)
                    .expect("relative .isor path")
                    .to_string_lossy()
                    .replace('\\', "/");
                let bytes = fs::read(&path).expect("read .isor project file");
                out.insert(rel, bytes);
            }
        }
    }

    let mut map = BTreeMap::new();
    walk(root, root, &mut map);
    map
}

#[cfg(unix)]
const POSIX_ESRCH: i32 = 3;

#[cfg(unix)]
unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

fn is_pid_reaped_esrch(pid: u32) -> bool {
    let Ok(raw_pid) = i32::try_from(pid) else {
        return false;
    };
    // SAFETY: signal `0` probes OS process existence without delivering a signal.
    let rc = unsafe { kill(raw_pid, 0) };
    let pid_reaped =
        rc == -1 && std::io::Error::last_os_error().raw_os_error() == Some(POSIX_ESRCH);
    if !pid_reaped {
        return false;
    }
    match ProcessGroupGuard::new(pid) {
        Ok(mut guard) => {
            let group_alive = guard.is_group_alive();
            guard.disarm();
            !group_alive
        }
        Err(_) => false,
    }
}

fn wait_for_pid_esrch_blocking(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if is_pid_reaped_esrch(pid) {
            return true;
        }
        if Instant::now() >= deadline {
            return is_pid_reaped_esrch(pid);
        }
        std::thread::sleep(Duration::from_millis(15));
    }
}

fn center_of(bounds: Bounds<Pixels>) -> Point<Pixels> {
    point(
        bounds.origin.x + bounds.size.width * 0.5,
        bounds.origin.y + bounds.size.height * 0.5,
    )
}

fn intern_selector(selector: &str) -> &'static str {
    static CACHE: OnceLock<Mutex<BTreeSet<&'static str>>> = OnceLock::new();
    let set = CACHE.get_or_init(|| Mutex::new(BTreeSet::new()));
    let mut guard = set.lock().expect("selector cache mutex");
    if let Some(&existing) = guard.get(selector) {
        return existing;
    }
    let leaked: &'static str = Box::leak(selector.to_owned().into_boxed_str());
    guard.insert(leaked);
    leaked
}

fn click_selector(vcx: &mut VisualTestContext, selector: &str) {
    let key = intern_selector(selector);
    let bounds = vcx.debug_bounds(key).unwrap_or_else(|| {
        panic!("expected debug selector `{selector}` in headless IsorWorkspace")
    });
    vcx.simulate_click(center_of(bounds), Modifiers::none());
    vcx.run_until_parked();
}

fn pump_workspace_until<F>(
    vcx: &mut VisualTestContext,
    timeout: Duration,
    description: &str,
    mut predicate: F,
) where
    F: FnMut(&mut VisualTestContext) -> bool,
{
    let deadline = Instant::now() + timeout;
    loop {
        vcx.run_until_parked();
        if predicate(vcx) {
            vcx.run_until_parked();
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out after {timeout:?} waiting for: {description}"
        );
        std::thread::sleep(Duration::from_millis(12));
    }
}

/// Steps `RtProcessor` past the A/B crossfade window and returns `(max_peak, final_crossfade_phase)`.
fn step_rt_processor_window(
    processor: &mut isor_engine::RtProcessor,
    block_count: usize,
) -> (f32, f32) {
    let frames_per_block = DEFAULT_BUFFER_FRAMES as usize;
    let mut interleaved = vec![0.0_f32; frames_per_block * 2];
    let mut max_peak = 0.0_f32;
    for _ in 0..block_count {
        interleaved.fill(0.0);
        processor.process_interleaved_f32(&mut interleaved, 2);
        for &sample in &interleaved {
            assert!(sample.is_finite(), "non-finite sample rendered: {sample}");
            max_peak = max_peak.max(sample.abs());
        }
    }
    (max_peak, processor.crossfade_phase())
}

#[test]
fn isor_studio_verify_boot_wires_and_shuts_down_studio_crew_backend_cleanly() {
    let temp = TempIsorProjectDir::new("verify_boot");
    let project_dir = temp.project_path("boot_check.isor");
    let demo = build_demo_core_rack_session(DEFAULT_SAMPLE_RATE).expect("build starter session");
    save_isor_folder(&project_dir, &demo).expect("save starter .isor folder");

    let studio_bin = PathBuf::from(env!("CARGO_BIN_EXE_isor-studio"));
    let default_boot = Command::new(&studio_bin)
        .arg("--verify-boot")
        .output()
        .expect("spawn isor-studio --verify-boot");
    assert!(
        default_boot.status.success(),
        "isor-studio --verify-boot failed: {}",
        String::from_utf8_lossy(&default_boot.stderr)
    );

    let project_boot = Command::new(&studio_bin)
        .arg("--verify-boot")
        .arg(&project_dir)
        .output()
        .expect("spawn isor-studio --verify-boot <project.isor>");
    assert!(
        project_boot.status.success(),
        "isor-studio --verify-boot <project.isor> failed: {}",
        String::from_utf8_lossy(&project_boot.stderr)
    );
}

#[gpui::test]
fn acp_studio_crew_parallel_cycle_ab_sync_accept_revert_quick_choice_harness_switch_and_zero_orphans_e2e(
    cx: &mut TestAppContext,
) {
    let mock_agent_exe = resolve_mock_acp_agent_bin().to_path_buf();
    let isor_cli_exe = resolve_isor_cli_bin().to_path_buf();
    assert!(mock_agent_exe.is_absolute() && mock_agent_exe.is_file());
    assert!(isor_cli_exe.is_absolute() && isor_cli_exe.is_file());

    let temp = TempIsorProjectDir::new("full_crew_e2e");
    let project_dir = temp.project_path("neon_parallel_crew.isor");

    // 1. Initialize clean `<name>.isor/` project folder on disk (120.0 BPM, 0 tracks).
    let init_state = SessionState::default();
    let baseline_bpm = init_state.bpm();
    save_isor_folder(&project_dir, &init_state).expect("save initial .isor project folder");
    let baseline_committed_disk = collect_committed_isor_files(&project_dir);
    assert!(baseline_committed_disk.contains_key("session.toml"));
    assert!(baseline_committed_disk.contains_key("mixer.toml"));

    // 2. Boot deterministic headless `(AudioEngine, RtProcessor)` + `SessionBackend` + `StudioCrewBackend`.
    let (engine, mut rt_processor) =
        AudioEngine::start_offline_pair(DEFAULT_SAMPLE_RATE).expect("start offline AudioEngine");
    let engine = Arc::new(engine);
    let session = Arc::new(
        SessionBackend::open_with_engine_bridge(
            &project_dir,
            Arc::clone(&engine) as Arc<dyn EngineBridge>,
        )
        .expect("open .isor project in SessionBackend"),
    );

    let tokio_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("start Tokio runtime for StudioCrewBackend");

    let harness_cfg = AcpHarnessConfig::for_kind(AcpHarnessKind::AgyAcp)
        .with_command_override(&mock_agent_exe, Vec::new())
        .expect("configure mock-acp-agent command override")
        .with_max_handoff_hops(3)
        .expect("max_handoff_hops = 3")
        .with_shutdown_grace_ms(250)
        .expect("250ms shutdown grace");

    let crew = tokio_rt
        .block_on(StudioCrewBackend::boot(
            Arc::clone(&session),
            StudioCrewConfig::new(harness_cfg)
                .with_mcp_bridge_exe(&isor_cli_exe)
                .with_warm_producer_on_boot(true),
        ))
        .expect("boot StudioCrewBackend with warm @producer");

    let runtime_dir = crew.runtime_dir().to_path_buf();
    let bound_sockets: Vec<PathBuf> = ALL_CREW_ROLES
        .iter()
        .map(|role| {
            let sock = crew.socket_path(*role).to_path_buf();
            assert!(
                sock.exists(),
                "expected bound MCP socket '{}'",
                sock.display()
            );
            assert!(
                sock.as_os_str().as_encoded_bytes().len() <= MAX_MCP_SOCKET_PATH_BYTES,
                "socket path '{}' exceeded {MAX_MCP_SOCKET_PATH_BYTES} bytes",
                sock.display()
            );
            sock
        })
        .collect();

    assert!(crew.is_role_warm(CrewRole::Producer));
    assert!(!crew.is_role_warm(CrewRole::Composer));
    assert!(!crew.is_role_warm(CrewRole::Sound));
    assert!(!crew.is_role_warm(CrewRole::Mixer));

    let mut all_spawned_pids = BTreeSet::new();
    for (_, pid) in crew.active_pids() {
        all_spawned_pids.insert(pid);
    }
    assert_eq!(all_spawned_pids.len(), 1);

    // 3. Mount headless `IsorWorkspace` wired directly to `StudioCrewBackend`.
    let initial_snapshot = session.snapshot();
    let crew_arc = Arc::new(crew.clone());
    let (view, vcx): (Entity<IsorWorkspace>, &mut VisualTestContext) =
        cx.add_window_view(|window, cx| {
            IsorWorkspace::from_arc(Arc::clone(&crew_arc), initial_snapshot, window, cx)
        });
    vcx.simulate_resize(size(px(1600.0), px(9000.0)));
    vcx.run_until_parked();

    assert!(vcx.debug_bounds(CREW_HARNESS_SELECTOR).is_some());
    assert!(vcx.debug_bounds(CREW_STREAM_FEED_SELECTOR).is_some());
    assert!(!view.read_with(vcx, |ws, _| ws.has_sticky_ab_bar()));
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.selected_harness()),
        AcpHarnessKind::AgyAcp
    );

    // =========================================================================
    // PHASE A: Full Parallel Crew Cycle (`@producer` -> `@composer + @sound` -> `@mixer`)
    //          + AudioEngine A/B Preview Sync + ActionPill Audition + `AcceptPreview`
    // =========================================================================
    vcx.update(|_, app| {
        view.update(app, |ws, cx| {
            let req = CrewChatRequest::new(
                "Build a full crew 108 BPM synthwave verse [delay_ms=120]",
                None,
            )
            .expect("valid ParallelCrew chat request");
            ws.submit_chat_request(req, cx);
        });
    });

    let view_for_phase_a = view.clone();
    pump_workspace_until(
        vcx,
        Duration::from_secs(15),
        "Parallel Crew turn completion and PreviewB sticky diff bar",
        |vcx| {
            view_for_phase_a.read_with(vcx, |ws, _| {
                ws.active_crew_turn_id().is_none()
                    && ws.has_sticky_ab_bar()
                    && ws.chat_log().iter().any(|entry| {
                        matches!(
                            entry,
                            ChatEntry::CrewTurnSummary {
                                mode: CrewRoutingMode::ParallelCrew,
                                has_pending_preview: true,
                                ..
                            }
                        )
                    })
            })
        },
    );

    let agy_role_pids = crew.active_pids();
    assert_eq!(
        agy_role_pids.len(),
        4,
        "expected @producer, @composer, @sound, and @mixer warm after ParallelCrew wave"
    );
    for (_, pid) in &agy_role_pids {
        all_spawned_pids.insert(*pid);
    }

    // Verify recorded `CrewTurnEvent` stream ordering, parallel `@composer + @sound` overlap, and 4-role completion.
    let turn_events = session.recorded_crew_turn_events();
    let pos_spawn_composer = turn_events
        .iter()
        .position(|ev| {
            matches!(
                ev,
                CrewTurnEvent::RoleSpawned {
                    role: CrewRole::Composer,
                    ..
                }
            )
        })
        .expect("RoleSpawned(Composer)");
    let pos_spawn_sound = turn_events
        .iter()
        .position(|ev| {
            matches!(
                ev,
                CrewTurnEvent::RoleSpawned {
                    role: CrewRole::Sound,
                    ..
                }
            )
        })
        .expect("RoleSpawned(Sound)");
    let pos_done_composer = turn_events
        .iter()
        .position(|ev| {
            matches!(
                ev,
                CrewTurnEvent::RoleCompleted {
                    role: CrewRole::Composer,
                    ..
                }
            )
        })
        .expect("RoleCompleted(Composer)");
    let pos_done_sound = turn_events
        .iter()
        .position(|ev| {
            matches!(
                ev,
                CrewTurnEvent::RoleCompleted {
                    role: CrewRole::Sound,
                    ..
                }
            )
        })
        .expect("RoleCompleted(Sound)");
    assert!(
        pos_spawn_composer < pos_done_sound && pos_spawn_sound < pos_done_composer,
        "expected concurrent @composer and @sound wave overlap (spawns {pos_spawn_composer},{pos_spawn_sound} vs completions {pos_done_composer},{pos_done_sound})"
    );
    assert!(turn_events.iter().any(|ev| matches!(
        ev,
        CrewTurnEvent::TurnRouted {
            mode: CrewRoutingMode::FastPath,
            initial_role: CrewRole::Producer,
            harness: AcpHarnessKind::AgyAcp,
            ..
        }
    )));
    assert!(turn_events.iter().any(|ev| matches!(
        ev,
        CrewTurnEvent::HandoffTriggered {
            from: CrewRole::Producer,
            targets,
            parallel: true,
            hop: 1,
            ..
        } if targets.as_ref() == [CrewRole::Composer, CrewRole::Sound]
    )));
    assert!(turn_events.iter().any(|ev| matches!(
        ev,
        CrewTurnEvent::HandoffTriggered {
            targets,
            hop: 2,
            ..
        } if targets.as_ref() == [CrewRole::Mixer]
    )));
    assert!(turn_events.iter().any(|ev| matches!(
        ev,
        CrewTurnEvent::TurnFinished {
            mode: CrewRoutingMode::ParallelCrew,
            completed_roles,
            has_pending_preview: true,
            ..
        } if completed_roles.as_ref()
            == [
                CrewRole::Producer,
                CrewRole::Composer,
                CrewRole::Sound,
                CrewRole::Mixer
            ]
    )));

    // Verify `IsorWorkspace` Zone 4 chat log hydrated streaming role turns, tool activities, handoffs, and Action Pills.
    let trk_lead = TrackId::new("trk_lead").expect("valid TrackId");
    let trk_bass = TrackId::new("trk_bass").expect("valid TrackId");
    let clip_lead_v1 = ClipId::new("clip_trk_lead_v1").expect("valid ClipId");

    let composer_lead_pill_id = view.read_with(vcx, |ws, _| {
        let mut turn_roles = BTreeSet::new();
        let mut pill_roles = BTreeSet::new();
        let mut lead_clip_pill = None;
        for entry in ws.chat_log() {
            match entry {
                ChatEntry::CrewTurn {
                    role,
                    completed: true,
                    message,
                    tool_activities,
                    ..
                } => {
                    if !message.is_empty() && !tool_activities.is_empty() {
                        turn_roles.insert(*role);
                    }
                }
                ChatEntry::ActionPill(pill) => {
                    pill_roles.insert(pill.role);
                    if pill.role == CrewRole::Composer
                        && pill.target.track_id.as_ref() == Some(&trk_lead)
                        && pill.target.clip_id.as_ref() == Some(&clip_lead_v1)
                    {
                        lead_clip_pill = Some(pill.id);
                    }
                }
                _ => {}
            }
        }
        assert_eq!(
            turn_roles.len(),
            4,
            "expected completed streaming CrewTurn cards with tool activities for all 4 roles"
        );
        assert_eq!(
            pill_roles.len(),
            4,
            "expected ActionPill cards emitted across @producer, @composer, @sound, and @mixer"
        );
        lead_clip_pill.expect("expected @composer ActionPill targeting trk_lead / clip_trk_lead_v1")
    });

    // Verify preview isolation on disk + Sticky Musical Diff Bar & acoustic telemetry.
    assert!(vcx.debug_bounds(STICKY_AB_BAR_SELECTOR).is_some());
    assert!(vcx.debug_bounds(AB_UNDO_LOCK_BADGE_SELECTOR).is_some());
    assert!(vcx.debug_bounds(AB_ACOUSTIC_METRICS_SELECTOR).is_some());

    let staging_dir = preview_staging_dir(&project_dir);
    assert!(staging_dir.join("session.toml").is_file());
    assert!(staging_dir.join("scores/trk_lead.score").is_file());
    assert!(staging_dir.join("scores/trk_bass.score").is_file());
    assert!(staging_dir.join("racks/trk_lead.rack.toml").is_file());
    assert!(staging_dir.join("racks/trk_bass.rack.toml").is_file());
    assert!(staging_dir.join("mixer.toml").is_file());
    assert_eq!(
        collect_committed_isor_files(&project_dir),
        baseline_committed_disk,
        "committed root .isor files MUST remain untouched before AcceptPreview"
    );
    assert_eq!(session.base_state().bpm(), baseline_bpm);
    assert!(session.base_state().tracks().is_empty());

    let preview_snap = view.read_with(vcx, |ws, _| ws.snapshot().clone());
    assert!(preview_snap.has_pending_preview);
    assert_eq!(preview_snap.active_ab_slot, AbSlot::PreviewB);
    assert!(!preview_snap.can_undo);
    assert!(!preview_snap.can_redo);
    assert_eq!(preview_snap.transport.bpm, 108.0);
    assert_eq!(preview_snap.tracks.len(), 2);
    let diff = preview_snap
        .pending_diff
        .as_ref()
        .expect("pending MusicalDiffSummary");
    assert!(diff.integrated_lufs.is_some_and(f32::is_finite));
    assert!(diff.true_peak_dbtp.is_some_and(f32::is_finite));

    // Verify real AudioEngine / RtProcessor A/B preview sync (`PreviewB` audio vs `OriginalA` silence) + ActionPill audition!
    let crossfade_blocks = (CROSSFADE_SAMPLES / (DEFAULT_BUFFER_FRAMES as usize)) + 16;
    vcx.update(|_, app| {
        view.update(app, |ws, cx| {
            ws.dispatch_project_command(ProjectCommand::SetPlaying(true), cx);
        });
    });
    vcx.run_until_parked();

    let (preview_b_peak, preview_b_phase) =
        step_rt_processor_window(&mut rt_processor, crossfade_blocks);
    assert!(
        (preview_b_phase - 1.0).abs() < 1.0e-3,
        "expected RtProcessor crossfade_phase == 1.0 on PreviewB, got {preview_b_phase}"
    );
    assert!(
        preview_b_peak > 1.0e-4,
        "expected synthesized Core Rack audio on PreviewB, got peak {preview_b_peak}"
    );

    // Switch to `A: Original` via sticky diff bar -> baseline 120 BPM, 0 tracks, crossfade -> 0.0, silent output.
    click_selector(vcx, AB_SLOT_A_BTN_SELECTOR);
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.active_ab_slot()),
        AbSlot::OriginalA
    );
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.bpm),
        baseline_bpm
    );
    assert!(view.read_with(vcx, |ws, _| ws.snapshot().tracks.is_empty()));

    let _ = step_rt_processor_window(&mut rt_processor, crossfade_blocks);
    let (slot_a_post_fade_peak, slot_a_phase) = step_rt_processor_window(&mut rt_processor, 8);
    assert!(
        slot_a_phase.abs() < 1.0e-3,
        "expected RtProcessor crossfade_phase == 0.0 on OriginalA, got {slot_a_phase}"
    );
    assert_eq!(
        slot_a_post_fade_peak, 0.0,
        "expected silence on empty OriginalA baseline after crossfade"
    );

    // Click `@composer`'s `ActionPill` card -> auto-switches back to `PreviewB`, selects `trk_lead` + `clip_trk_lead_v1`, sets loop 1..5!
    let lead_pill_sel = action_pill_selector(composer_lead_pill_id);
    click_selector(vcx, &lead_pill_sel);
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.active_ab_slot()),
        AbSlot::PreviewB
    );
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.selected_track_id().cloned()),
        Some(trk_lead.clone())
    );
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.selected_clip_id().cloned()),
        Some(clip_lead_v1.clone())
    );
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.loop_range),
        Some(LoopRange::new(1, 5, true).expect("valid LoopRange 1..5"))
    );

    let (audition_peak, audition_phase) =
        step_rt_processor_window(&mut rt_processor, crossfade_blocks);
    assert!((audition_phase - 1.0).abs() < 1.0e-3);
    assert!(audition_peak > 1.0e-4);

    // Also verify `AB_SLOT_B_BTN_SELECTOR` after toggling `OriginalA -> PreviewB`.
    click_selector(vcx, AB_SLOT_A_BTN_SELECTOR);
    assert_eq!(session.snapshot().active_ab_slot, AbSlot::OriginalA);
    click_selector(vcx, AB_SLOT_B_BTN_SELECTOR);
    assert_eq!(session.snapshot().active_ab_slot, AbSlot::PreviewB);

    vcx.update(|_, app| {
        view.update(app, |ws, cx| {
            ws.dispatch_project_command(ProjectCommand::SetPlaying(false), cx);
        });
    });
    vcx.run_until_parked();

    // Commit via `[Accept]` (`ab-accept-btn`) and verify committed tracks, score clips, Core Rack, Smart Macros, and mixer strip!
    click_selector(vcx, AB_ACCEPT_BTN_SELECTOR);
    assert!(!view.read_with(vcx, |ws, _| ws.has_sticky_ab_bar()));
    assert!(!session.snapshot().has_pending_preview);
    assert_eq!(session.snapshot().active_ab_slot, AbSlot::OriginalA);
    assert!(session.snapshot().can_undo);
    assert!(!staging_dir.exists());

    let reloaded_committed =
        load_isor_folder(&project_dir, DEFAULT_SAMPLE_RATE).expect("reload committed .isor folder");
    assert_eq!(reloaded_committed.bpm(), 108.0);
    assert_eq!(reloaded_committed.scale().root, PitchClass::A);
    assert_eq!(reloaded_committed.scale().mode, ScaleMode::Aeolian);
    assert_eq!(reloaded_committed.tracks().len(), 2);

    let committed_lead = reloaded_committed
        .track(&trk_lead)
        .expect("committed trk_lead on disk");
    assert_eq!(committed_lead.clips.len(), 1);
    assert_eq!(committed_lead.clips[0].id, clip_lead_v1);
    assert_eq!(committed_lead.clips[0].notes.len(), 6);
    assert_eq!(committed_lead.resolved_rack().fx_chain.len(), 2);
    assert!(
        committed_lead
            .resolved_rack()
            .macro_for_slot(1)
            .is_some_and(|m| m.label.as_ref() == "Warmth")
    );
    assert_eq!(committed_lead.gain_db, -4.5);
    assert_eq!(committed_lead.hpf_hz, Some(125.0));

    let committed_bass = reloaded_committed
        .track(&trk_bass)
        .expect("committed trk_bass on disk");
    assert_eq!(committed_bass.clips.len(), 1);
    assert_eq!(committed_bass.clips[0].notes.len(), 4);
    assert_eq!(committed_bass.resolved_rack().fx_chain.len(), 1);
    assert_eq!(committed_bass.gain_db, -4.5);

    // =========================================================================
    // PHASE B: Second Parallel Crew Cycle Ending in `RevertPreview`
    //          (100% Rollback to Pre-Preview `base_state`, Zero Leaked Artifacts)
    // =========================================================================
    let pre_revert_base_state = session.base_state();
    let pre_revert_committed_disk = collect_committed_isor_files(&project_dir);

    vcx.update(|_, app| {
        view.update(app, |ws, cx| {
            let req = CrewChatRequest::new("Arrange a full crew 126 BPM synthwave chorus", None)
                .expect("valid second ParallelCrew chat request");
            ws.submit_chat_request(req, cx);
        });
    });

    let view_for_phase_b = view.clone();
    pump_workspace_until(
        vcx,
        Duration::from_secs(15),
        "Second Parallel Crew preview at 126 BPM",
        |vcx| {
            view_for_phase_b.read_with(vcx, |ws, _| {
                ws.active_crew_turn_id().is_none()
                    && ws.has_sticky_ab_bar()
                    && (ws.snapshot().transport.bpm - 126.0).abs() < f64::EPSILON
            })
        },
    );
    assert!(staging_dir.join("session.toml").is_file());
    assert_eq!(session.base_state().bpm(), 108.0);

    click_selector(vcx, AB_REVERT_BTN_SELECTOR);
    assert!(!view.read_with(vcx, |ws, _| ws.has_sticky_ab_bar()));
    assert!(!session.snapshot().has_pending_preview);
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.bpm),
        108.0
    );
    assert_eq!(
        session.base_state(),
        pre_revert_base_state,
        "RevertPreview MUST preserve pre-preview base_state bit-identically"
    );
    assert!(
        !staging_dir.exists(),
        "RevertPreview MUST clean up all .isor-cache/preview staging files"
    );
    assert_eq!(
        collect_committed_isor_files(&project_dir),
        pre_revert_committed_disk,
        "RevertPreview MUST leave committed root .isor files byte-for-byte untouched"
    );

    // =========================================================================
    // PHASE C: Harness Switch (`AgyAcp` -> `Codex`) + Non-Blocking `QuickChoice`
    //          Selection + Explicit `shutdown()` (`0` Orphan OS Processes / `ESRCH`)
    // =========================================================================
    click_selector(vcx, CREW_HARNESS_SELECTOR);
    assert!(view.read_with(vcx, |ws, _| ws.is_harness_menu_open()));
    assert!(vcx.debug_bounds(CREW_HARNESS_MENU_SELECTOR).is_some());

    click_selector(vcx, crew_harness_option_selector(AcpHarnessKind::Codex));
    assert!(!view.read_with(vcx, |ws, _| ws.is_harness_menu_open()));
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.selected_harness()),
        AcpHarnessKind::Codex
    );
    assert_eq!(session.selected_harness(), AcpHarnessKind::Codex);

    // Every previous `AgyAcp` OS process MUST be terminated (`ESRCH`) upon switching to `Codex`.
    for (role, old_pid) in &agy_role_pids {
        assert!(
            wait_for_pid_esrch_blocking(*old_pid, Duration::from_secs(3)),
            "expected old AgyAcp {role} subprocess pid {old_pid} to be reaped (ESRCH) after harness switch"
        );
    }

    // Submit a turn under `Codex` that triggers an ACP `RequestPermissionRequest` translated into a
    // non-blocking Zone 4 `QuickChoiceCard`.
    vcx.update(|_, app| {
        view.update(app, |ws, cx| {
            let req = CrewChatRequest::new(
                "Please request_permission before locking the late-night groove",
                None,
            )
            .expect("valid QuickChoice permission chat request");
            ws.submit_chat_request(req, cx);
        });
    });

    let qc_lofi_selector = "quick-choice-option-opt_lofi_86";
    let view_for_qc = view.clone();
    pump_workspace_until(
        vcx,
        Duration::from_secs(10),
        "non-blocking QuickChoice chip rendered while Codex turn is active",
        |vcx| {
            view_for_qc.read_with(vcx, |ws, _| ws.active_crew_turn_id().is_some())
                && vcx.debug_bounds(qc_lofi_selector).is_some()
        },
    );

    let active_qc_turn = view
        .read_with(vcx, |ws, _| ws.active_crew_turn_id())
        .expect("Codex permission turn remains active until user clicks QuickChoice chip");

    // Prove Zone 4 chat input remains 100% interactive & non-blocking while QuickChoice is pending.
    click_selector(vcx, CREW_CHAT_INPUT_SELECTOR);
    vcx.simulate_keystrokes("n o t e");
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.chat_draft().to_owned()),
        "note"
    );

    // Click `"Midnight Lo-Fi (86 BPM)"` (`opt_lofi_86`) -> unblocks ACP permission RPC and completes the Codex turn!
    click_selector(vcx, qc_lofi_selector);
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.chat_draft().to_owned()),
        "note",
        "selecting a Quick-Choice chip must not clobber the user's in-progress chat draft"
    );

    let view_for_qc_done = view.clone();
    pump_workspace_until(
        vcx,
        Duration::from_secs(10),
        "Codex turn completion at 86.0 BPM after QuickChoice selection",
        |vcx| {
            view_for_qc_done.read_with(vcx, |ws, _| {
                ws.active_crew_turn_id().is_none()
                    && ws.has_sticky_ab_bar()
                    && (ws.snapshot().transport.bpm - 86.0).abs() < f64::EPSILON
            })
        },
    );

    let qc_replies = session.recorded_quick_choice_replies();
    assert_eq!(qc_replies.len(), 1);
    assert_eq!(qc_replies[0].turn_id, Some(active_qc_turn));
    assert_eq!(qc_replies[0].role, CrewRole::Producer);
    assert_eq!(qc_replies[0].option_id.as_ref(), "opt_lofi_86");
    assert!(session.recorded_crew_turn_events().iter().any(|ev| {
        matches!(
            ev,
            CrewTurnEvent::TurnRouted {
                turn_id,
                harness: AcpHarnessKind::Codex,
                ..
            } if *turn_id == active_qc_turn
        )
    }));

    let codex_pids = crew.active_pids();
    assert!(
        !codex_pids.is_empty(),
        "expected warm Codex @producer subprocess before explicit shutdown"
    );
    for (_, pid) in &codex_pids {
        all_spawned_pids.insert(*pid);
    }

    // Revert the 86 BPM preview cleanly before final shutdown.
    vcx.update(|window, app| {
        view.update(app, |ws, cx| {
            ws.set_chat_draft("", cx);
            ws.focus_workspace(window, cx);
        });
    });
    vcx.run_until_parked();
    click_selector(vcx, AB_REVERT_BTN_SELECTOR);
    assert!(!session.snapshot().has_pending_preview);
    assert_eq!(session.snapshot().transport.bpm, 108.0);

    // Explicit `StudioCrewBackend::shutdown()` MUST reap every active ACP OS process (`ESRCH`) and unlink all MCP sockets.
    tokio_rt
        .block_on(crew.shutdown())
        .expect("clean StudioCrewBackend::shutdown");
    assert!(crew.active_pids().is_empty());

    for pid in &all_spawned_pids {
        assert!(
            wait_for_pid_esrch_blocking(*pid, Duration::from_secs(3)),
            "expected spawned ACP subprocess pid {pid} to be completely reaped (ESRCH) after shutdown"
        );
    }
    for sock in &bound_sockets {
        assert!(
            !sock.exists(),
            "expected MCP socket '{}' to be unlinked on shutdown",
            sock.display()
        );
    }
    assert!(
        !runtime_dir.exists(),
        "expected temporary MCP runtime directory '{}' to be removed on shutdown",
        runtime_dir.display()
    );
}
