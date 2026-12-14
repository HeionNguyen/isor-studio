//! Real-backend end-to-end integration tests for the Local Semantic Sample Catalog (`SQLite WAL + FTS5`),
//! `@sound` MCP Unix Domain Socket tool isolation, headless GPUI `IsorWorkspace` Sample Browser + `IsorDrum`
//! 16-pad assignment, `<name>.isor/` persistence parity, `OfflineBounce` (`assert_no_alloc`), and
//! zero-orphan `StudioCrewBackend` lifecycle cleanup.
//!
//! Runs 100% headlessly (`force_headless: true` + `TestAppContext` / `VisualTestContext`, zero audio hardware
//! or OS desktop window dependencies).

#[cfg(debug_assertions)]
#[global_allocator]
static A: assert_no_alloc::AllocDisabler = assert_no_alloc::AllocDisabler;

use std::collections::BTreeSet;
use std::f64::consts::PI;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use gpui::{
    Bounds, Entity, Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels,
    Point, TestAppContext, VisualTestContext, px, size,
};
use isor_catalog::{SampleCatalogDb, SampleIndexer, SampleRecord, sanitize_fts5_query};
use isor_core::{
    ClipId, DEFAULT_PPQ, DEFAULT_SAMPLE_RATE, NoteId, Pitch, PitchClass, Scale, ScaleMode, Tick,
    TimeSignature, TrackId,
};
use isor_engine::{AudioEngine, AuditionCommand, OfflineBounce};
use isor_harness::{
    ALL_CREW_ROLES, MAX_MCP_SOCKET_PATH_BYTES, McpCatalogStore, McpSocketCluster,
    ProcessGroupGuard, StudioCrewBackend, StudioCrewConfig,
};
use isor_mixer_ui::{
    DRUM_PAD_GRID_SELECTOR, drum_pad_cell_selector, drum_pad_clear_selector, drum_pad_display_label,
};
use isor_protocol::serde_json::{self, Value};
use isor_protocol::{
    AbSlot, AcpHarnessConfig, AcpHarnessKind, CatalogSearchSamplesArgs, CatalogSearchSamplesResult,
    CompiledMidiClip, CompiledMidiNote, CoreInstrumentKind, CoreRackSpec, CrewRole,
    DEFAULT_DRUM_PAD_LABELS, DRUM_PAD_COUNT, EngineBridge, GridResolution, HumanizeSpec, JobId,
    MasterBusSnapshot, McpToolId, RackInstrumentSpec, SampleCatalogQuery, SampleCategory,
    ScoreClipMode, SpectralBrightness, TrackKind, TrackSnapshot,
};
use isor_session::{SessionBackend, SessionState, load_isor_folder, save_isor_folder};
use isor_workspace::{
    DEFAULT_WORKSPACE_WINDOW_HEIGHT_PX, DEFAULT_WORKSPACE_WINDOW_WIDTH_PX, InspectorTab,
    IsorWorkspace, SAMPLE_BROWSER_ADD_FOLDER_BTN_SELECTOR, SAMPLE_BROWSER_ROOT_SELECTOR,
    SAMPLE_BROWSER_STOP_AUDITION_BTN_SELECTOR, TOP_SAMPLES_BTN_SELECTOR, ToggleSampleBrowser,
    register_workspace_keybindings, sample_browser_audition_btn_selector,
    sample_browser_drag_handle_selector, sample_browser_result_row_selector,
};
use serde::Serialize;

const EXIT_PERMISSION_DENIED: i32 = 3;

#[cfg(unix)]
const POSIX_ESRCH: i32 = 3;

#[cfg(unix)]
unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

static TEMP_DIR_SEQ: AtomicU64 = AtomicU64::new(1);
static ISOR_CLI_BIN: OnceLock<PathBuf> = OnceLock::new();
static MOCK_ACP_AGENT_BIN: OnceLock<PathBuf> = OnceLock::new();

struct TempE2eDir {
    root: PathBuf,
}

impl TempE2eDir {
    fn new(tag: &str) -> Self {
        let seq = TEMP_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let root = std::env::temp_dir().join(format!("isor_sample_catalog_e2e_{tag}_{pid}_{seq}"));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("create temporary E2E directory");
        Self { root }
    }

    fn child(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }
}

impl Drop for TempE2eDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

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
            .expect("build workspace helper binary for standalone -p isor-app execution");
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

fn resolve_isor_cli_bin() -> &'static Path {
    resolve_workspace_bin(&ISOR_CLI_BIN, "isor-cli", "isor-cli")
}

fn resolve_mock_acp_agent_bin() -> &'static Path {
    resolve_workspace_bin(&MOCK_ACP_AGENT_BIN, "isor-harness", "mock-acp-agent")
}

fn run_isor_cli_raw(socket_path: &Path, role_env: &str, cli_args: &[&str]) -> Output {
    Command::new(resolve_isor_cli_bin())
        .env("ISOR_SESSION_SOCKET", socket_path)
        .env("ISOR_CREW_ROLE", role_env)
        .args(cli_args)
        .output()
        .expect("spawn isor-cli subprocess")
}

fn run_isor_cli_call_json<T: Serialize>(
    socket_path: &Path,
    role_env: &str,
    tool: McpToolId,
    args: &T,
) -> Output {
    let serialized = serde_json::to_string(args).expect("serialize MCP tool arguments");
    run_isor_cli_raw(
        socket_path,
        role_env,
        &["--json", "call", tool.as_str(), "--args", &serialized],
    )
}

#[cfg(unix)]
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

#[cfg(unix)]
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

fn write_stereo_wav_pcm16(path: &Path, sample_rate: u32, left: &[f32], right: &[f32]) {
    assert_eq!(left.len(), right.len());
    let num_frames = left.len();
    let num_channels: u16 = 2;
    let bits_per_sample: u16 = 16;
    let block_align = num_channels * (bits_per_sample / 8);
    let byte_rate = sample_rate * u32::from(block_align);
    let data_bytes = (num_frames * usize::from(block_align)) as u32;
    let riff_size = 36 + data_bytes;

    let mut out = Vec::with_capacity((44 + data_bytes) as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16_u32.to_le_bytes());
    out.extend_from_slice(&1_u16.to_le_bytes());
    out.extend_from_slice(&num_channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits_per_sample.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());

    for (&l, &r) in left.iter().zip(right.iter()) {
        let li = (l.clamp(-1.0, 1.0) * 32_767.0).round() as i16;
        let ri = (r.clamp(-1.0, 1.0) * 32_767.0).round() as i16;
        out.extend_from_slice(&li.to_le_bytes());
        out.extend_from_slice(&ri.to_le_bytes());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create wav parent directory");
    }
    fs::write(path, out).expect("write synthetic stereo WAV");
}

