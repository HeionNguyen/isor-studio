//! Acceptance and integration tests for `isor-catalog` (SQLite WAL + FTS5, acoustic indexing,
//! sanitization, cooperative cancellation, and 10,000-row `< 5ms` semantic search gate).

use std::f64::consts::PI;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use isor_catalog::{
    CatalogError, SampleCatalogDb, SampleIndexer, SampleRecord, sanitize_fts5_query,
    set_busy_timeout_safe,
};
use isor_protocol::{
    CatalogSearchSamplesArgs, JobId, SampleCatalogQuery, SampleCategory, SpectralBrightness,
};

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("isor_catalog_{prefix}_{pid}_{nanos}"));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self { path: dir }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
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
    out.extend_from_slice(&1_u16.to_le_bytes()); // PCM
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
        std::fs::create_dir_all(parent).expect("create wav parent dir");
    }
    std::fs::write(path, out).expect("write synthetic wav");
}

fn synth_deep_kick(sr: u32) -> (Vec<f32>, Vec<f32>) {
    // 350ms decaying sub kick: low centroid (< 400 Hz) + high crest factor (punchy transient).
    let frames = (sr as usize * 35) / 100;
    let mut left = Vec::with_capacity(frames);
    let mut phase = 0.0_f64;
    for i in 0..frames {
        let t = (i as f64) / f64::from(sr);
        let freq = 52.0 + 130.0 * (-t / 0.025).exp();
        phase += 2.0 * PI * freq / f64::from(sr);
        let env = (-t / 0.055).exp();
        let sample = (phase.sin() * env * 0.92) as f32;
        left.push(sample);
    }
    let right = left.clone();
    (left, right)
}

fn synth_bright_hihat(sr: u32) -> (Vec<f32>, Vec<f32>) {
    // 140ms high-passed deterministic noise: bright centroid (> 5000 Hz) + unpitched.
    let frames = (sr as usize * 14) / 100;
    let mut left = Vec::with_capacity(frames);
    let mut state: u64 = 0x5EED_CAFE_BABE_1234;
    let mut prev_x = 0.0_f64;
    let mut prev_y = 0.0_f64;
    for i in 0..frames {
        // Deterministic xorshift64* white noise
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        let raw =
            ((state.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 40) as f64 / 16_777_216.0) * 2.0 - 1.0;
        // Steep 1-pole high-pass emphasizing > 6 kHz
        let hp = 0.85 * (prev_y + raw - prev_x);
        prev_x = raw;
        prev_y = hp;
        let t = (i as f64) / f64::from(sr);
        let env = (-t / 0.030).exp();
        left.push((hp * env * 0.7).clamp(-1.0, 1.0) as f32);
    }
    let right = left.clone();
    (left, right)
}

