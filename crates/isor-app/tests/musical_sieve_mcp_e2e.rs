//! Real-backend end-to-end integration verification for `MusicalContextSieve`, `McpSocketCluster`,
//! stateless `isor-cli` Unix-socket subprocess execution, and headless GPUI `IsorWorkspace` Zone 4
//! Studio Crew Action Pills, Quick-Choice Chips, and Musical Diff A/B transactions.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use gpui::{
    Bounds, Entity, Modifiers, Pixels, Point, TestAppContext, VisualTestContext, point, px, size,
};
use isor_core::{
    BarBeat, ClipId, DEFAULT_PPQ, DEFAULT_SAMPLE_RATE, DeviceId, PitchClass, SamplePos, Scale,
    ScaleMode, SectionId, TimeSignature, TrackId,
};
use isor_engine::{AudioEngine, EngineConfig};
use isor_harness::{
    ALL_CREW_ROLES, MAX_MCP_SOCKET_PATH_BYTES, McpSocketCluster, PreviewFileGuard,
    build_musical_context_sieve, build_musical_context_sieve_from_backend,
};
use isor_protocol::serde_json::{self, Value};
use isor_protocol::{
    AbSlot, AcousticMetricsReport, AnalysisBounceMetricsArgs, AutomationCurveShape,
    AutomationPointSpec, ChordEvent, ChordSetProgressionArgs, CoreFxKind, CoreInstrumentKind,
    CrewRole, EngineBridge, LoopRange, MacroBinding, MacroTargetDevice, MacroTargetRef,
    MasterBusSnapshot, McpMutationResult, McpToolId, MixerSetStripsArgs, MixerStripPatch,
    MixerWriteAutomationArgs, MusicalSieveQuery, ProtocolError, QuickChoiceOption,
    RackConfigureChainArgs, RackFxKind, RackFxSpec, RackInstrumentKind, RackInstrumentSpec,
    RackParamUpdate, RackSetParamsAndMacrosArgs, RealtimeTelemetryReader, ReportQuickChoicesArgs,
    ReportQuickChoicesResult, SIEVE_HEADER_V1, SIEVE_MAX_TOKENS_CAP, ScoreCompileFailureDto,
    ScoreWriteClipArgs, ScoreWriteClipResult, SectionUpsertMapArgs, SectionUpsertSpec,
    SessionSetGlobalsArgs, SieveAcousticAlert, SongSection, TrackKind, TrackManageRosterArgs,
    TrackRosterOp, TrackSnapshot, estimate_sieve_tokens,
};
use isor_session::{
    SessionBackend, SessionState, SessionStore, build_demo_core_rack_session, load_isor_folder,
    preview_staging_dir, save_isor_folder,
};
use isor_workspace::{
    AB_ACCEPT_BTN_SELECTOR, AB_ACOUSTIC_METRICS_SELECTOR, AB_REVERT_BTN_SELECTOR,
    AB_SLOT_A_BTN_SELECTOR, AB_SLOT_B_BTN_SELECTOR, AB_UNDO_LOCK_BADGE_SELECTOR, ChatEntry,
    IsorWorkspace, STICKY_AB_BAR_SELECTOR, action_pill_selector, quick_choice_option_selector,
};
use serde::Serialize;

const EXIT_RUNTIME_ERROR: i32 = 1;
const EXIT_PERMISSION_DENIED: i32 = 3;
const ISOR_CACHE_DIR_NAME: &str = ".isor-cache";

static TEMP_DIR_SEQ: AtomicU64 = AtomicU64::new(1);
static CLI_BIN_PATH: OnceLock<PathBuf> = OnceLock::new();

struct TempIsorProjectDir {
    root: PathBuf,
}