fn synth_deep_kick(sr: u32) -> (Vec<f32>, Vec<f32>) {
    let frames = (sr as usize * 35) / 100;
    let mut left = Vec::with_capacity(frames);
    let mut phase = 0.0_f64;
    for i in 0..frames {
        let t = (i as f64) / f64::from(sr);
        let freq = 52.0 + 130.0 * (-t / 0.025).exp();
        phase += 2.0 * PI * freq / f64::from(sr);
        let env = (-t / 0.055).exp();
        left.push((phase.sin() * env * 0.92) as f32);
    }
    let right = left.clone();
    (left, right)
}

fn synth_bright_hihat(sr: u32) -> (Vec<f32>, Vec<f32>) {
    let frames = (sr as usize * 14) / 100;
    let mut left = Vec::with_capacity(frames);
    let mut state: u64 = 0x5EED_CAFE_BABE_1234;
    let mut prev_x = 0.0_f64;
    let mut prev_y = 0.0_f64;
    for i in 0..frames {
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        let raw =
            ((state.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 40) as f64 / 16_777_216.0) * 2.0 - 1.0;
        let hp = 0.85 * (prev_y + raw - prev_x);
        prev_x = raw;
        prev_y = hp;
        let t = (i as f64) / f64::from(sr);
        let env = (-t / 0.030).exp();
        left.push((hp * env * 0.72).clamp(-1.0, 1.0) as f32);
    }
    let right = left.clone();
    (left, right)
}

fn synth_pitched_tone(sr: u32, freq_hz: f64, duration_ms: u32) -> (Vec<f32>, Vec<f32>) {
    let frames = ((u64::from(sr) * u64::from(duration_ms)) / 1000) as usize;
    let mut left = Vec::with_capacity(frames);
    for i in 0..frames {
        let t = (i as f64) / f64::from(sr);
        let attack = (t / 0.008).min(1.0);
        let release = ((f64::from(duration_ms) / 1000.0 - t) / 0.025).clamp(0.0, 1.0);
        let env = attack * release;
        let sig =
            (2.0 * PI * freq_hz * t).sin() * 0.75 + (2.0 * PI * freq_hz * 2.0 * t).sin() * 0.2;
        left.push((sig * env * 0.75).clamp(-1.0, 1.0) as f32);
    }
    let right = left.clone();
    (left, right)
}

fn synth_rhythmic_loop(sr: u32, bpm: f64, duration_secs: f64) -> (Vec<f32>, Vec<f32>) {
    let frames = (f64::from(sr) * duration_secs).round() as usize;
    let beat_period = 60.0 / bpm;
    let mut left = vec![0.0_f32; frames];

    let mut beat_t = 0.0_f64;
    while beat_t < duration_secs {
        let start_frame = (beat_t * f64::from(sr)).round() as usize;
        let hit_len = (sr as usize) / 8;
        for j in 0..hit_len {
            let idx = start_frame + j;
            if idx >= frames {
                break;
            }
            let local_t = (j as f64) / f64::from(sr);
            let env = (-local_t / 0.028).exp();
            let sig = (2.0 * PI * 90.0 * local_t).sin() * env * 0.85;
            left[idx] = (left[idx] + sig as f32).clamp(-1.0, 1.0);
        }
        beat_t += beat_period;
    }
    let right = left.clone();
    (left, right)
}

/// Generates a distinctive bright harmonic signature wave (`880 Hz` + `1320 Hz` sustained pulse)
/// so assigning it to `IsorDrum` pad `0` produces unmistakably different PCM from the default
/// synthesized low-frequency kick drum during `OfflineBounce`.
fn synth_distinct_custom_pad_tone(sr: u32) -> (Vec<f32>, Vec<f32>) {
    let frames = (sr as usize * 30) / 100; // 300ms
    let mut left = Vec::with_capacity(frames);
    for i in 0..frames {
        let t = (i as f64) / f64::from(sr);
        let env = (-t / 0.14).exp();
        let sig =
            ((2.0 * PI * 880.0 * t).sin() * 0.65 + (2.0 * PI * 1_320.0 * t).sin() * 0.25) * env;
        left.push(sig.clamp(-1.0, 1.0) as f32);
    }
    let right = left.clone();
    (left, right)
}