fn synth_pitched_tone(
    sr: u32,
    freq_hz: f64,
    duration_ms: u32,
    bright_harmonics: bool,
) -> (Vec<f32>, Vec<f32>) {
    let frames = ((sr as u64 * u64::from(duration_ms)) / 1000) as usize;
    let mut left = Vec::with_capacity(frames);
    for i in 0..frames {
        let t = (i as f64) / f64::from(sr);
        let attack = (t / 0.008).min(1.0);
        let release = ((f64::from(duration_ms) / 1000.0 - t) / 0.025).clamp(0.0, 1.0);
        let env = attack * release;
        let mut s = (2.0 * PI * freq_hz * t).sin() * 0.7;
        if bright_harmonics {
            s += (2.0 * PI * freq_hz * 2.0 * t).sin() * 0.35;
            s += (2.0 * PI * freq_hz * 3.0 * t).sin() * 0.25;
            s += (2.0 * PI * freq_hz * 4.0 * t).sin() * 0.15;
            s += (2.0 * PI * freq_hz * 6.0 * t).sin() * 0.10;
        } else {
            s += (2.0 * PI * freq_hz * 2.0 * t).sin() * 0.20;
        }
        left.push((s * env * 0.65).clamp(-1.0, 1.0) as f32);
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
        let hit_len = (sr as usize) / 8; // 125ms hit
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

#[test]
fn sqlite_wal_pragmas_and_fts5_schema_init() {
    let tmp = TempDirGuard::new("wal_schema");
    let db_path = tmp.path().join("nested").join("catalog.db");

    let db = SampleCatalogDb::open(&db_path).expect("open file-backed WAL catalog");
    let conn = db.connection();

    let journal_mode: String = conn
        .pragma_query_value(None, "journal_mode", |r| r.get(0))
        .expect("query journal_mode");
    assert_eq!(journal_mode.to_ascii_lowercase(), "wal");

    let synchronous: i64 = conn
        .pragma_query_value(None, "synchronous", |r| r.get(0))
        .expect("query synchronous");
    assert_eq!(synchronous, 1, "expected PRAGMA synchronous = NORMAL (1)");

    let foreign_keys: i64 = conn
        .pragma_query_value(None, "foreign_keys", |r| r.get(0))
        .expect("query foreign_keys");
    assert_eq!(foreign_keys, 1, "expected PRAGMA foreign_keys = ON (1)");

    // Verify all required tables exist (including Slice 10 plugin tables and FTS5 virtual table).
    for table in [
        "folders",
        "samples",
        "samples_fts",
        "plugins",
        "plugin_params",
    ] {
        let exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name = ?1",
                rusqlite::params![table],
                |r| r.get(0),
            )
            .expect("query sqlite_master");
        assert_eq!(exists, 1, "expected SQLite object '{table}' to exist");
    }

    // Verify safe busy_timeout overflow guard does not panic.
    let overflow_err = set_busy_timeout_safe(conn, Duration::from_millis((i32::MAX as u64) + 1));
    assert!(matches!(
        overflow_err,
        Err(CatalogError::BusyTimeoutOverflow(_))
    ));

    // Verify folder CRUD & cascade removal.
    let folder = db.add_folder(tmp.path()).expect("add folder");
    assert_eq!(folder.path, tmp.path());
    assert!(folder.enabled);
    assert_eq!(db.list_folders().expect("list folders").len(), 1);
    assert!(db.remove_folder(&folder.folder_id).expect("remove folder"));
    assert!(!db.remove_folder(&folder.folder_id).expect("remove twice"));

    // Clean WAL checkpoint + explicit close.
    db.close().expect("close DB cleanly");

    // In-memory constructor skips file-only WAL assertion cleanly.
    let mem_db = SampleCatalogDb::open_in_memory().expect("open in-memory DB");
    assert!(mem_db.db_path().is_none());
    mem_db.close().expect("close in-memory DB");
}

#[test]
fn indexer_extracts_acoustics_skips_unchanged_and_prunes_deleted() {
    let tmp = TempDirGuard::new("indexer_e2e");
    let samples_dir = tmp.path().join("samples");
    std::fs::create_dir_all(&samples_dir).expect("create samples dir");
    let sr = 44_100_u32;

    // Deliberately use generic filenames for acoustic auto-classification verification!
    let kick_path = samples_dir.join("01_sample_a.wav");
    let hihat_path = samples_dir.join("02_sample_b.wav");
    let bass_path = samples_dir.join("03_sample_c.wav");
    let keys_path = samples_dir.join("04_sample_d.wav");
    let loop_path = samples_dir.join("05_sample_e.wav");

    let (kl, kr) = synth_deep_kick(sr);
    write_stereo_wav_pcm16(&kick_path, sr, &kl, &kr);

    let (hl, hr) = synth_bright_hihat(sr);
    write_stereo_wav_pcm16(&hihat_path, sr, &hl, &hr);

    // A1 = 55.0 Hz -> MIDI 33 ("A"), low centroid -> Bass
    let (bl, br) = synth_pitched_tone(sr, 55.0, 800, false);
    write_stereo_wav_pcm16(&bass_path, sr, &bl, &br);

    // C4 = 261.63 Hz -> MIDI 60 ("C"), rich upper harmonics -> Keys
    let (pl, pr) = synth_pitched_tone(sr, 261.625_565, 800, true);
    write_stereo_wav_pcm16(&keys_path, sr, &pl, &pr);

    // 4.0 second rhythmic 120 BPM pattern -> Loop
    let (ll, lr) = synth_rhythmic_loop(sr, 120.0, 4.0);
    write_stereo_wav_pcm16(&loop_path, sr, &ll, &lr);

    // Also place a non-audio file to verify it is ignored.
    std::fs::write(samples_dir.join("notes.txt"), "ignore me").expect("write txt");

    let db_path = tmp.path().join("catalog.db");
    let mut db = SampleCatalogDb::open(&db_path).expect("open db");
    let folder = db.add_folder(&samples_dir).expect("add folder");

    let indexer = SampleIndexer::new()
        .with_worker_threads(2)
        .with_batch_size(2);
    let cancel = AtomicBool::new(false);
    let mut progress_events = Vec::new();
    let report = indexer
        .scan_catalog(&mut db, Some(JobId::new(1)), &cancel, |st| {
            progress_events.push(st);
        })
        .expect("initial scan");

    assert!(!report.cancelled);
    assert_eq!(report.newly_indexed, 5);
    assert_eq!(report.skipped_unchanged, 0);
    assert_eq!(report.pruned_deleted, 0);
    assert_eq!(report.error_count, 0);
    assert_eq!(db.sample_count().expect("sample count"), 5);
    assert!(progress_events.len() >= 2);
    assert!(!progress_events.last().expect("final progress").is_scanning);

    // Inspect extracted acoustic features & categories for all 5 samples.
    let all = db
        .search(&SampleCatalogQuery::new("", None, None, None, 16).expect("query"))
        .expect("search all");
    assert_eq!(all.matches.len(), 5);

    let by_name = |name: &str| {
        all.matches
            .iter()
            .find(|m| m.name == name)
            .unwrap_or_else(|| panic!("missing sample {name}"))
    };

    let kick = by_name("01_sample_a");
    assert_eq!(kick.parsed_category(), SampleCategory::Kick);
    assert_eq!(kick.spectral_brightness(), Some(SpectralBrightness::Dark));
    assert!(kick.crest_factor_db.expect("kick crest") >= 6.5);
    assert!(kick.integrated_lufs.expect("kick lufs") > -60.0);
    assert_eq!(kick.sha256.as_deref().map(str::len), Some(64));

    let hihat = by_name("02_sample_b");
    assert_eq!(hihat.parsed_category(), SampleCategory::HiHat);
    assert_eq!(
        hihat.spectral_brightness(),
        Some(SpectralBrightness::Bright)
    );
    assert!(hihat.root_midi_note.is_none());

    let bass = by_name("03_sample_c");
    assert_eq!(bass.parsed_category(), SampleCategory::Bass);
    assert_eq!(bass.root_midi_note, Some(33));
    assert_eq!(bass.key.as_deref(), Some("A"));

    let keys = by_name("04_sample_d");
    assert_eq!(keys.parsed_category(), SampleCategory::Keys);
    assert_eq!(keys.root_midi_note, Some(60));
    assert_eq!(keys.key.as_deref(), Some("C"));

    let drum_loop = by_name("05_sample_e");
    assert_eq!(drum_loop.parsed_category(), SampleCategory::Loop);
    let detected_bpm = drum_loop.bpm.expect("detected loop BPM");
    assert!(
        (detected_bpm - 120.0).abs() <= 2.5,
        "expected ~120 BPM, got {detected_bpm}"
    );

    // Folder stats updated.
    let folders = db.list_folders().expect("list folders");
    assert_eq!(folders[0].folder_id, folder.folder_id);
    assert_eq!(folders[0].indexed_count, 5);
    assert!(folders[0].last_scanned_epoch_ms.is_some());

    // Incremental re-scan skips all 5 unchanged files.
    let rescan = indexer
        .scan_catalog(&mut db, Some(JobId::new(2)), &cancel, |_| {})
        .expect("rescan");
    assert_eq!(rescan.newly_indexed, 0);
    assert_eq!(rescan.skipped_unchanged, 5);
    assert_eq!(rescan.pruned_deleted, 0);

    // Delete 1 file and verify pruning removes it from both `samples` and `samples_fts`.
    std::fs::remove_file(&hihat_path).expect("remove hihat wav");
    let prune_scan = indexer
        .scan_catalog(&mut db, Some(JobId::new(3)), &cancel, |_| {})
        .expect("prune scan");
    assert_eq!(prune_scan.pruned_deleted, 1);
    assert_eq!(prune_scan.skipped_unchanged, 4);
    assert_eq!(db.sample_count().expect("sample count after prune"), 4);

    let hihat_search = db
        .search(
            &SampleCatalogQuery::new("02_sample_b", None, None, None, 8)
                .expect("hihat search query"),
        )
        .expect("hihat search");
    assert!(hihat_search.matches.is_empty());

    // Cooperative cancellation returns cleanly with `cancelled == true` and `is_scanning == false`.
    let pre_cancelled = AtomicBool::new(true);
    let cancel_report = indexer
        .scan_catalog(&mut db, Some(JobId::new(4)), &pre_cancelled, |_| {})
        .expect("cancelled scan");
    assert!(cancel_report.cancelled);
    assert!(!cancel_report.status.is_scanning);
    assert!(pre_cancelled.load(Ordering::Relaxed));

    db.close().expect("close db");
}

#[test]
fn fts5_query_sanitizes_special_chars_and_ranks_bpm_key_category() {
    // Unit-level sanitization edge cases.
    assert_eq!(sanitize_fts5_query(""), None);
    assert_eq!(sanitize_fts5_query("   "), None);
    assert_eq!(sanitize_fts5_query("*"), None);
    assert_eq!(sanitize_fts5_query("---"), None);
    assert_eq!(sanitize_fts5_query("lo-fi").as_deref(), Some("\"lo-fi\"*"));
    assert_eq!(
        sanitize_fts5_query("808.kick").as_deref(),
        Some("\"808.kick\"*")
    );
    assert_eq!(
        sanitize_fts5_query("\"unterminated").as_deref(),
        Some("\"unterminated\"*")
    );

    let mut db = SampleCatalogDb::open_in_memory().expect("open memory db");
    let folder = db
        .add_folder(Path::new("/samples/pack"))
        .expect("add folder");
    let dummy_sha = "a".repeat(64);

    let records = vec![
        SampleRecord {
            sample_id: "smp_lofi_120_a".to_owned(),
            folder_id: folder.folder_id.clone(),
            path: "/samples/pack/lo-fi_808.kick_120_am.wav".to_owned(),
            name: "lo-fi 808.kick punchy".to_owned(),
            sha256: dummy_sha.clone(),
            file_size: 4096,
            mtime_ms: 1_700_000_000_000,
            duration_ms: 420,
            sample_rate: 48_000,
            bpm: Some(120.0),
            root_midi_note: Some(33), // A1
            key_name: Some("A".to_owned()),
            integrated_lufs: Some(-11.2),
            spectral_centroid_hz: Some(240.0),
            crest_factor_db: Some(13.5),
            category: SampleCategory::Kick,
            tags: vec![
                "kick".to_owned(),
                "lo-fi".to_owned(),
                "808".to_owned(),
                "punchy".to_owned(),
                "dark".to_owned(),
            ],
        },
        SampleRecord {
            sample_id: "smp_lofi_60_halftime".to_owned(),
            folder_id: folder.folder_id.clone(),
            path: "/samples/pack/lo-fi_808.kick_60_c.wav".to_owned(),
            name: "lo-fi 808.kick halftime".to_owned(),
            sha256: dummy_sha.clone(),
            file_size: 4096,
            mtime_ms: 1_700_000_000_000,
            duration_ms: 420,
            sample_rate: 48_000,
            bpm: Some(60.0),          // 0.5x half-time of 120 BPM
            root_midi_note: Some(36), // C2
            key_name: Some("C".to_owned()),
            integrated_lufs: Some(-12.0),
            spectral_centroid_hz: Some(260.0),
            crest_factor_db: Some(12.0),
            category: SampleCategory::Kick,
            tags: vec!["kick".to_owned(), "lo-fi".to_owned(), "808".to_owned()],
        },
        SampleRecord {
            sample_id: "smp_lofi_95_other".to_owned(),
            folder_id: folder.folder_id.clone(),
            path: "/samples/pack/lo-fi_808.kick_95_d.wav".to_owned(),
            name: "lo-fi 808.kick slow".to_owned(),
            sha256: dummy_sha.clone(),
            file_size: 4096,
            mtime_ms: 1_700_000_000_000,
            duration_ms: 420,
            sample_rate: 48_000,
            bpm: Some(95.0),
            root_midi_note: Some(38), // D2
            key_name: Some("D".to_owned()),
            integrated_lufs: Some(-12.5),
            spectral_centroid_hz: Some(280.0),
            crest_factor_db: Some(11.0),
            category: SampleCategory::Kick,
            tags: vec!["kick".to_owned(), "lo-fi".to_owned(), "808".to_owned()],
        },
        SampleRecord {
            sample_id: "smp_lofi_keys_120_a".to_owned(),
            folder_id: folder.folder_id.clone(),
            path: "/samples/pack/lo-fi_rhodes_120_am.wav".to_owned(),
            name: "lo-fi rhodes chords".to_owned(),
            sha256: dummy_sha,
            file_size: 8192,
            mtime_ms: 1_700_000_000_000,
            duration_ms: 2_000,
            sample_rate: 48_000,
            bpm: Some(120.0),
            root_midi_note: Some(57), // A3
            key_name: Some("A".to_owned()),
            integrated_lufs: Some(-15.0),
            spectral_centroid_hz: Some(1_650.0),
            crest_factor_db: Some(7.2),
            category: SampleCategory::Keys,
            tags: vec!["keys".to_owned(), "lo-fi".to_owned(), "warm".to_owned()],
        },
    ];

    db.upsert_samples(&records).expect("upsert records");

    // Edge-case FTS5 queries never error.
    for raw in [
        "lo-fi",
        "808.kick",
        "\"unterminated",
        "*",
        "",
        "NOT AND (col:val)",
    ] {
        let q = SampleCatalogQuery::new(raw, None, None, None, 16).expect("valid query");
        let res = db.search(&q).expect("sanitized FTS5 search must succeed");
        if raw == "lo-fi" || raw == "*" || raw.is_empty() {
            assert_eq!(res.matches.len(), 4, "query '{raw}' should match all 4");
        }
        if raw == "808.kick" {
            assert_eq!(res.matches.len(), 3, "808.kick should match the 3 kicks");
        }
    }

    // BPM (exact + half-time) + Key + Category ranking verification.
    let ranked = db
        .search(
            &SampleCatalogQuery::new(
                "lo-fi",
                Some(SampleCategory::Kick),
                Some(120.0),
                Some("Am".to_owned()),
                8,
            )
            .expect("ranked query"),
        )
        .expect("ranked search");
    assert_eq!(ranked.matches.len(), 3);
    // Exact 120 BPM + Key A ranks #1
    assert_eq!(ranked.matches[0].sample_id, "smp_lofi_120_a");
    // Half-time 60 BPM (0.5x of 120 BPM) outranks unrelated 95 BPM!
    assert_eq!(ranked.matches[1].sample_id, "smp_lofi_60_halftime");
    assert_eq!(ranked.matches[2].sample_id, "smp_lofi_95_other");
    assert!(ranked.matches[0].score > ranked.matches[1].score);
    assert!(ranked.matches[1].score > ranked.matches[2].score);

    // MCP `catalog.search_samples` adapter returns the same ranked acoustic metadata.
    let mcp_args = CatalogSearchSamplesArgs::new(
        "lo-fi",
        Some("keys".to_owned()),
        Some(120.0),
        Some("A".to_owned()),
        8,
    )
    .expect("mcp args");
    let mcp_res = db.search_mcp(&mcp_args).expect("mcp search");
    assert_eq!(mcp_res.matches.len(), 1);
    assert_eq!(mcp_res.matches[0].sample_id, "smp_lofi_keys_120_a");
    assert_eq!(mcp_res.matches[0].root_midi_note, Some(57));

    db.close().expect("close db");
}

#[test]
fn ten_thousand_sample_fts5_top8_query_under_5ms() {
    let tmp = TempDirGuard::new("perf_10k");
    let db_path = tmp.path().join("catalog_10k.db");
    let mut db = SampleCatalogDb::open(&db_path).expect("open 10k WAL DB");
    let folder = db
        .add_folder(Path::new("/samples/massive_library"))
        .expect("add folder");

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
    let dummy_sha = "b".repeat(64);

    let mut records = Vec::with_capacity(10_000);
    for i in 0..10_000_usize {
        let is_target = i % 1_000 == 500; // 10 distinct high-relevance targets scattered across 10k rows
        let (name, category, bpm, root_midi, key_name, tags) = if is_target {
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
                format!("studio_{}_{:05}", cat.as_str(), i),
                cat,
                Some(80.0 + (i % 80) as f64),
                Some((36 + key_idx) as u8),
                Some(keys[key_idx].to_owned()),
                vec![
                    cat.as_str().to_owned(),
                    "studio".to_owned(),
                    "clean".to_owned(),
                ],
            )
        };

        records.push(SampleRecord {
            sample_id: format!("smp_{i:05}"),
            folder_id: folder.folder_id.clone(),
            path: format!("/samples/massive_library/{name}.wav"),
            name,
            sha256: dummy_sha.clone(),
            file_size: 8_192 + (i as u64),
            mtime_ms: 1_700_000_000_000 + (i as i64),
            duration_ms: 380,
            sample_rate: 48_000,
            bpm,
            root_midi_note: root_midi,
            key_name,
            integrated_lufs: Some(-12.0),
            spectral_centroid_hz: Some(420.0),
            crest_factor_db: Some(11.5),
            category,
            tags,
        });
    }

    db.upsert_samples(&records)
        .expect("bulk insert 10,000 samples in single WAL transaction");
    assert_eq!(db.sample_count().expect("count 10k"), 10_000);

    let query = SampleCatalogQuery::new(
        "velvet dusty lofi kick",
        Some(SampleCategory::Kick),
        Some(120.0),
        Some("Am".to_owned()),
        8,
    )
    .expect("valid top-8 query");

    // Warm SQLite page/statement cache once, then measure the Top-8 FTS5 query gate (< 5ms).
    let _warmup = db.search(&query).expect("warmup query");

    let started = Instant::now();
    let response = db.search(&query).expect("10k top-8 FTS5 query");
    let elapsed = started.elapsed();

    assert_eq!(response.matches.len(), 8);
    for m in &response.matches {
        assert!(m.name.contains("velvet_dusty_lofi_kick"));
        assert_eq!(m.parsed_category(), SampleCategory::Kick);
    }
    assert_eq!(
        response.matches[0].bpm,
        Some(120.0),
        "exact 120 BPM match should rank #1"
    );
    assert!(
        elapsed < Duration::from_millis(5),
        "10,000-row Top-8 FTS5 semantic query took {elapsed:?}, exceeding 5ms budget"
    );

    db.close().expect("close 10k DB");
}