impl TempIsorProjectDir {
    fn new(tag: &str) -> Self {
        let seq = TEMP_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let root = std::env::temp_dir().join(format!("isor_sieve_mcp_e2e_{tag}_{pid}_{seq}"));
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

/// Resolves the `isor-cli` executable living alongside `isor-studio` in the active Cargo target
/// profile directory, compiling `isor-cli` on demand if tests were invoked with `-p isor-app` alone.
fn resolve_isor_cli_bin() -> &'static Path {
    CLI_BIN_PATH
        .get_or_init(|| {
            let studio_bin = PathBuf::from(env!("CARGO_BIN_EXE_isor-studio"));
            let profile_dir = studio_bin
                .parent()
                .expect("CARGO_BIN_EXE_isor-studio has parent profile directory");
            let exe_name = format!("isor-cli{}", std::env::consts::EXE_SUFFIX);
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
                .args(["build", "-p", "isor-cli", "--bin", "isor-cli", "--locked"]);
            if is_release {
                build_cmd.arg("--release");
            }
            if let Some(target_dir) = profile_dir.parent() {
                build_cmd.env("CARGO_TARGET_DIR", target_dir);
            }
            let status = build_cmd
                .status()
                .expect("build isor-cli binary for standalone -p isor-app test execution");
            assert!(
                status.success(),
                "cargo build -p isor-cli --bin isor-cli failed with {status}"
            );
            assert!(
                candidate.is_file(),
                "expected built isor-cli binary at '{}'",
                candidate.display()
            );
            candidate
        })
        .as_path()
}

/// Recursively snapshots committed `<name>.isor/` project files on disk while excluding transient
/// `.isor-cache/` preview staging artifacts so tests can prove root project immutability.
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

fn run_isor_cli_raw(socket_path: &Path, role: &str, cli_args: &[&str]) -> Output {
    Command::new(resolve_isor_cli_bin())
        .env("ISOR_SESSION_SOCKET", socket_path)
        .env("ISOR_CREW_ROLE", role)
        .args(cli_args)
        .output()
        .expect("spawn isor-cli subprocess")
}

fn run_isor_cli_call_json<T: Serialize>(
    cluster: &McpSocketCluster,
    role: CrewRole,
    tool: McpToolId,
    args: &T,
) -> Output {
    let serialized = serde_json::to_string(args).expect("serialize MCP tool arguments");
    run_isor_cli_raw(
        cluster.socket_path(role),
        role.as_str(),
        &["--json", "call", tool.as_str(), "--args", &serialized],
    )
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

fn build_populated_32_track_session() -> SessionState {
    let sections = vec![
        SongSection::new(
            SectionId::new("sec_intro").expect("valid SectionId"),
            "Intro",
            1,
            4,
            "#4F6D7A",
        )
        .expect("valid Intro section"),
        SongSection::new(
            SectionId::new("sec_verse").expect("valid SectionId"),
            "Verse 1",
            5,
            8,
            "#56A3A6",
        )
        .expect("valid Verse section"),
        SongSection::new(
            SectionId::new("sec_chorus").expect("valid SectionId"),
            "Chorus 1",
            13,
            8,
            "#DB504A",
        )
        .expect("valid Chorus section"),
        SongSection::new(
            SectionId::new("sec_outro").expect("valid SectionId"),
            "Outro",
            21,
            4,
            "#E3B505",
        )
        .expect("valid Outro section"),
    ];

    let chords = vec![
        ChordEvent::new(BarBeat::new(1, 1, 0), "Fm9").expect("valid ChordEvent"),
        ChordEvent::new(BarBeat::new(5, 1, 0), "Fm9").expect("valid ChordEvent"),
        ChordEvent::new(BarBeat::new(7, 1, 0), "Cm7").expect("valid ChordEvent"),
        ChordEvent::new(BarBeat::new(9, 1, 0), "DbMaj7").expect("valid ChordEvent"),
        ChordEvent::new(BarBeat::new(11, 1, 0), "C7alt").expect("valid ChordEvent"),
        ChordEvent::new(BarBeat::new(13, 1, 0), "Fm9").expect("valid ChordEvent"),
        ChordEvent::new(BarBeat::new(15, 1, 0), "DbMaj7").expect("valid ChordEvent"),
    ];

    let mut tracks = Vec::with_capacity(32);
    for idx in 1..=32_u32 {
        let tid = TrackId::new(format!("trk_{idx:02}")).expect("valid TrackId");
        let kind = if idx == 32 {
            TrackKind::Bus
        } else if idx % 6 == 0 {
            TrackKind::Audio
        } else {
            TrackKind::Midi
        };
        let mut trk = TrackSnapshot::new(tid, format!("Studio Layer {idx:02}"), kind)
            .expect("valid TrackSnapshot");
        trk.gain_db = -3.5;
        trk.pan = if idx % 2 == 0 { 0.18 } else { -0.18 };
        trk.hpf_hz = Some(90.0);
        tracks.push(Arc::new(trk));
    }

    SessionState::build_validated(
        "Thirty-Two Track Sieve Benchmark",
        92.0,
        TimeSignature::default(),
        DEFAULT_PPQ,
        DEFAULT_SAMPLE_RATE,
        Scale::new(PitchClass::F, ScaleMode::Aeolian, true),
        MasterBusSnapshot::default(),
        sections,
        chords,
        tracks,
    )
    .expect("build populated 32-track SessionState")
}

#[test]
fn musical_context_sieve_32_tracks_runs_under_5ms_and_within_400_tokens_on_real_backend() {
    let state = build_populated_32_track_session();
    let backend = SessionBackend::from_store(SessionStore::new(state));
    let snapshot = backend.snapshot();

    let focus_range = LoopRange::new(5, 13, true).expect("valid focus LoopRange");
    let low_end_alert = SieveAcousticAlert::new(
        "low_end_masking",
        Some((45, 145)),
        vec![
            TrackId::new("trk_01").expect("valid TrackId"),
            TrackId::new("trk_02").expect("valid TrackId"),
        ],
        Some((5, 9)),
        "suggest HPF @ 135Hz on trk_02",
    )
    .expect("valid SieveAcousticAlert");
    let query = MusicalSieveQuery::new(
        Some(focus_range),
        vec![TrackId::new("trk_04").expect("valid TrackId")],
        vec![low_end_alert],
        SIEVE_MAX_TOKENS_CAP,
    )
    .expect("valid MusicalSieveQuery");

    // Warm-up pass and structural contract assertions.
    let warm = build_musical_context_sieve(&snapshot, &query).expect("warm sieve pass");
    assert!(warm.markdown.starts_with(SIEVE_HEADER_V1));
    assert!(
        warm.estimated_tokens <= SIEVE_MAX_TOKENS_CAP,
        "sieve estimated_tokens={} exceeded {SIEVE_MAX_TOKENS_CAP}",
        warm.estimated_tokens
    );
    assert_eq!(warm.estimated_tokens, estimate_sieve_tokens(&warm.markdown));
    assert_eq!(warm.included_track_count + warm.truncated_track_count, 32);
    assert!(warm.truncated_track_count > 0);
    assert!(warm.markdown.contains("[SESSION]"));
    assert!(warm.markdown.contains("[FOCUS]"));
    assert!(warm.markdown.contains("[SECTIONS]"));
    assert!(warm.markdown.contains("[TRACKS]"));
    assert!(warm.markdown.contains("[ACOUSTIC_ALERTS]"));
    assert!(warm.markdown.contains("trk_04"));

    let from_backend =
        build_musical_context_sieve_from_backend(&backend, &query).expect("backend sieve pass");
    assert_eq!(warm, from_backend);

    // Measure warm execution latency across 25 passes on the 32-track session (`< 5ms` budget).
    let mut samples_us = Vec::with_capacity(25);
    for _ in 0..25 {
        let started = Instant::now();
        let sieve =
            build_musical_context_sieve_from_backend(&backend, &query).expect("timed sieve pass");
        let elapsed_us = started.elapsed().as_micros();
        assert!(sieve.estimated_tokens <= SIEVE_MAX_TOKENS_CAP);
        samples_us.push(elapsed_us);
    }
    samples_us.sort_unstable();
    let median_us = samples_us[samples_us.len() / 2];
    assert!(
        median_us < 5_000,
        "32-track MusicalContextSieve median latency {median_us}us exceeded 5000us (< 5ms) budget"
    );
}

#[gpui::test]
fn real_isor_folder_mcp_cli_crew_chain_action_pills_ab_diff_accept_undo_revert_and_socket_cleanup_e2e(
    cx: &mut TestAppContext,
) {
    let temp = TempIsorProjectDir::new("crew_full_stack");
    let project_dir = temp.project_path("midnight_crew_e2e.isor");

    // 1. Save a real `<name>.isor/` project folder on disk and capture baseline committed file bytes.
    let demo_state =
        build_demo_core_rack_session(DEFAULT_SAMPLE_RATE).expect("build starter Core Rack session");
    let baseline_bpm = demo_state.bpm();
    let baseline_track_count = demo_state.tracks().len();
    save_isor_folder(&project_dir, &demo_state).expect("save baseline .isor project folder");
    let baseline_committed_disk = collect_committed_isor_files(&project_dir);
    assert!(baseline_committed_disk.contains_key("session.toml"));
    assert!(baseline_committed_disk.contains_key("mixer.toml"));

    // 2. Boot headless AudioEngine + real SessionBackend opened against `project_dir` + headless IsorWorkspace.
    let engine = Arc::new(
        AudioEngine::start(EngineConfig::headless(DEFAULT_SAMPLE_RATE))
            .expect("start headless AudioEngine"),
    );
    let backend = Arc::new(
        SessionBackend::open_with_engine_bridge(
            &project_dir,
            Arc::clone(&engine) as Arc<dyn EngineBridge>,
        )
        .expect("open real .isor folder in SessionBackend"),
    );
    let initial_snapshot = backend.snapshot();
    let initial_revision = initial_snapshot.revision_id;

    let (view, vcx): (Entity<IsorWorkspace>, &mut VisualTestContext) =
        cx.add_window_view(|window, cx| {
            IsorWorkspace::from_arc(Arc::clone(&backend), initial_snapshot, window, cx)
        });
    vcx.simulate_resize(size(px(1440.0), px(1600.0)));
    vcx.run_until_parked();

    assert!(!view.read_with(vcx, |ws, _| ws.has_sticky_ab_bar()));
    assert!(vcx.debug_bounds(STICKY_AB_BAR_SELECTOR).is_none());

    // 3. Boot `McpSocketCluster` on a dedicated background Tokio runtime and verify socket path bounds & role tool lists.
    let tokio_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("start background Tokio runtime for McpSocketCluster");
    let cluster = tokio_rt
        .block_on(McpSocketCluster::bind_temp(Arc::clone(&backend)))
        .expect("bind 4-role McpSocketCluster");

    let cluster_runtime_dir = cluster.runtime_dir().to_path_buf();
    let bound_socket_paths: Vec<PathBuf> = ALL_CREW_ROLES
        .iter()
        .map(|role| {
            let p = cluster.socket_path(*role).to_path_buf();
            assert!(p.exists(), "expected live Unix socket at '{}'", p.display());
            assert!(
                p.as_os_str().as_encoded_bytes().len() <= MAX_MCP_SOCKET_PATH_BYTES,
                "socket path '{}' exceeded {MAX_MCP_SOCKET_PATH_BYTES} bytes",
                p.display()
            );
            p
        })
        .collect();

    let expected_role_tool_counts = [
        (CrewRole::Producer, 7_usize),
        (CrewRole::Composer, 6_usize),
        (CrewRole::Sound, 7_usize),
        (CrewRole::Mixer, 7_usize),
    ];
    for (role, expected_count) in expected_role_tool_counts {
        let list_out = run_isor_cli_raw(
            cluster.socket_path(role),
            role.as_str(),
            &["--json", "list-tools"],
        );
        assert!(
            list_out.status.success(),
            "isor-cli list-tools failed for {role}: {}",
            String::from_utf8_lossy(&list_out.stderr)
        );
        let payload: Value =
            serde_json::from_slice(&list_out.stdout).expect("parse list-tools JSON");
        let tools_arr = payload
            .as_array()
            .expect("list-tools --json outputs a root JSON array of tools");
        assert_eq!(
            tools_arr.len(),
            expected_count,
            "unexpected visible tool count for {role}"
        );
        for tool_val in tools_arr {
            let name = tool_val["name"]
                .as_str()
                .expect("tool entry includes wire `name`");
            let id = McpToolId::from_wire_name(name).expect("known McpToolId wire name");
            assert!(
                id.is_allowed_for(role),
                "tool '{name}' must not be exposed to {role}"
            );
        }
    }

    // 4. Security Gate: `@composer` is immediately denied `@sound` tools (`rack.configure_chain`),
    //    `@mixer` tools (`mixer.set_strips`), cross-socket spoofing, and direct `mixer.toml` writes
    //    with ZERO state or disk mutation.
    let trk_keys = TrackId::new("trk_keys").expect("valid TrackId");
    let illegal_rack_args = serde_json::to_string(
        &RackConfigureChainArgs::new(
            trk_keys.clone(),
            RackInstrumentSpec::core(CoreInstrumentKind::Poly),
            Vec::new(),
        )
        .expect("valid RackConfigureChainArgs"),
    )
    .expect("serialize RackConfigureChainArgs");

    let composer_denied_sound = run_isor_cli_raw(
        cluster.socket_path(CrewRole::Composer),
        CrewRole::Composer.as_str(),
        &[
            "--json",
            "call",
            McpToolId::RackConfigureChain.as_str(),
            "--args",
            &illegal_rack_args,
        ],
    );
    assert!(!composer_denied_sound.status.success());
    assert_eq!(
        composer_denied_sound.status.code(),
        Some(EXIT_PERMISSION_DENIED)
    );
    let denied_sound_json: Value =
        serde_json::from_slice(&composer_denied_sound.stdout).expect("parse permission error JSON");
    assert_eq!(
        denied_sound_json["error"]["data"]["code"],
        serde_json::json!("PERMISSION_DENIED")
    );

    let illegal_mixer_args = serde_json::to_string(
        &MixerSetStripsArgs::new(vec![
            MixerStripPatch::new(trk_keys.clone(), Some(3.0), None, None, None, None, false)
                .expect("valid MixerStripPatch"),
        ])
        .expect("valid MixerSetStripsArgs"),
    )
    .expect("serialize MixerSetStripsArgs");

    let composer_denied_mixer = run_isor_cli_raw(
        cluster.socket_path(CrewRole::Composer),
        CrewRole::Composer.as_str(),
        &[
            "--json",
            "call",
            McpToolId::MixerSetStrips.as_str(),
            "--args",
            &illegal_mixer_args,
        ],
    );
    assert!(!composer_denied_mixer.status.success());
    assert_eq!(
        composer_denied_mixer.status.code(),
        Some(EXIT_PERMISSION_DENIED)
    );

    let cross_socket_spoof = run_isor_cli_raw(
        cluster.socket_path(CrewRole::Sound),
        CrewRole::Composer.as_str(),
        &[
            "--json",
            "call",
            McpToolId::RackConfigureChain.as_str(),
            "--args",
            &illegal_rack_args,
        ],
    );
    assert!(!cross_socket_spoof.status.success());
    assert_eq!(
        cross_socket_spoof.status.code(),
        Some(EXIT_PERMISSION_DENIED)
    );

    let composer_guard = PreviewFileGuard::for_project(CrewRole::Composer, &project_dir);
    assert!(matches!(
        composer_guard.stage_bytes("mixer.toml", b"[master]\ngain_db = 6.0\n"),
        Err(isor_harness::HarnessError::Protocol(
            ProtocolError::PermissionDenied {
                role: CrewRole::Composer,
                ..
            }
        ))
    ));

    assert_eq!(backend.snapshot().revision_id, initial_revision);
    assert!(!backend.snapshot().has_pending_preview);
    assert!(backend.recorded_action_pills().is_empty());
    assert!(!preview_staging_dir(&project_dir).exists());
    assert_eq!(
        collect_committed_isor_files(&project_dir),
        baseline_committed_disk
    );

    // 5. Sequential 4-Role Preview Chain over real `isor-cli` subprocesses (`@producer` -> `@composer` -> `@sound` -> `@mixer`).
    let trk_arp = TrackId::new("trk_arp").expect("valid TrackId");
    let clip_arp_chorus = ClipId::new("clip_arp_chorus").expect("valid ClipId");

    // 5a. `@producer`: update BPM, upsert Chorus section (bars 5..9), set chord progression, and create `trk_arp`.
    let set_globals_out = run_isor_cli_call_json(
        &cluster,
        CrewRole::Producer,
        McpToolId::SessionSetGlobals,
        &SessionSetGlobalsArgs::new(
            Some(96.0),
            Some("4/4".to_owned()),
            Some("F".to_owned()),
            Some(ScaleMode::Aeolian),
            Some(true),
        )
        .expect("valid SessionSetGlobalsArgs"),
    );
    assert!(
        set_globals_out.status.success(),
        "@producer session.set_globals failed: {}",
        String::from_utf8_lossy(&set_globals_out.stderr)
    );
    let globals_res: McpMutationResult =
        serde_json::from_slice(&set_globals_out.stdout).expect("parse session.set_globals result");
    assert_eq!(globals_res.role, CrewRole::Producer);
    assert!(globals_res.preview_revision > initial_revision);
    assert_eq!(globals_res.staged_file.as_deref(), Some("session.toml"));

    let upsert_sections_out = run_isor_cli_call_json(
        &cluster,
        CrewRole::Producer,
        McpToolId::SectionUpsertMap,
        &SectionUpsertMapArgs::new(vec![
            SectionUpsertSpec::new(
                SectionId::new("sec_intro").expect("valid SectionId"),
                "Intro",
                1,
                4,
                Some("warm-build".to_owned()),
                Some("#4F6D7A".to_owned()),
            )
            .expect("valid Intro SectionUpsertSpec"),
            SectionUpsertSpec::new(
                SectionId::new("sec_chorus").expect("valid SectionId"),
                "Chorus Lift",
                5,
                4,
                Some("high-shimmer".to_owned()),
                Some("#DB504A".to_owned()),
            )
            .expect("valid Chorus SectionUpsertSpec"),
        ])
        .expect("valid SectionUpsertMapArgs"),
    );
    assert!(upsert_sections_out.status.success());

    let set_chords_out = run_isor_cli_call_json(
        &cluster,
        CrewRole::Producer,
        McpToolId::ChordSetProgression,
        &ChordSetProgressionArgs::new(5, "Fm9:1 | DbMaj7:1 | Bbm7:1 | C7b9:1")
            .expect("valid ChordSetProgressionArgs"),
    );
    assert!(set_chords_out.status.success());

    let manage_roster_out = run_isor_cli_call_json(
        &cluster,
        CrewRole::Producer,
        McpToolId::TrackManageRoster,
        &TrackManageRosterArgs::new(vec![TrackRosterOp::CreateTrack {
            track_id: trk_arp.clone(),
            name: "Glass Arp".to_owned(),
            kind: TrackKind::Midi,
            register_hint: Some("C4..C6".to_owned()),
        }])
        .expect("valid TrackManageRosterArgs"),
    );
    assert!(manage_roster_out.status.success());

    // 5b. `@composer`: verify Scale-Lock violation returns structured repair hint without mutating state,
    //     then write a valid 4-bar `IsorScore` clip (`clip_arp_chorus`, bars 5..9) on `trk_arp`.
    let rev_before_bad_score = backend.snapshot().revision_id;
    let out_of_key_dsl = "@isor-score v1\n[clip \"clip_arp_chorus\" bars=5..9]\nvoicing {\n  5.1 : [F#4] * 4.0 @84\n}\n";
    let bad_score_out = run_isor_cli_call_json(
        &cluster,
        CrewRole::Composer,
        McpToolId::ScoreWriteClip,
        &ScoreWriteClipArgs::new(
            trk_arp.clone(),
            clip_arp_chorus.clone(),
            5,
            4,
            out_of_key_dsl,
        )
        .expect("valid ScoreWriteClipArgs"),
    );
    assert!(!bad_score_out.status.success());
    assert_eq!(bad_score_out.status.code(), Some(EXIT_RUNTIME_ERROR));
    let score_fail: ScoreCompileFailureDto =
        serde_json::from_slice(&bad_score_out.stdout).expect("parse ScoreCompileFailureDto");
    assert_eq!(score_fail.track_id, trk_arp);
    assert_eq!(score_fail.clip_id, clip_arp_chorus);
    assert!(
        score_fail
            .diagnostics
            .iter()
            .any(|diag| diag.suggested_pitch.is_some()),
        "expected Scale-Lock diagnostic with suggested_pitch repair hint"
    );
    assert_eq!(backend.snapshot().revision_id, rev_before_bad_score);

    let valid_arp_dsl = "@isor-score v1\n[clip \"clip_arp_chorus\" bars=5..9]\nvoicing {\n  5.1 : [F4 Ab4 C5 Eb5] * 3.75 @84\n  6.1 : [Db4 F4 Ab4 C5] * 3.75 @80\n  7.1 : [Bb3 Db4 F4 Ab4] * 3.75 @78\n  8.1 : [C4 E4 Bb4 Db5] * 3.75 @82\n}\n";
    let write_clip_out = run_isor_cli_call_json(
        &cluster,
        CrewRole::Composer,
        McpToolId::ScoreWriteClip,
        &ScoreWriteClipArgs::new(
            trk_arp.clone(),
            clip_arp_chorus.clone(),
            5,
            4,
            valid_arp_dsl,
        )
        .expect("valid ScoreWriteClipArgs"),
    );
    assert!(
        write_clip_out.status.success(),
        "@composer score.write_clip failed: {}",
        String::from_utf8_lossy(&write_clip_out.stderr)
    );
    let write_clip_res: ScoreWriteClipResult =
        serde_json::from_slice(&write_clip_out.stdout).expect("parse ScoreWriteClipResult");
    assert_eq!(write_clip_res.compiled_note_count, 16);
    assert_eq!(
        write_clip_res.mutation.staged_file.as_deref(),
        Some("scores/trk_arp.score")
    );
    let composer_pill_id = write_clip_res.mutation.action_pill.id;

    // 5c. `@sound`: configure Core Poly + TapeSaturator + LushReverb rack on `trk_arp`, bind Smart Macro 1,
    //     and report a non-blocking Quick-Choice prompt to Zone 4.
    let fx_sat_id = DeviceId::new("fx_arp_sat").expect("valid DeviceId");
    let fx_verb_id = DeviceId::new("fx_arp_verb").expect("valid DeviceId");
    let rack_cfg_out = run_isor_cli_call_json(
        &cluster,
        CrewRole::Sound,
        McpToolId::RackConfigureChain,
        &RackConfigureChainArgs::new(
            trk_arp.clone(),
            RackInstrumentSpec::new(
                RackInstrumentKind::Core(CoreInstrumentKind::Poly),
                Some(Arc::from("glass-poly-arp")),
                None,
                BTreeMap::new(),
            )
            .expect("valid RackInstrumentSpec"),
            vec![
                RackFxSpec::new(
                    fx_sat_id.clone(),
                    RackFxKind::Core(CoreFxKind::TapeSaturator),
                    true,
                    BTreeMap::new(),
                )
                .expect("valid TapeSaturator RackFxSpec"),
                RackFxSpec::new(
                    fx_verb_id,
                    RackFxKind::Core(CoreFxKind::LushReverb),
                    true,
                    BTreeMap::new(),
                )
                .expect("valid LushReverb RackFxSpec"),
            ],
        )
        .expect("valid RackConfigureChainArgs"),
    );
    assert!(rack_cfg_out.status.success());
    let rack_cfg_res: McpMutationResult =
        serde_json::from_slice(&rack_cfg_out.stdout).expect("parse rack.configure_chain result");
    assert_eq!(
        rack_cfg_res.staged_file.as_deref(),
        Some("racks/trk_arp.rack.toml")
    );

    let rack_macros_out = run_isor_cli_call_json(
        &cluster,
        CrewRole::Sound,
        McpToolId::RackSetParamsAndMacros,
        &RackSetParamsAndMacrosArgs::new(
            trk_arp.clone(),
            vec![
                RackParamUpdate::new(MacroTargetDevice::Fx(fx_sat_id.clone()), "drive", 0.32)
                    .expect("valid RackParamUpdate"),
            ],
            vec![
                MacroBinding::new(
                    1,
                    "Shimmer Drive",
                    0.45,
                    vec![
                        MacroTargetRef::new(MacroTargetDevice::Fx(fx_sat_id), "drive", 0.1, 0.75)
                            .expect("valid MacroTargetRef"),
                    ],
                )
                .expect("valid MacroBinding"),
            ],
        )
        .expect("valid RackSetParamsAndMacrosArgs"),
    );
    assert!(rack_macros_out.status.success());

    let opt_glass = QuickChoiceOption::new(
        "bright_glass",
        "Bright Glass Voicing",
        Some(Arc::from("Airy upper harmonics")),
    )
    .expect("valid QuickChoiceOption");
    let opt_tape = QuickChoiceOption::new(
        "warm_tape",
        "Warm Tape Arp",
        Some(Arc::from("Rolled-off highs")),
    )
    .expect("valid QuickChoiceOption");
    let quick_choice_out = run_isor_cli_call_json(
        &cluster,
        CrewRole::Sound,
        McpToolId::SessionReportQuickChoices,
        &ReportQuickChoicesArgs::new(
            "Select chorus arp character:",
            vec![opt_glass, opt_tape.clone()],
        )
        .expect("valid ReportQuickChoicesArgs"),
    );
    assert!(quick_choice_out.status.success());
    let qc_res: ReportQuickChoicesResult =
        serde_json::from_slice(&quick_choice_out.stdout).expect("parse ReportQuickChoicesResult");
    assert!(qc_res.delivered);

    // 5d. `@mixer`: set `trk_arp` strip (`gain_db = -4.5`, `pan = 0.2`, `hpf_hz = 140.0`), write gain automation,
    //     and run `analysis.bounce_metrics` over bars 5..9 to populate live Musical Diff LUFS/dBTP telemetry.
    let mixer_strips_out = run_isor_cli_call_json(
        &cluster,
        CrewRole::Mixer,
        McpToolId::MixerSetStrips,
        &MixerSetStripsArgs::new(vec![
            MixerStripPatch::new(
                trk_arp.clone(),
                Some(-4.5),
                Some(0.20),
                Some(false),
                Some(false),
                Some(140.0),
                false,
            )
            .expect("valid MixerStripPatch"),
        ])
        .expect("valid MixerSetStripsArgs"),
    );
    assert!(mixer_strips_out.status.success());
    let mixer_strips_res: McpMutationResult =
        serde_json::from_slice(&mixer_strips_out.stdout).expect("parse mixer.set_strips result");
    assert_eq!(mixer_strips_res.staged_file.as_deref(), Some("mixer.toml"));

    let mixer_auto_out = run_isor_cli_call_json(
        &cluster,
        CrewRole::Mixer,
        McpToolId::MixerWriteAutomation,
        &MixerWriteAutomationArgs::new(
            trk_arp.clone(),
            "gain_db",
            vec![
                AutomationPointSpec::new(5, 1, 0, -6.5, AutomationCurveShape::Linear)
                    .expect("valid AutomationPointSpec"),
                AutomationPointSpec::new(8, 1, 0, -3.5, AutomationCurveShape::Smooth)
                    .expect("valid AutomationPointSpec"),
            ],
        )
        .expect("valid MixerWriteAutomationArgs"),
    );
    assert!(mixer_auto_out.status.success());

    let bounce_metrics_out = run_isor_cli_call_json(
        &cluster,
        CrewRole::Mixer,
        McpToolId::AnalysisBounceMetrics,
        &AnalysisBounceMetricsArgs::new(5, 9, true).expect("valid AnalysisBounceMetricsArgs"),
    );
    assert!(
        bounce_metrics_out.status.success(),
        "@mixer analysis.bounce_metrics failed: {}",
        String::from_utf8_lossy(&bounce_metrics_out.stderr)
    );
    let bounce_report: AcousticMetricsReport =
        serde_json::from_slice(&bounce_metrics_out.stdout).expect("parse AcousticMetricsReport");
    assert!(bounce_report.integrated_lufs.is_finite());
    assert!(bounce_report.true_peak_dbtp.is_finite());

    // 6. Verify root `<name>.isor/` files on disk AND `OriginalA` (`base_state`) remain 100% untouched
    //    while `.isor-cache/preview/` holds all 4 disjoint role artifacts!
    let staging_dir = preview_staging_dir(&project_dir);
    assert!(staging_dir.join("session.toml").is_file());
    assert!(staging_dir.join("scores/trk_arp.score").is_file());
    assert!(staging_dir.join("racks/trk_arp.rack.toml").is_file());
    assert!(staging_dir.join("mixer.toml").is_file());
    assert_eq!(
        collect_committed_isor_files(&project_dir),
        baseline_committed_disk,
        "committed root .isor files on disk MUST remain byte-for-byte untouched during preview mutations"
    );
    assert_eq!(backend.base_state().bpm(), baseline_bpm);
    assert_eq!(backend.base_state().tracks().len(), baseline_track_count);
    assert!(backend.base_state().track(&trk_arp).is_none());

    // Drain `BackendEvent`s into headless `IsorWorkspace` and verify Zone 4 UI cards & Sticky Musical Diff Bar.
    vcx.run_until_parked();

    assert!(view.read_with(vcx, |ws, _| ws.has_sticky_ab_bar()));
    assert!(vcx.debug_bounds(STICKY_AB_BAR_SELECTOR).is_some());
    assert!(vcx.debug_bounds(AB_UNDO_LOCK_BADGE_SELECTOR).is_some());
    assert!(vcx.debug_bounds(AB_ACOUSTIC_METRICS_SELECTOR).is_some());
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.bpm),
        96.0
    );
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().tracks.len()),
        baseline_track_count + 1
    );
    assert!(!view.read_with(vcx, |ws, _| ws.snapshot().can_undo));
    assert!(!view.read_with(vcx, |ws, _| ws.snapshot().can_redo));

    // `Cmd+Z` Undo MUST stay locked while preview is pending.
    vcx.simulate_keystrokes("cmd-z");
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.bpm),
        96.0
    );

    // Click Quick-Choice option chip in Zone 4 and verify non-blocking reply is recorded in chat feed.
    let qc_selector = quick_choice_option_selector(&opt_tape);
    click_selector(vcx, &qc_selector);
    assert!(view.read_with(vcx, |ws, _| {
        ws.chat_log().iter().any(|entry| {
            matches!(
                entry,
                ChatEntry::QuickChoice {
                    selected_option_id: Some(selected),
                    ..
                } if selected.as_ref() == "warm_tape"
            )
        })
    }));

    // 7. Toggle `A <-> B` to `OriginalA`, verify baseline view (`88 BPM`, no `trk_arp`), then click
    //    `@composer`'s `ActionPillCard` and verify automatic switch back to `PreviewB`, track/clip selection,
    //    `LoopRange(5..9, true)`, and playhead seek to Bar 5 Beat 1!
    click_selector(vcx, AB_SLOT_A_BTN_SELECTOR);
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.active_ab_slot()),
        AbSlot::OriginalA
    );
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.bpm),
        baseline_bpm
    );
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().tracks.len()),
        baseline_track_count
    );

    let composer_pill_sel = action_pill_selector(composer_pill_id);
    click_selector(vcx, &composer_pill_sel);

    assert_eq!(
        view.read_with(vcx, |ws, _| ws.active_ab_slot()),
        AbSlot::PreviewB
    );
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.selected_track_id().cloned()),
        Some(trk_arp.clone())
    );
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.selected_clip_id().cloned()),
        Some(clip_arp_chorus.clone())
    );
    assert_eq!(
        view.read_with(vcx, |ws, app| {
            ws.piano_roll_state().read(app).selected_clip_id().cloned()
        }),
        Some(clip_arp_chorus.clone())
    );
    let expected_loop = LoopRange::new(5, 9, true).expect("valid LoopRange 5..9");
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.loop_range),
        Some(expected_loop)
    );
    let expected_bar5_sample = view.read_with(vcx, |ws, _| {
        ws.current_tempo_map()
            .bar_beat_to_sample(BarBeat::new(5, 1, 0))
            .unwrap_or(SamplePos::ZERO)
    });
    assert_eq!(
        SamplePos(engine.telemetry_bank().playhead_samples()),
        expected_bar5_sample
    );

    // Toggle A -> B via sticky diff bar buttons to confirm bidirectional slot switching.
    click_selector(vcx, AB_SLOT_A_BTN_SELECTOR);
    assert_eq!(backend.snapshot().active_ab_slot, AbSlot::OriginalA);
    click_selector(vcx, AB_SLOT_B_BTN_SELECTOR);
    assert_eq!(backend.snapshot().active_ab_slot, AbSlot::PreviewB);

    // 8. Click `Accept` (`ab-accept-btn`) -> commits preview as 1 Undo step, flushes `<name>.isor/` on disk,
    //    and removes `.isor-cache/preview/`.
    click_selector(vcx, AB_ACCEPT_BTN_SELECTOR);
    assert!(!view.read_with(vcx, |ws, _| ws.has_sticky_ab_bar()));
    assert!(!backend.snapshot().has_pending_preview);
    assert!(backend.snapshot().can_undo);
    assert!(
        !staging_dir.exists(),
        "AcceptPreview must remove `.isor-cache/preview/` directory"
    );

    let reloaded_after_accept =
        load_isor_folder(&project_dir, DEFAULT_SAMPLE_RATE).expect("reload flushed .isor folder");
    assert_eq!(reloaded_after_accept.bpm(), 96.0);
    let persisted_arp = reloaded_after_accept
        .track(&trk_arp)
        .expect("flushed .isor project contains trk_arp");
    assert_eq!(persisted_arp.clips.len(), 1);
    assert_eq!(persisted_arp.clips[0].id, clip_arp_chorus);
    assert_eq!(persisted_arp.hpf_hz, Some(140.0));
    assert_eq!(persisted_arp.automation_lanes.len(), 1);
    assert_eq!(persisted_arp.resolved_rack().fx_chain.len(), 2);
    let accepted_committed_disk = collect_committed_isor_files(&project_dir);
    assert_ne!(accepted_committed_disk, baseline_committed_disk);

    // Verify 1-step `Cmd+Z` Undo reverts the entire 4-role preview transaction in one step, and `Cmd+Shift+Z` Redo restores it!
    vcx.simulate_keystrokes("cmd-z");
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.bpm),
        baseline_bpm
    );
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().tracks.len()),
        baseline_track_count
    );

    vcx.simulate_keystrokes("cmd-shift-z");
    vcx.run_until_parked();
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.bpm),
        96.0
    );
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().tracks.len()),
        baseline_track_count + 1
    );

    // 9. Second preview cycle via `isor-cli` followed by `Revert` (`ab-revert-btn`) -> discards preview,
    //    removes `.isor-cache/preview/`, and preserves committed root `<name>.isor/` files untouched!
    let second_preview_out = run_isor_cli_call_json(
        &cluster,
        CrewRole::Producer,
        McpToolId::SessionSetGlobals,
        &SessionSetGlobalsArgs::new(Some(132.0), None, None, None, None)
            .expect("valid SessionSetGlobalsArgs"),
    );
    assert!(second_preview_out.status.success());
    vcx.run_until_parked();

    assert!(view.read_with(vcx, |ws, _| ws.has_sticky_ab_bar()));
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.bpm),
        132.0
    );
    assert!(staging_dir.join("session.toml").is_file());

    click_selector(vcx, AB_REVERT_BTN_SELECTOR);
    assert!(!view.read_with(vcx, |ws, _| ws.has_sticky_ab_bar()));
    assert!(!backend.snapshot().has_pending_preview);
    assert_eq!(
        view.read_with(vcx, |ws, _| ws.snapshot().transport.bpm),
        96.0
    );
    assert!(
        !staging_dir.exists(),
        "RevertPreview must remove `.isor-cache/preview/` directory"
    );
    assert_eq!(
        collect_committed_isor_files(&project_dir),
        accepted_committed_disk,
        "RevertPreview must leave committed root .isor files byte-for-byte unchanged"
    );

    // 10. Clean `McpSocketCluster::shutdown().await` closes all transports and unlinks every `.sock` file.
    tokio_rt
        .block_on(cluster.shutdown())
        .expect("clean McpSocketCluster::shutdown");
    for sock_path in &bound_socket_paths {
        assert!(
            !sock_path.exists(),
            "expected socket '{}' to be unlinked on shutdown",
            sock_path.display()
        );
    }
    assert!(
        !cluster_runtime_dir.exists(),
        "expected temporary MCP runtime directory '{}' to be removed on shutdown",
        cluster_runtime_dir.display()
    );
}