fn center_of(bounds: Bounds<Pixels>) -> Point<Pixels> {
    bounds.center()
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

fn simulate_drag_drop(
    vcx: &mut VisualTestContext,
    source_selector: &'static str,
    target_selector: &'static str,
) {
    let source_bounds = vcx
        .debug_bounds(source_selector)
        .unwrap_or_else(|| panic!("expected drag source selector `{source_selector}`"));
    let target_bounds = vcx
        .debug_bounds(target_selector)
        .unwrap_or_else(|| panic!("expected drop target selector `{target_selector}`"));
    let from = center_of(source_bounds);
    let to = center_of(target_bounds);

    vcx.simulate_event(MouseDownEvent {
        position: from,
        button: MouseButton::Left,
        modifiers: Modifiers::none(),
        click_count: 1,
        first_mouse: false,
    });
    vcx.simulate_event(MouseMoveEvent {
        position: to,
        pressed_button: Some(MouseButton::Left),
        modifiers: Modifiers::none(),
    });
    vcx.simulate_event(MouseUpEvent {
        position: to,
        button: MouseButton::Left,
        modifiers: Modifiers::none(),
        click_count: 1,
    });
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
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn build_drum_pad_e2e_session(sample_rate: u32) -> SessionState {
    let drum_track_id = TrackId::new("trk_drums").expect("valid TrackId");
    let clip_id = ClipId::new("clip_drum_hits").expect("valid ClipId");

    // Beat 1 (tick 0): MIDI 36 (Pad 0 / Kick); Beat 2 (tick 480): MIDI 38 (Pad 2 / Snare).
    let notes = vec![
        CompiledMidiNote::new_authored(
            NoteId::new(1),
            Pitch::from_midi(36).expect("MIDI 36"),
            Tick::new(0),
            u64::from(DEFAULT_PPQ),
            116,
        )
        .expect("pad 0 note"),
        CompiledMidiNote::new_authored(
            NoteId::new(2),
            Pitch::from_midi(38).expect("MIDI 38"),
            Tick::new(u64::from(DEFAULT_PPQ)),
            u64::from(DEFAULT_PPQ),
            110,
        )
        .expect("pad 2 note"),
    ];
    let clip = Arc::new(
        CompiledMidiClip::new(
            clip_id,
            "Drum Pad Pattern",
            1,
            2,
            None,
            ScoreClipMode::Grid,
            GridResolution::Sixteenth,
            None,
            DEFAULT_PPQ,
            HumanizeSpec::default(),
            notes,
        )
        .expect("valid drum clip"),
    );

    let mut drum_track =
        TrackSnapshot::new(drum_track_id, "Studio Drums", TrackKind::Midi).expect("drum track");
    drum_track.register_hint = Some(Arc::from("percussion"));
    drum_track.rack = Some(Arc::new(
        CoreRackSpec::new(
            RackInstrumentSpec::core(CoreInstrumentKind::Drum),
            Vec::new(),
            Vec::new(),
        )
        .expect("valid IsorDrum CoreRackSpec"),
    ));
    drum_track.clips = Arc::from([clip]);

    SessionState::build_validated(
        "Semantic Sample Catalog E2E",
        120.0,
        TimeSignature::default(),
        DEFAULT_PPQ,
        sample_rate,
        Scale::new(PitchClass::C, ScaleMode::Ionian, true),
        MasterBusSnapshot::default(),
        Vec::new(),
        Vec::new(),
        vec![Arc::new(drum_track)],
    )
    .expect("build drum pad E2E SessionState")
}

// =============================================================================
// E2E Test 1: Synthetic WAVs -> SampleIndexer -> SQLite WAL + FTS5 + 10k < 5ms
// =============================================================================

#[test]
fn synthetic_wav_indexer_sqlite_wal_fts5_and_10k_top8_under_5ms_e2e() {
    let tmp = TempE2eDir::new("indexer_10k");
    let samples_dir = tmp.child("samples");
    fs::create_dir_all(&samples_dir).expect("create samples folder");

    let sr = 44_100_u32;
    let kick_wav = samples_dir.join("01_sample_alpha.wav");
    let hihat_wav = samples_dir.join("02_sample_beta.wav");
    let bass_wav = samples_dir.join("03_sample_gamma.wav");
    let loop_wav = samples_dir.join("04_sample_delta.wav");

    let (kl, kr) = synth_deep_kick(sr);
    write_stereo_wav_pcm16(&kick_wav, sr, &kl, &kr);
    let (hl, hr) = synth_bright_hihat(sr);
    write_stereo_wav_pcm16(&hihat_wav, sr, &hl, &hr);
    let (bl, br) = synth_pitched_tone(sr, 55.0, 800); // A1 = MIDI 33
    write_stereo_wav_pcm16(&bass_wav, sr, &bl, &br);
    let (ll, lr) = synth_rhythmic_loop(sr, 120.0, 4.0);
    write_stereo_wav_pcm16(&loop_wav, sr, &ll, &lr);

    let db_path = tmp.child("catalog.db");
    let mut db = SampleCatalogDb::open(&db_path).expect("open file-backed WAL catalog");
    let conn = db.connection();

    // Verify SQLite WAL + NORMAL + foreign_keys PRAGMAs.
    let journal_mode: String = conn
        .pragma_query_value(None, "journal_mode", |r| r.get(0))
        .expect("query journal_mode");
    assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
    let synchronous: i64 = conn
        .pragma_query_value(None, "synchronous", |r| r.get(0))
        .expect("query synchronous");
    assert_eq!(synchronous, 1);
    let foreign_keys: i64 = conn
        .pragma_query_value(None, "foreign_keys", |r| r.get(0))
        .expect("query foreign_keys");
    assert_eq!(foreign_keys, 1);

    // Register folder and index synthetic WAVs via multi-threaded SampleIndexer.
    let folder = db.add_folder(&samples_dir).expect("add sample folder");
    let indexer = SampleIndexer::new()
        .with_worker_threads(2)
        .with_batch_size(2);
    let cancel = AtomicBool::new(false);
    let mut progress_count = 0_usize;
    let report = indexer
        .scan_catalog(&mut db, Some(JobId::new(1)), &cancel, |_| {
            progress_count += 1;
        })
        .expect("index synthetic WAVs");

    assert!(!report.cancelled);
    assert_eq!(report.newly_indexed, 4);
    assert_eq!(report.error_count, 0);
    assert!(progress_count >= 2);
    assert_eq!(db.sample_count().expect("sample count"), 4);

    // Verify extracted acoustics & auto-classification from generic filenames.
    let all = db
        .search(&SampleCatalogQuery::new("", None, None, None, 16).expect("query all"))
        .expect("search all indexed WAVs");
    assert_eq!(all.matches.len(), 4);

    let find = |name: &str| {
        all.matches
            .iter()
            .find(|m| m.name == name)
            .unwrap_or_else(|| panic!("missing indexed sample '{name}'"))
    };

    let kick = find("01_sample_alpha");
    assert_eq!(kick.parsed_category(), SampleCategory::Kick);
    assert_eq!(kick.spectral_brightness(), Some(SpectralBrightness::Dark));
    assert!(kick.crest_factor_db.expect("kick crest") >= 6.5);
    assert!(kick.integrated_lufs.expect("kick lufs").is_finite());
    assert_eq!(kick.sha256.as_deref().map(str::len), Some(64));

    let hihat = find("02_sample_beta");
    assert_eq!(hihat.parsed_category(), SampleCategory::HiHat);
    assert_eq!(
        hihat.spectral_brightness(),
        Some(SpectralBrightness::Bright)
    );
    assert!(hihat.root_midi_note.is_none());

    let bass = find("03_sample_gamma");
    assert_eq!(bass.parsed_category(), SampleCategory::Bass);
    assert_eq!(bass.root_midi_note, Some(33));
    assert_eq!(bass.key.as_deref(), Some("A"));

    let drum_loop = find("04_sample_delta");
    assert_eq!(drum_loop.parsed_category(), SampleCategory::Loop);
    let bpm = drum_loop.bpm.expect("detected loop BPM");
    assert!(
        (bpm - 120.0).abs() <= 2.5,
        "expected ~120 BPM on rhythmic loop, got {bpm}"
    );

    // Verify FTS5 edge-case sanitization never errors.
    for raw in ["lo-fi", "808.kick", "\"unterminated", "*", ""] {
        let _ = sanitize_fts5_query(raw);
        let q = SampleCatalogQuery::new(raw, None, None, None, 8).expect("valid query");
        let _ = db.search(&q).expect("sanitized FTS5 search succeeds");
    }

    // Incremental re-scan skips all 4 unchanged files.
    let rescan = indexer
        .scan_catalog(&mut db, Some(JobId::new(2)), &cancel, |_| {})
        .expect("incremental rescan");
    assert_eq!(rescan.newly_indexed, 0);
    assert_eq!(rescan.skipped_unchanged, 4);

    // Mandatory 10,000-record SQLite WAL + FTS5 Top-8 < 5ms benchmark gate.
    let categories = [
        SampleCategory::Kick,
        SampleCategory::Snare,
        SampleCategory::HiHat,
        SampleCategory::Clap,
        SampleCategory::Bass,
        SampleCategory::Keys,
        SampleCategory::Loop,
        SampleCategory::Fx,
    ];
    let keys = [
        "C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B",
    ];
    let dummy_sha = "c".repeat(64);
    let mut bulk = Vec::with_capacity(10_000);

    for i in 0..10_000_usize {
        let is_target = i % 1_000 == 250; // 10 high-relevance targets across 10k rows
        let (name, category, bpm_opt, root_midi, key_name, tags) = if is_target {
            (
                format!("velvet_dusty_lofi_kick_{i:05}"),
                SampleCategory::Kick,
                Some(120.0 + ((i / 1_000) % 3) as f64),
                Some(33_u8),
                Some("A".to_owned()),
                vec![
                    "kick".to_owned(),
                    "velvet".to_owned(),
                    "dusty".to_owned(),
                    "lofi".to_owned(),
                    "punchy".to_owned(),
                ],
            )
        } else {
            let cat = categories[i % categories.len()];
            let key_idx = i % keys.len();
            (
                format!("library_{}_{i:05}", cat.as_str()),
                cat,
                Some(82.0 + (i % 78) as f64),
                Some((36 + key_idx) as u8),
                Some(keys[key_idx].to_owned()),
                vec![
                    cat.as_str().to_owned(),
                    "library".to_owned(),
                    "clean".to_owned(),
                ],
            )
        };

        bulk.push(SampleRecord {
            sample_id: format!("e2e_10k_{i:05}"),
            folder_id: folder.folder_id.clone(),
            path: format!("/samples/e2e_10k/{name}.wav"),
            name,
            sha256: dummy_sha.clone(),
            file_size: 4_096 + (i as u64),
            mtime_ms: 1_700_000_000_000 + (i as i64),
            duration_ms: 360,
            sample_rate: 48_000,
            bpm: bpm_opt,
            root_midi_note: root_midi,
            key_name,
            integrated_lufs: Some(-11.8),
            spectral_centroid_hz: Some(390.0),
            crest_factor_db: Some(12.2),
            category,
            tags,
        });
    }

    db.upsert_samples(&bulk)
        .expect("bulk insert 10,000 synthetic records");
    assert_eq!(db.sample_count().expect("10k+4 count"), 10_004);

    let top8_query = SampleCatalogQuery::new(
        "velvet dusty lofi kick",
        Some(SampleCategory::Kick),
        Some(120.0),
        Some("Am".to_owned()),
        8,
    )
    .expect("valid top-8 query");

    // Warm SQLite WAL page cache once, then measure the strict < 5ms Top-8 FTS5 gate.
    let _warmup = db.search(&top8_query).expect("warmup FTS5 search");
    let started = Instant::now();
    let response = db.search(&top8_query).expect("10k Top-8 FTS5 search");
    let elapsed = started.elapsed();

    assert_eq!(response.matches.len(), 8);
    for m in &response.matches {
        assert!(m.name.contains("velvet_dusty_lofi_kick"));
        assert_eq!(m.parsed_category(), SampleCategory::Kick);
    }
    assert_eq!(
        response.matches[0].bpm,
        Some(120.0),
        "exact 120 BPM target should rank #1"
    );
    assert!(
        elapsed < Duration::from_millis(5),
        "10,000-row Top-8 FTS5 query took {elapsed:?}, exceeding 5ms budget"
    );

    db.close().expect("clean WAL checkpoint and close");
}

// =============================================================================
// E2E Test 2: Real UDS McpSocketCluster @sound `catalog.search_samples` + Role Denial
// =============================================================================

#[test]
fn real_uds_mcp_socket_cluster_sound_search_and_role_isolation_e2e() {
    let tmp = TempE2eDir::new("uds_mcp_sound");
    let sample_dir = tmp.child("sound_samples");
    fs::create_dir_all(&sample_dir).expect("create sample_dir");

    let kick_wav = sample_dir.join("dusty_lofi_kick_88_bpm_Fm.wav");
    let hat_wav = sample_dir.join("bright_vinyl_hat_120_bpm.wav");
    // 87.31 Hz = F2 (MIDI 41)
    let (kl, kr) = synth_pitched_tone(48_000, 87.31, 280);
    write_stereo_wav_pcm16(&kick_wav, 48_000, &kl, &kr);
    let (hl, hr) = synth_bright_hihat(48_000);
    write_stereo_wav_pcm16(&hat_wav, 48_000, &hl, &hr);

    let db_path = tmp.child("mcp_catalog.db");
    let db = SampleCatalogDb::open(&db_path).expect("open SQLite WAL catalog");
    let shared_db = Arc::new(Mutex::new(db));
    let catalog_store = Arc::new(McpCatalogStore::with_catalog_db(Arc::clone(&shared_db)));

    let backend = Arc::new(SessionBackend::new(SessionState::default()));
    let tokio_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("create Tokio runtime");

    let cluster = tokio_rt
        .block_on(McpSocketCluster::bind_temp_with_catalog(
            Arc::clone(&backend),
            catalog_store,
        ))
        .expect("bind 4-role McpSocketCluster with live SQLite catalog");

    let runtime_dir = cluster.runtime_dir().to_path_buf();
    let sock_paths: Vec<PathBuf> = ALL_CREW_ROLES
        .iter()
        .map(|role| {
            let p = cluster.socket_path(*role).to_path_buf();
            assert!(p.exists(), "expected live Unix socket at '{}'", p.display());
            assert!(
                p.as_os_str().as_encoded_bytes().len() <= MAX_MCP_SOCKET_PATH_BYTES,
                "socket path '{}' exceeds {MAX_MCP_SOCKET_PATH_BYTES} bytes",
                p.display()
            );
            p
        })
        .collect();

    // 1. Before indexing user samples, `@sound` cleanly falls back to built-in samples over UDS.
    let fallback_args =
        CatalogSearchSamplesArgs::new("kick", None, Some(88.0), None, 8).expect("valid args");
    let fallback_out = run_isor_cli_call_json(
        cluster.socket_path(CrewRole::Sound),
        CrewRole::Sound.as_str(),
        McpToolId::CatalogSearchSamples,
        &fallback_args,
    );
    assert!(
        fallback_out.status.success(),
        "@sound fallback search failed: {}",
        String::from_utf8_lossy(&fallback_out.stderr)
    );
    let fallback_res: CatalogSearchSamplesResult =
        serde_json::from_slice(&fallback_out.stdout).expect("parse fallback JSON result");
    assert!(
        fallback_res
            .matches
            .iter()
            .any(|m| m.sample_id == "smp_kick_boombap_01"),
        "expected built-in studio fallback before user indexing, got {fallback_res:?}"
    );

    // 2. Index the temp sample folder into the shared SQLite WAL + FTS5 catalog.
    {
        let mut db_guard = shared_db.lock().expect("lock shared catalog db");
        db_guard
            .add_folder(&sample_dir)
            .expect("register temp sample folder");
        let cancel = AtomicBool::new(false);
        let report = SampleIndexer::new()
            .with_worker_threads(2)
            .scan_catalog(&mut db_guard, None, &cancel, |_| {})
            .expect("scan temp sample folder");
        assert_eq!(report.newly_indexed, 2);
        assert!(!report.cancelled);
    }

    // 3. `@sound` calling `catalog.search_samples` over its real Unix Domain Socket now returns
    //    the freshly indexed SQLite FTS5 sample with full acoustic metadata.
    let fts_args = CatalogSearchSamplesArgs::new(
        "dusty lofi kick",
        Some("kick".to_owned()),
        Some(88.0),
        Some("F".to_owned()),
        8,
    )
    .expect("valid FTS5 args");
    let sound_out = run_isor_cli_call_json(
        cluster.socket_path(CrewRole::Sound),
        CrewRole::Sound.as_str(),
        McpToolId::CatalogSearchSamples,
        &fts_args,
    );
    assert!(
        sound_out.status.success(),
        "@sound FTS5 search failed: {}",
        String::from_utf8_lossy(&sound_out.stderr)
    );
    let fts_res: CatalogSearchSamplesResult =
        serde_json::from_slice(&sound_out.stdout).expect("parse SQLite FTS5 MCP result");
    assert_eq!(
        fts_res.matches.len(),
        1,
        "expected 1 freshly indexed FTS5 kick match, got {fts_res:?}"
    );
    let top = &fts_res.matches[0];
    assert!(top.path.ends_with("dusty_lofi_kick_88_bpm_Fm.wav"));
    assert_eq!(top.category.as_deref(), Some("kick"));
    assert_eq!(top.bpm, Some(88.0));
    assert_eq!(top.key.as_deref(), Some("F"));
    assert_eq!(top.root_midi_note, Some(41));
    assert_eq!(top.sample_rate, Some(48_000));
    assert!(top.duration_ms.is_some_and(|ms| ms >= 200));
    assert_eq!(top.sha256.as_deref().map(str::len), Some(64));
    assert!(top.integrated_lufs.is_some_and(f32::is_finite));
    assert!(
        top.spectral_centroid_hz
            .is_some_and(|hz| hz.is_finite() && hz > 0.0)
    );
    assert!(
        top.crest_factor_db
            .is_some_and(|db| db.is_finite() && db >= 0.0)
    );
    assert!(!top.tags.is_empty());

    // 4. Verify `@sound` advertises `catalog.search_samples`, while `@producer`, `@composer`, and
    //    `@mixer` sockets hide it AND deny calls (even when caller spoofs `ISOR_CREW_ROLE=sound`).
    let sound_list = run_isor_cli_raw(
        cluster.socket_path(CrewRole::Sound),
        CrewRole::Sound.as_str(),
        &["--json", "list-tools"],
    );
    assert!(sound_list.status.success());
    let sound_tools: Value = serde_json::from_slice(&sound_list.stdout).expect("parse tool list");
    assert!(
        sound_tools
            .as_array()
            .expect("array")
            .iter()
            .any(|t| t["name"] == McpToolId::CatalogSearchSamples.as_str()),
        "@sound socket must advertise catalog.search_samples"
    );

    for denied_role in [CrewRole::Producer, CrewRole::Composer, CrewRole::Mixer] {
        let list_out = run_isor_cli_raw(
            cluster.socket_path(denied_role),
            denied_role.as_str(),
            &["--json", "list-tools"],
        );
        assert!(list_out.status.success());
        let tools_val: Value = serde_json::from_slice(&list_out.stdout).expect("parse tool list");
        assert!(
            !tools_val
                .as_array()
                .expect("array")
                .iter()
                .any(|t| t["name"] == McpToolId::CatalogSearchSamples.as_str()),
            "{denied_role} socket must NOT advertise catalog.search_samples"
        );

        // 4a. Direct call using the socket's own role -> rejected by server-side authoritative_role.
        let denied_own = run_isor_cli_call_json(
            cluster.socket_path(denied_role),
            denied_role.as_str(),
            McpToolId::CatalogSearchSamples,
            &fts_args,
        );
        assert!(!denied_own.status.success());
        assert_eq!(
            denied_own.status.code(),
            Some(EXIT_PERMISSION_DENIED),
            "{denied_role} socket must deny catalog.search_samples with exit code 3"
        );
        let denied_own_json: Value =
            serde_json::from_slice(&denied_own.stdout).expect("parse permission error JSON");
        assert_eq!(
            denied_own_json["error"]["data"]["code"],
            serde_json::json!("PERMISSION_DENIED")
        );

        // 4b. Direct call with spoofed `ISOR_CREW_ROLE=sound` on non-sound socket -> MUST deny!
        let denied_spoof = run_isor_cli_call_json(
            cluster.socket_path(denied_role),
            CrewRole::Sound.as_str(),
            McpToolId::CatalogSearchSamples,
            &fts_args,
        );
        assert!(!denied_spoof.status.success());
        assert_eq!(
            denied_spoof.status.code(),
            Some(EXIT_PERMISSION_DENIED),
            "{denied_role} socket with spoofed ISOR_CREW_ROLE=sound must deny with exit code 3"
        );
        let denied_spoof_json: Value =
            serde_json::from_slice(&denied_spoof.stdout).expect("parse spoof denial JSON");
        assert!(
            denied_spoof_json["error"]["data"]["code"] == serde_json::json!("PERMISSION_DENIED")
                || denied_spoof_json["error"]["code"] == serde_json::json!("PERMISSION_DENIED"),
            "expected PERMISSION_DENIED error payload for spoofed role on {denied_role}, got {denied_spoof_json}"
        );
    }

    // 5. Clean cluster shutdown unlinks all 4 sockets and removes temporary runtime_dir.
    tokio_rt
        .block_on(cluster.shutdown())
        .expect("clean McpSocketCluster shutdown");
    for sock in &sock_paths {
        assert!(
            !sock.exists(),
            "socket '{}' should be unlinked",
            sock.display()
        );
    }
    assert!(!runtime_dir.exists(), "runtime_dir should be removed");
}

// =============================================================================
// E2E Test 3: Full-Stack #[gpui::test] IsorWorkspace + Real StudioCrewBackend
//             + Drum Pad Drag/Assign + .isor/ Round-Trip + OfflineBounce
//             assert_no_alloc + 0 Orphan Threads/Processes
// =============================================================================

#[gpui::test]
fn full_stack_gpui_workspace_real_crew_backend_drum_pad_roundtrip_no_alloc_and_zero_orphans_e2e(
    cx: &mut TestAppContext,
) {
    let tmp = TempE2eDir::new("full_stack_gpui");
    let project_dir = tmp.child("CatalogE2eSession.isor");
    let sample_dir = tmp.child("user_samples");
    let catalog_db_path = tmp.child("workspace_catalog.db");
    fs::create_dir_all(&sample_dir).expect("create sample_dir");

    let sr = DEFAULT_SAMPLE_RATE;

    // Generate two distinct synthetic WAVs in temp folder.
    let custom_kick_path = sample_dir.join("custom_sub_kick_120bpm_C.wav");
    let (cl, cr) = synth_distinct_custom_pad_tone(sr);
    write_stereo_wav_pcm16(&custom_kick_path, sr, &cl, &cr);

    let hihat_path = sample_dir.join("bright_crisp_hihat_120bpm.wav");
    let (hl, hr) = synth_bright_hihat(sr);
    write_stereo_wav_pcm16(&hihat_path, sr, &hl, &hr);

    // 1. Create baseline drum session on disk and capture baseline OfflineBounce (default kit).
    let initial_state = build_drum_pad_e2e_session(sr);
    save_isor_folder(&project_dir, &initial_state).expect("save baseline .isor/ project");

    let engine = AudioEngine::start_headless(sr).expect("start headless AudioEngine");
    let engine_bridge: Arc<dyn EngineBridge> = Arc::new(engine);
    let session = Arc::new(
        SessionBackend::open_with_engine_bridge(&project_dir, Arc::clone(&engine_bridge))
            .expect("open baseline SessionBackend with AudioEngine bridge"),
    );

    let mut baseline_play_snapshot = session.snapshot();
    baseline_play_snapshot.transport.is_playing = true;
    // Render 1.0 second (2 beats at 120 BPM = 48,000 frames) of default IsorDrum kit.
    let total_bounce_frames = sr as usize;
    let baseline_pcm =
        OfflineBounce::render_snapshot_stereo(&baseline_play_snapshot, sr, total_bounce_frames)
            .expect("render baseline default IsorDrum bounce");

    // 2. Boot real StudioCrewBackend on a background Tokio runtime with live SQLite catalog + mock ACP.
    let tokio_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("start Tokio runtime");

    let harness_cfg = AcpHarnessConfig::for_kind(AcpHarnessKind::AgyAcp)
        .with_command_override(resolve_mock_acp_agent_bin().to_path_buf(), Vec::new())
        .expect("configure mock-acp-agent");
    let crew = tokio_rt
        .block_on(StudioCrewBackend::boot(
            Arc::clone(&session),
            StudioCrewConfig::new(harness_cfg)
                .with_mcp_bridge_exe(resolve_isor_cli_bin())
                .with_catalog_db_path(&catalog_db_path),
        ))
        .expect("boot real StudioCrewBackend");

    // Pre-warm `@producer` so we have real live ACP subprocess PIDs to verify 0 orphans on shutdown.
    let warmed = tokio_rt
        .block_on(crew.warm_producer())
        .expect("warm @producer subprocess");
    assert!(warmed, "expected @producer subprocess to warm");
    let active_pids = crew.active_pids();
    assert!(!active_pids.is_empty(), "expected active ACP PIDs");
    let crew_sock_paths: Vec<PathBuf> = ALL_CREW_ROLES
        .iter()
        .map(|r| crew.socket_path(*r).to_path_buf())
        .collect();
    let crew_runtime_dir = crew.runtime_dir().to_path_buf();

    // 3. Mount real headless GPUI `IsorWorkspace` connected directly to `StudioCrewBackend`.
    cx.update(register_workspace_keybindings);
    let initial_snapshot = session.snapshot();
    let crew_arc = Arc::new(crew.clone());
    let (view, vcx): (Entity<IsorWorkspace>, &mut VisualTestContext) =
        cx.add_window_view(move |window, cx| {
            IsorWorkspace::from_arc(crew_arc, initial_snapshot, window, cx)
        });
    vcx.simulate_resize(size(
        px(DEFAULT_WORKSPACE_WINDOW_WIDTH_PX),
        px(DEFAULT_WORKSPACE_WINDOW_HEIGHT_PX),
    ));
    vcx.run_until_parked();

    assert_eq!(
        view.read_with(vcx, |ws, _| ws.active_inspector_tab()),
        InspectorTab::MacroRackAndDevices
    );
    assert!(vcx.debug_bounds(TOP_SAMPLES_BTN_SELECTOR).is_some());
    assert!(vcx.debug_bounds(DRUM_PAD_GRID_SELECTOR).is_some());
    for pad in 0..DRUM_PAD_COUNT {
        assert!(
            vcx.debug_bounds(drum_pad_cell_selector(pad).expect("pad sel"))
                .is_some(),
            "expected Zone 3 drum pad {pad} selector painted"
        );
    }

    // 4. Open Sample Browser -> add temp sample folder -> wait for background SQLite WAL+FTS5 scan.
    vcx.dispatch_action(ToggleSampleBrowser);
    vcx.run_until_parked();
    assert!(view.read_with(vcx, |ws, _| ws.is_sample_browser_open()));
    assert!(vcx.debug_bounds(SAMPLE_BROWSER_ROOT_SELECTOR).is_some());

    view.update(vcx, |ws, cx| {
        ws.set_sample_folder_draft(sample_dir.to_string_lossy().to_string(), cx);
    });
    vcx.run_until_parked();
    click_selector(vcx, SAMPLE_BROWSER_ADD_FOLDER_BTN_SELECTOR);

    pump_workspace_until(
        vcx,
        Duration::from_secs(10),
        "background SampleIndexer scan of 2 synthetic WAVs",
        |vcx| {
            view.read_with(vcx, |ws, _| {
                let st = ws.sample_browser_state();
                !st.catalog.status.is_scanning
                    && st.catalog.status.indexed_samples == 2
                    && st.catalog.folders.len() == 1
            })
        },
    );

    // 5. Real-time FTS5 search in Sample Browser for `"custom_sub_kick"`.
    view.update(vcx, |ws, cx| {
        ws.set_sample_search_query("custom_sub_kick", cx);
    });
    pump_workspace_until(
        vcx,
        Duration::from_secs(5),
        "FTS5 SampleSearchResults for custom_sub_kick",
        |vcx| {
            view.read_with(vcx, |ws, _| {
                let res = &ws.sample_browser_state().results;
                res.len() == 1 && res[0].name.contains("custom_sub_kick")
            })
        },
    );
    assert!(
        vcx.debug_bounds(sample_browser_result_row_selector(0).expect("row 0"))
            .is_some()
    );
    let matched_sample = view.read_with(vcx, |ws, _| ws.sample_browser_state().results[0].clone());
    assert!(
        matched_sample
            .path
            .ends_with("custom_sub_kick_120bpm_C.wav")
    );
    assert_eq!(matched_sample.sha256.as_deref().map(str::len), Some(64));

    // 6. Quick audition sample & stop via Sample Browser UI controls (real EngineBridge + SessionBackend).
    click_selector(
        vcx,
        sample_browser_audition_btn_selector(0).expect("audition btn 0"),
    );
    pump_workspace_until(
        vcx,
        Duration::from_secs(5),
        "SampleAuditionStateChanged(playing)",
        |vcx| view.read_with(vcx, |ws, _| ws.sample_browser_state().audition.is_playing),
    );
    assert!(session.sample_audition_state().is_playing);

    click_selector(vcx, SAMPLE_BROWSER_STOP_AUDITION_BTN_SELECTOR);
    pump_workspace_until(
        vcx,
        Duration::from_secs(5),
        "SampleAuditionStateChanged(stopped)",
        |vcx| view.read_with(vcx, |ws, _| !ws.sample_browser_state().audition.is_playing),
    );
    assert!(!session.sample_audition_state().is_playing);

    // 7. Drag-and-drop search result row 0 onto Zone 3 `IsorDrum` Pad 0 (`C2`), plus quick-assign
    //    onto Pad 1 and clear Pad 1 cleanly.
    simulate_drag_drop(
        vcx,
        sample_browser_drag_handle_selector(0).expect("drag handle 0"),
        drum_pad_cell_selector(0).expect("drum pad 0"),
    );
    pump_workspace_until(
        vcx,
        Duration::from_secs(5),
        "SetDrumPadSample persisted on pad 0 in IsorWorkspace snapshot",
        |vcx| {
            view.read_with(vcx, |ws, _| {
                ws.snapshot().tracks[0]
                    .resolved_rack()
                    .instrument
                    .drum_pad_samples
                    .contains_key(&0)
            })
        },
    );
    assert!(
        vcx.debug_bounds(drum_pad_clear_selector(0).expect("pad 0 clear"))
            .is_some(),
        "Zone 3 MacroRackView must mount clear button for assigned pad 0"
    );
    let rack_after_drop = view.read_with(vcx, |ws, _| ws.snapshot().tracks[0].resolved_rack());
    assert_eq!(
        drum_pad_display_label(&rack_after_drop, 0),
        matched_sample.name
    );

    // Quick-assign onto Pad 1 and verify ClearDrumPadSample reverts Pad 1 cleanly.
    assert!(view.update(vcx, |ws, cx| {
        ws.assign_sample_to_drum_pad(&matched_sample, 1, cx)
    }));
    pump_workspace_until(
        vcx,
        Duration::from_secs(5),
        "quick-assign sample on pad 1",
        |vcx| {
            view.read_with(vcx, |ws, _| {
                ws.snapshot().tracks[0]
                    .resolved_rack()
                    .instrument
                    .drum_pad_samples
                    .contains_key(&1)
            })
        },
    );
    click_selector(vcx, drum_pad_clear_selector(1).expect("pad 1 clear"));
    pump_workspace_until(
        vcx,
        Duration::from_secs(5),
        "clear custom sample on pad 1",
        |vcx| {
            view.read_with(vcx, |ws, _| {
                !ws.snapshot().tracks[0]
                    .resolved_rack()
                    .instrument
                    .drum_pad_samples
                    .contains_key(&1)
            })
        },
    );
    let rack_after_clear_p1 = view.read_with(vcx, |ws, _| ws.snapshot().tracks[0].resolved_rack());
    assert_eq!(
        drum_pad_display_label(&rack_after_clear_p1, 1),
        DEFAULT_DRUM_PAD_LABELS[1]
    );

    // 8. Save `<name>.isor/` and reload from disk -> verify 0-drift pad 0 binding parity.
    let state_before_save = session.base_state();
    save_isor_folder(&project_dir, &state_before_save).expect("save updated .isor/ folder");
    let rack_toml_text = fs::read_to_string(project_dir.join("racks/trk_drums.rack.toml"))
        .expect("read persisted racks/trk_drums.rack.toml");
    assert!(
        rack_toml_text.contains("drum_pads"),
        "expected [[instrument.drum_pads]] in persisted rack TOML:\n{rack_toml_text}"
    );

    let reloaded_state = load_isor_folder(&project_dir, sr).expect("reload .isor/ folder");
    let orig_binding = state_before_save.tracks()[0]
        .resolved_rack()
        .instrument
        .drum_pad_samples
        .get(&0)
        .expect("pad 0 binding before save")
        .clone();
    let reloaded_binding = reloaded_state.tracks()[0]
        .resolved_rack()
        .instrument
        .drum_pad_samples
        .get(&0)
        .expect("pad 0 binding after reload")
        .clone();
    assert_eq!(reloaded_binding, orig_binding);
    assert!(
        reloaded_binding
            .sample_path
            .ends_with("custom_sub_kick_120bpm_C.wav")
    );
    assert_eq!(
        reloaded_binding.sample_sha256.as_deref(),
        matched_sample.sha256.as_deref()
    );

    // 9. OfflineBounce wrapped in `assert_no_alloc`:
    //    Prove pad 0 plays the assigned custom sample (distinct from default synth kick,
    //    0 NaN/Inf, 0 RT allocations/deallocations), unassigned pad 2 still matches default kit,
    //    and one-shot audition triggers + retires cleanly with 0 RT drops.
    let reloaded_backend = SessionBackend::new(reloaded_state);
    let mut custom_play_snapshot = reloaded_backend.snapshot();
    custom_play_snapshot.transport.is_playing = true;

    let mut bounce =
        OfflineBounce::from_snapshots(&custom_play_snapshot, None, AbSlot::OriginalA, sr)
            .expect("compile OfflineBounce with reloaded custom drum pad");
    let mut custom_pcm = vec![0.0_f32; total_bounce_frames * 2];

    let audition_l: Arc<[f32]> = Arc::from(vec![0.25_f32; 512]);
    let audition_r: Arc<[f32]> = Arc::from(vec![0.25_f32; 512]);
    let audition_cmd = AuditionCommand::Trigger {
        left: audition_l,
        right: audition_r,
        gain_linear: 0.75,
    };
    let mut audition_block = vec![0.0_f32; 256 * 2];
    let mut audition_fade_block = vec![0.0_f32; 256 * 2];

    let (all_finite_custom, all_finite_audition, retired_auditions) =
        assert_no_alloc::assert_no_alloc(|| {
            // Render full 2-beat drum pattern in 512-frame blocks.
            let chunk_samples = 512 * 2;
            for chunk in custom_pcm.chunks_mut(chunk_samples) {
                bounce.process_interleaved(chunk, 2);
            }
            let finite_custom = custom_pcm.iter().all(|s| s.is_finite());

            // Also verify 1-shot audition trigger + click-free stop retirement with 0 RT drops.
            let _ = bounce.send_audition_command(audition_cmd);
            bounce.process_interleaved(&mut audition_block, 2);
            let _ = bounce.send_audition_command(AuditionCommand::Stop);
            bounce.process_interleaved(&mut audition_fade_block, 2);
            let finite_audition = audition_block.iter().all(|s| s.is_finite())
                && audition_fade_block.iter().all(|s| s.is_finite());

            (
                finite_custom,
                finite_audition,
                bounce.pending_retired_auditions(),
            )
        });

    assert!(
        all_finite_custom,
        "custom drum pad bounce must have 0 NaN/Inf"
    );
    assert!(all_finite_audition, "audition bounce must have 0 NaN/Inf");
    assert!(
        retired_auditions >= 1,
        "stopped audition buffer must retire via lock-free queue (0 RT drops)"
    );
    assert_eq!(bounce.drain_retired_auditions(), retired_auditions);

    // Compare beat 1 (first 0.25s = 12,000 stereo frames = 24,000 samples) where pad 0 hits.
    let beat1_samples = (sr as usize / 4) * 2;
    let custom_beat1_peak = custom_pcm[..beat1_samples]
        .iter()
        .fold(0.0_f32, |acc, s| acc.max(s.abs()));
    let beat1_max_diff = custom_pcm[..beat1_samples]
        .iter()
        .zip(baseline_pcm[..beat1_samples].iter())
        .fold(0.0_f32, |acc, (a, b)| acc.max((a - b).abs()));
    assert!(
        custom_beat1_peak > 0.1,
        "custom pad 0 sample must render audible PCM, got peak={custom_beat1_peak}"
    );
    assert!(
        beat1_max_diff > 0.1,
        "custom pad 0 sample must differ markedly from default studio kick (max_diff={beat1_max_diff})"
    );

    // Beat 2 (frames 24_000..48_000, pad 2 unassigned snare) must remain audible & valid.
    let beat2_start = (sr as usize / 2) * 2;
    let beat2_peak = custom_pcm[beat2_start..]
        .iter()
        .fold(0.0_f32, |acc, s| acc.max(s.abs()));
    assert!(
        beat2_peak > 0.05,
        "unassigned pad 2 snare must continue playing default studio kit (peak={beat2_peak})"
    );

    // 10. Clean shutdown of `StudioCrewBackend` -> verify 0 active scans, 0 orphan ACP processes,
    //     and 0 lingering Unix socket files.
    tokio_rt
        .block_on(crew.shutdown())
        .expect("clean StudioCrewBackend shutdown");
    assert!(!crew.is_catalog_scan_active());

    #[cfg(unix)]
    for (role, pid) in active_pids {
        assert!(
            wait_for_pid_esrch_blocking(pid, Duration::from_secs(5)),
            "ACP subprocess {role} (pid={pid}) survived StudioCrewBackend::shutdown"
        );
    }
    for sock in &crew_sock_paths {
        assert!(
            !sock.exists(),
            "MCP socket '{}' survived StudioCrewBackend::shutdown",
            sock.display()
        );
    }
    assert!(
        !crew_runtime_dir.exists(),
        "MCP runtime_dir '{}' survived StudioCrewBackend::shutdown",
        crew_runtime_dir.display()
    );
}