#[test]
fn folder_removal_cascades_samples_and_fts5_and_handles_corrupt_audio() {
    let tmp = TempDirGuard::new("cascade_corrupt");
    let samples_dir = tmp.path().join("pack");
    std::fs::create_dir_all(&samples_dir).expect("create pack dir");

    let sr = 44_100_u32;
    let (kl, kr) = synth_deep_kick(sr);
    write_stereo_wav_pcm16(&samples_dir.join("punchy_kick.wav"), sr, &kl, &kr);
    std::fs::write(samples_dir.join("corrupt.wav"), b"NOT_A_VALID_RIFF_WAV")
        .expect("write corrupt wav");

    let db_path = tmp.path().join("catalog.db");
    let mut db = SampleCatalogDb::open(&db_path).expect("open db");
    let folder = db.add_folder(&samples_dir).expect("add folder");

    let indexer = SampleIndexer::new().with_worker_threads(2);
    let cancel = AtomicBool::new(false);
    let report = indexer
        .scan_catalog(&mut db, None, &cancel, |_| {})
        .expect("scan with corrupt file");

    assert_eq!(report.newly_indexed, 1);
    assert_eq!(report.error_count, 1);
    assert!(report.status.last_error.is_some());
    assert_eq!(db.sample_count().expect("count"), 1);

    let state = db
        .catalog_state(report.status.clone())
        .expect("catalog_state");
    assert_eq!(state.folders.len(), 1);
    assert_eq!(state.folders[0].indexed_count, 1);

    // Removing the folder must cascade-delete `samples` and fire `samples_ad` to purge `samples_fts`.
    assert!(db.remove_folder(&folder.folder_id).expect("remove folder"));
    assert_eq!(db.sample_count().expect("count after cascade"), 0);

    let after = db
        .search(&SampleCatalogQuery::new("punchy kick", None, None, None, 8).expect("query"))
        .expect("search after cascade");
    assert!(after.matches.is_empty());

    db.close().expect("close db");
}

#[test]
fn concurrent_remove_folder_during_wal_scan_does_not_abort_sibling_folder() {
    let tmp = TempDirGuard::new("concurrent_remove");
    let folder_a_dir = tmp.path().join("a_remove_me");
    let folder_b_dir = tmp.path().join("b_keep_me");
    std::fs::create_dir_all(&folder_a_dir).expect("create folder a");
    std::fs::create_dir_all(&folder_b_dir).expect("create folder b");

    let sr = 44_100_u32;
    let (kl, kr) = synth_deep_kick(sr);
    let (hl, hr) = synth_bright_hihat(sr);
    write_stereo_wav_pcm16(&folder_a_dir.join("a_kick_1.wav"), sr, &kl, &kr);
    write_stereo_wav_pcm16(&folder_a_dir.join("a_kick_2.wav"), sr, &kl, &kr);
    write_stereo_wav_pcm16(&folder_b_dir.join("b_hat_1.wav"), sr, &hl, &hr);
    write_stereo_wav_pcm16(&folder_b_dir.join("b_hat_2.wav"), sr, &hl, &hr);

    let db_path = tmp.path().join("catalog.db");
    let mut primary_db = SampleCatalogDb::open(&db_path).expect("open primary db");
    let folder_a = primary_db.add_folder(&folder_a_dir).expect("add folder a");
    let folder_b = primary_db.add_folder(&folder_b_dir).expect("add folder b");

    // Verify strict `upsert_samples` still rejects missing folder FK for direct callers,
    // while `upsert_samples_for_existing_folders` filters them safely.
    let dummy_sha = "c".repeat(64);
    let missing_rec = SampleRecord {
        sample_id: "smp_missing_fk".to_owned(),
        folder_id: "fld_nonexistent0000".to_owned(),
        path: "/tmp/nonexistent/sample.wav".to_owned(),
        name: "missing_fk".to_owned(),
        sha256: dummy_sha.clone(),
        file_size: 128,
        mtime_ms: 1_000,
        duration_ms: 200,
        sample_rate: sr,
        bpm: None,
        root_midi_note: None,
        key_name: None,
        integrated_lufs: Some(-12.0),
        spectral_centroid_hz: Some(500.0),
        crest_factor_db: Some(10.0),
        category: SampleCategory::Kick,
        tags: vec!["kick".to_owned()],
    };
    assert!(
        primary_db
            .upsert_samples(std::slice::from_ref(&missing_rec))
            .is_err(),
        "direct upsert_samples must remain strict on FK violations"
    );
    assert_eq!(
        primary_db
            .upsert_samples_for_existing_folders(&[missing_rec])
            .expect("skip missing folder"),
        0
    );

    // Run background scan on a dedicated WAL connection while primary removes `folder_a`
    // after `scan_catalog` has already snapshotted & queued tasks for both folders.
    let mut scan_db = SampleCatalogDb::open(&db_path).expect("open scan db");
    let indexer = SampleIndexer::new()
        .with_worker_threads(2)
        .with_batch_size(64);
    let cancel = AtomicBool::new(false);
    let mut removed_once = false;
    let report = indexer
        .scan_catalog(&mut scan_db, Some(JobId::new(10)), &cancel, |st| {
            if st.is_scanning && !removed_once {
                removed_once = true;
                let deleted = primary_db
                    .remove_folder(&folder_a.folder_id)
                    .expect("concurrent remove_folder");
                assert!(deleted);
            }
        })
        .expect("scan must survive concurrent remove_folder without FK abort");

    assert!(removed_once);
    assert!(!report.cancelled);
    assert_eq!(report.error_count, 0);
    assert_eq!(
        primary_db.sample_count().expect("remaining sample count"),
        2,
        "all sibling folder_b samples must be persisted"
    );
    let remaining_folders = primary_db.list_folders().expect("list folders");
    assert_eq!(remaining_folders.len(), 1);
    assert_eq!(remaining_folders[0].folder_id, folder_b.folder_id);
    assert_eq!(remaining_folders[0].indexed_count, 2);

    scan_db.close().expect("close scan db");
    primary_db.close().expect("close primary db");
}

#[cfg(unix)]
#[test]
fn walk_error_preserves_existing_samples_and_last_scanned_timestamp() {
    use std::os::unix::fs::PermissionsExt;

    struct RestoreDirMode {
        path: PathBuf,
    }
    impl Drop for RestoreDirMode {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o755));
        }
    }

    let tmp = TempDirGuard::new("walk_err_preserve");
    let root_dir = tmp.path().join("pack");
    let readable_dir = root_dir.join("readable");
    let locked_dir = root_dir.join("locked");
    std::fs::create_dir_all(&readable_dir).expect("create readable dir");
    std::fs::create_dir_all(&locked_dir).expect("create locked dir");

    let sr = 44_100_u32;
    let (kl, kr) = synth_deep_kick(sr);
    let (hl, hr) = synth_bright_hihat(sr);
    write_stereo_wav_pcm16(&readable_dir.join("kick.wav"), sr, &kl, &kr);
    write_stereo_wav_pcm16(&locked_dir.join("hihat.wav"), sr, &hl, &hr);

    let db_path = tmp.path().join("catalog.db");
    let mut db = SampleCatalogDb::open(&db_path).expect("open db");
    db.add_folder(&root_dir).expect("add root folder");

    let indexer = SampleIndexer::new().with_worker_threads(2);
    let cancel = AtomicBool::new(false);
    let first = indexer
        .scan_catalog(&mut db, None, &cancel, |_| {})
        .expect("initial scan");
    assert_eq!(first.newly_indexed, 2);
    assert_eq!(first.error_count, 0);
    let initial_epoch = db.list_folders().expect("list folders")[0]
        .last_scanned_epoch_ms
        .expect("initial last_scanned_epoch_ms");

    // Remove read/execute permissions on `locked_dir` so `read_dir` fails during walk.
    let _restore = RestoreDirMode {
        path: locked_dir.clone(),
    };
    std::fs::set_permissions(&locked_dir, std::fs::Permissions::from_mode(0o000))
        .expect("chmod 000 locked_dir");

    // If running under a privileged user where chmod 000 is still readable, skip assertion.
    if std::fs::read_dir(&locked_dir).is_ok() {
        db.close().expect("close db");
        return;
    }

    std::thread::sleep(Duration::from_millis(5));
    let failed_walk = indexer
        .scan_catalog(&mut db, None, &cancel, |_| {})
        .expect("scan with walk error");
    assert!(failed_walk.error_count >= 1);
    assert_eq!(
        failed_walk.pruned_deleted, 0,
        "walk error must suppress prune_folder_samples"
    );
    assert_eq!(
        db.sample_count().expect("sample count after walk error"),
        2,
        "existing sample in unreadable subtree must be preserved"
    );
    let after_err_epoch = db.list_folders().expect("list folders")[0].last_scanned_epoch_ms;
    assert_eq!(
        after_err_epoch,
        Some(initial_epoch),
        "last_scanned_epoch_ms must not advance when walk had errors"
    );

    drop(_restore);
    db.close().expect("close db");
}

#[test]
fn add_folder_normalizes_trailing_slashes_and_nested_folders_deduplicate_without_ping_pong() {
    let tmp = TempDirGuard::new("nested_dedup");
    let root_dir = tmp.path().join("samples");
    let nested_dir = root_dir.join("drums");
    std::fs::create_dir_all(&nested_dir).expect("create nested dir");

    let sr = 44_100_u32;
    let (kl, kr) = synth_deep_kick(sr);
    let (hl, hr) = synth_bright_hihat(sr);
    write_stereo_wav_pcm16(&root_dir.join("root_hat.wav"), sr, &hl, &hr);
    write_stereo_wav_pcm16(&nested_dir.join("nested_kick.wav"), sr, &kl, &kr);

    let db_path = tmp.path().join("catalog.db");
    let mut db = SampleCatalogDb::open(&db_path).expect("open db");

    // Trailing slashes must normalize to the exact same folder_id and single row.
    let f1 = db.add_folder(&root_dir).expect("add root");
    let with_slash = PathBuf::from(format!("{}/", root_dir.display()));
    let with_multi_slash = PathBuf::from(format!("{}///", root_dir.display()));
    let f2 = db.add_folder(&with_slash).expect("add root with slash");
    let f3 = db
        .add_folder(&with_multi_slash)
        .expect("add root with multi slash");
    assert_eq!(f1.folder_id, f2.folder_id);
    assert_eq!(f1.folder_id, f3.folder_id);
    assert_eq!(f1.path, root_dir);
    assert_eq!(db.list_folders().expect("list folders").len(), 1);

    // Root `"/"` is preserved.
    let root_slash = db.add_folder(Path::new("/")).expect("add root slash");
    assert_eq!(root_slash.path, PathBuf::from("/"));
    assert!(db.remove_folder(&root_slash.folder_id).expect("remove /"));

    // Add overlapping nested folder `/samples/drums`.
    let nested_spec = db.add_folder(&nested_dir).expect("add nested folder");
    assert_eq!(db.list_folders().expect("list folders").len(), 2);

    let indexer = SampleIndexer::new().with_worker_threads(2);
    let cancel = AtomicBool::new(false);

    // Scan 1: each physical file claimed & indexed exactly once.
    let scan1 = indexer
        .scan_catalog(&mut db, None, &cancel, |_| {})
        .expect("scan 1");
    assert_eq!(scan1.status.total_files, 2);
    assert_eq!(scan1.newly_indexed, 2);
    assert_eq!(scan1.skipped_unchanged, 0);
    assert_eq!(db.sample_count().expect("count after scan 1"), 2);
    let folders_after_1 = db.list_folders().expect("folders after scan 1");

    // Scan 2: zero file changes -> 0 newly indexed, 2 skipped, no ping-pong!
    let scan2 = indexer
        .scan_catalog(&mut db, None, &cancel, |_| {})
        .expect("scan 2");
    assert_eq!(scan2.status.total_files, 2);
    assert_eq!(scan2.newly_indexed, 0);
    assert_eq!(scan2.skipped_unchanged, 2);
    assert_eq!(scan2.pruned_deleted, 0);
    let folders_after_2 = db.list_folders().expect("folders after scan 2");
    assert_eq!(
        folders_after_1[0].indexed_count,
        folders_after_2[0].indexed_count
    );
    assert_eq!(
        folders_after_1[1].indexed_count,
        folders_after_2[1].indexed_count
    );
    assert_eq!(folders_after_2[0].folder_id, f1.folder_id);
    assert_eq!(folders_after_2[0].indexed_count, 2);
    assert_eq!(folders_after_2[1].folder_id, nested_spec.folder_id);
    assert_eq!(folders_after_2[1].indexed_count, 0);

    db.close().expect("close db");
}

#[test]
fn mcp_search_validates_args_and_ranks_mixed_case_target_key_without_boosting_null_key() {
    let mut db = SampleCatalogDb::open_in_memory().expect("open memory db");
    let folder = db
        .add_folder(Path::new("/samples/keys"))
        .expect("add folder");
    let dummy_sha = "d".repeat(64);

    let records = vec![
        SampleRecord {
            sample_id: "smp_null_key".to_owned(),
            folder_id: folder.folder_id.clone(),
            path: "/samples/keys/pad_unkeyed.wav".to_owned(),
            name: "warm pad".to_owned(),
            sha256: dummy_sha.clone(),
            file_size: 1024,
            mtime_ms: 1_000,
            duration_ms: 1_000,
            sample_rate: 48_000,
            bpm: None,
            root_midi_note: None,
            key_name: None,
            integrated_lufs: Some(-14.0),
            spectral_centroid_hz: Some(1200.0),
            crest_factor_db: Some(6.0),
            category: SampleCategory::Keys,
            tags: vec!["keys".to_owned(), "warm".to_owned(), "pad".to_owned()],
        },
        SampleRecord {
            sample_id: "smp_fsharp_key".to_owned(),
            folder_id: folder.folder_id.clone(),
            path: "/samples/keys/pad_fsharp.wav".to_owned(),
            name: "warm pad".to_owned(),
            sha256: dummy_sha,
            file_size: 1024,
            mtime_ms: 1_000,
            duration_ms: 1_000,
            sample_rate: 48_000,
            bpm: None,
            root_midi_note: Some(54), // F#3
            key_name: Some("F#".to_owned()),
            integrated_lufs: Some(-14.0),
            spectral_centroid_hz: Some(1200.0),
            crest_factor_db: Some(6.0),
            category: SampleCategory::Keys,
            tags: vec!["keys".to_owned(), "warm".to_owned(), "pad".to_owned()],
        },
    ];
    db.upsert_samples(&records).expect("upsert records");

    // Validation rejects invalid `CatalogSearchSamplesArgs` constructed directly via pub fields.
    let zero_limit = CatalogSearchSamplesArgs {
        query: "warm pad".to_owned(),
        category: None,
        target_bpm: None,
        target_key: None,
        limit: 0,
    };
    assert!(matches!(
        db.search_mcp(&zero_limit),
        Err(CatalogError::Format(_))
    ));

    let huge_limit = CatalogSearchSamplesArgs {
        query: "warm pad".to_owned(),
        category: None,
        target_bpm: None,
        target_key: None,
        limit: 10_000,
    };
    assert!(matches!(
        db.search_mcp(&huge_limit),
        Err(CatalogError::Format(_))
    ));

    let blank_key = CatalogSearchSamplesArgs {
        query: "warm pad".to_owned(),
        category: None,
        target_bpm: None,
        target_key: Some("   ".to_owned()),
        limit: 8,
    };
    assert!(matches!(
        db.search_mcp(&blank_key),
        Err(CatalogError::Format(_))
    ));

    // Mixed-case mode suffix (`"F#Minor"`) boosts the F# sample above the NULL-key sample.
    let mcp_args = CatalogSearchSamplesArgs::new(
        "warm pad",
        Some("keys".to_owned()),
        None,
        Some("F#Minor".to_owned()),
        8,
    )
    .expect("valid mcp args");
    let mcp_res = db.search_mcp(&mcp_args).expect("mcp search");
    assert_eq!(mcp_res.matches.len(), 2);
    assert_eq!(mcp_res.matches[0].sample_id, "smp_fsharp_key");
    assert!(mcp_res.matches[0].score > mcp_res.matches[1].score);

    db.close().expect("close db");
}
