//! Multi-threaded incremental background sample catalog indexer with cooperative cancellation.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::sync_channel;
use std::time::{SystemTime, UNIX_EPOCH};

use isor_protocol::{CatalogIndexStatus, JobId};

use crate::analyzer::{analyze_audio_file, is_supported_audio_path};
use crate::db::{SampleCatalogDb, SampleRecord, deterministic_sample_id};
use crate::error::CatalogError;

const DEFAULT_BATCH_SIZE: usize = 64;
const MAX_WORKER_THREADS: usize = 8;

/// Summary returned after a catalog indexing scan finishes or is cooperatively cancelled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogScanReport {
    pub status: CatalogIndexStatus,
    pub newly_indexed: u64,
    pub skipped_unchanged: u64,
    pub pruned_deleted: u64,
    pub error_count: u64,
    pub cancelled: bool,
}

#[derive(Clone, Debug)]
struct PendingFileTask {
    folder_id: String,
    path: PathBuf,
    path_str: String,
    file_size: u64,
    mtime_ms: i64,
}

enum WorkerOutcome {
    Indexed(SampleRecord),
    Cancelled,
    Failed { path: PathBuf, message: String },
}

/// Multi-threaded incremental local audio sample indexer.
#[derive(Clone, Debug)]
pub struct SampleIndexer {
    worker_threads: usize,
    batch_size: usize,
}

impl Default for SampleIndexer {
    fn default() -> Self {
        Self::new()
    }
}

impl SampleIndexer {
    /// Creates an indexer with bounded worker parallelism (`1..=8`) and batched DB commits (`64`).
    #[must_use]
    pub fn new() -> Self {
        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(1, MAX_WORKER_THREADS);
        Self {
            worker_threads: workers,
            batch_size: DEFAULT_BATCH_SIZE,
        }
    }

    /// Overrides the worker thread count (clamped to `1..=16`).
    #[must_use]
    pub fn with_worker_threads(mut self, threads: usize) -> Self {
        self.worker_threads = threads.clamp(1, 16);
        self
    }

    /// Overrides the SQLite batch upsert transaction size (clamped to `1..=1024`).
    #[must_use]
    pub fn with_batch_size(mut self, batch_size: usize) -> Self {
        self.batch_size = batch_size.clamp(1, 1_024);
        self
    }

    /// Walks all enabled folders in `db`, skips unchanged files matching `(mtime_ms, file_size)`,
    /// prunes deleted files, decodes & analyzes new/changed audio across bounded worker threads,
    /// writes batched `BEGIN IMMEDIATE` transactions, updates folder stats, and reports progress.
    pub fn scan_catalog<F>(
        &self,
        db: &mut SampleCatalogDb,
        job_id: Option<JobId>,
        cancel: &AtomicBool,
        mut on_progress: F,
    ) -> Result<CatalogScanReport, CatalogError>
    where
        F: FnMut(CatalogIndexStatus),
    {
        let folders = db.list_folders()?;
        let initial_samples = db.sample_count()?;

        let mut error_count = 0_u64;
        let mut last_error: Option<Arc<str>> = None;
        let mut skipped_unchanged = 0_u64;
        let mut pruned_deleted = 0_u64;
        let mut scanned_files = 0_u64;
        let mut total_files = 0_u64;
        let mut pending_tasks: Vec<PendingFileTask> = Vec::new();
        let mut scanned_folders: Vec<(String, bool)> = Vec::new();
        let mut claimed_paths: HashSet<String> = HashSet::new();

        for folder in folders.iter().filter(|f| f.enabled) {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            if !folder.path.is_dir() {
                error_count += 1;
                last_error = Some(Arc::from(format!(
                    "sample folder is unavailable: {}",
                    folder.path.display()
                )));
                continue;
            }

            let existing_fps = db.folder_file_fingerprints(&folder.folder_id)?;
            let mut discovered_paths: HashSet<String> = HashSet::new();
            let mut walk_errors: Vec<String> = Vec::new();
            let walk_completed = walk_folder_audio_files(
                &folder.path,
                &folder.folder_id,
                cancel,
                &existing_fps,
                &mut claimed_paths,
                &mut discovered_paths,
                &mut pending_tasks,
                &mut skipped_unchanged,
                &mut total_files,
                &mut walk_errors,
            );

            let had_walk_errors = !walk_errors.is_empty();
            for err_msg in walk_errors {
                error_count += 1;
                last_error = Some(Arc::from(err_msg));
            }

            let clean_walk = walk_completed && !had_walk_errors;
            if clean_walk {
                let pruned = db.prune_folder_samples(&folder.folder_id, &discovered_paths)?;
                pruned_deleted += pruned as u64;
            }
            scanned_folders.push((folder.folder_id.clone(), clean_walk));
        }

        scanned_files += skipped_unchanged;
        let post_prune_samples = db.sample_count()?;

        let start_status = CatalogIndexStatus::new(
            true,
            job_id,
            scanned_files,
            total_files,
            post_prune_samples,
            error_count,
            last_error.clone(),
        )?;
        on_progress(start_status);

        let mut newly_indexed = 0_u64;
        let mut cancelled = cancel.load(Ordering::Relaxed);

        if !pending_tasks.is_empty() && !cancelled {
            let worker_count = self.worker_threads.min(pending_tasks.len()).max(1);
            let channel_cap = (self.batch_size.saturating_mul(2)).clamp(16, 1_024);
            let (tx, rx) = sync_channel::<WorkerOutcome>(channel_cap);
            let next_idx = AtomicUsize::new(0);
            let tasks_ref = &pending_tasks;
            let batch_size = self.batch_size;

            let mut coordinator_err: Option<CatalogError> = None;

            std::thread::scope(|scope| {
                for _ in 0..worker_count {
                    let worker_tx = tx.clone();
                    let next_ref = &next_idx;
                    scope.spawn(move || {
                        loop {
                            if cancel.load(Ordering::Relaxed) {
                                break;
                            }
                            let idx = next_ref.fetch_add(1, Ordering::Relaxed);
                            let Some(task) = tasks_ref.get(idx) else {
                                break;
                            };
                            let outcome = match analyze_audio_file(&task.path, Some(cancel)) {
                                Ok(analyzed) => {
                                    let name = display_sample_name(&task.path);
                                    WorkerOutcome::Indexed(SampleRecord {
                                        sample_id: deterministic_sample_id(&task.path),
                                        folder_id: task.folder_id.clone(),
                                        path: task.path_str.clone(),
                                        name,
                                        sha256: analyzed.sha256,
                                        file_size: task.file_size,
                                        mtime_ms: task.mtime_ms,
                                        duration_ms: analyzed.duration_ms,
                                        sample_rate: analyzed.sample_rate,
                                        bpm: analyzed.bpm,
                                        root_midi_note: analyzed.root_midi_note,
                                        key_name: analyzed.key_name,
                                        integrated_lufs: Some(analyzed.integrated_lufs),
                                        spectral_centroid_hz: Some(analyzed.spectral_centroid_hz),
                                        crest_factor_db: Some(analyzed.crest_factor_db),
                                        category: analyzed.category,
                                        tags: analyzed.tags,
                                    })
                                }
                                Err(CatalogError::Cancelled) => WorkerOutcome::Cancelled,
                                Err(err) => WorkerOutcome::Failed {
                                    path: task.path.clone(),
                                    message: err.to_string(),
                                },
                            };
                            if worker_tx.send(outcome).is_err() {
                                break;
                            }
                        }
                    });
                }
                drop(tx);

                let mut batch: Vec<SampleRecord> = Vec::with_capacity(batch_size);
                for outcome in rx {
                    match outcome {
                        WorkerOutcome::Indexed(record) => {
                            batch.push(record);
                            scanned_files += 1;
                            if batch.len() >= batch_size {
                                match db.upsert_samples_for_existing_folders(&batch) {
                                    Ok(upserted) => {
                                        newly_indexed += upserted as u64;
                                    }
                                    Err(err) => {
                                        coordinator_err = Some(err);
                                        break;
                                    }
                                }
                                batch.clear();
                                let indexed_now = db
                                    .sample_count()
                                    .unwrap_or(post_prune_samples + newly_indexed);
                                if let Ok(progress) = CatalogIndexStatus::new(
                                    true,
                                    job_id,
                                    scanned_files,
                                    total_files,
                                    indexed_now,
                                    error_count,
                                    last_error.clone(),
                                ) {
                                    on_progress(progress);
                                }
                            }
                        }
                        WorkerOutcome::Cancelled => {
                            cancelled = true;
                        }
                        WorkerOutcome::Failed { path, message } => {
                            error_count += 1;
                            scanned_files += 1;
                            last_error = Some(Arc::from(format!(
                                "{}: {message}",
                                path.file_name()
                                    .and_then(|n| n.to_str())
                                    .unwrap_or("sample")
                            )));
                        }
                    }
                    if cancel.load(Ordering::Relaxed) {
                        cancelled = true;
                    }
                }

                if coordinator_err.is_none() && !batch.is_empty() {
                    match db.upsert_samples_for_existing_folders(&batch) {
                        Ok(upserted) => {
                            newly_indexed += upserted as u64;
                        }
                        Err(err) => {
                            coordinator_err = Some(err);
                        }
                    }
                }
            });

            if let Some(err) = coordinator_err {
                return Err(err);
            }
        }

        if cancel.load(Ordering::Relaxed) {
            cancelled = true;
        }

        let scan_epoch_ms = current_epoch_ms();
        for (folder_id, clean_walk) in &scanned_folders {
            let epoch = if cancelled || !*clean_walk {
                None
            } else {
                Some(scan_epoch_ms)
            };
            let _ = db.update_folder_scan_stats(folder_id, epoch)?;
        }

        let final_indexed = db.sample_count().unwrap_or(initial_samples);
        let final_status = CatalogIndexStatus::new(
            false,
            None,
            scanned_files,
            total_files,
            final_indexed,
            error_count,
            last_error,
        )?;
        on_progress(final_status.clone());

        Ok(CatalogScanReport {
            status: final_status,
            newly_indexed,
            skipped_unchanged,
            pruned_deleted,
            error_count,
            cancelled,
        })
    }
}

#[allow(clippy::too_many_arguments)]
fn walk_folder_audio_files(
    root: &Path,
    folder_id: &str,
    cancel: &AtomicBool,
    existing_fps: &std::collections::HashMap<PathBuf, crate::db::FileFingerprint>,
    claimed_paths: &mut HashSet<String>,
    discovered_paths: &mut HashSet<String>,
    pending_tasks: &mut Vec<PendingFileTask>,
    skipped_unchanged: &mut u64,
    total_files: &mut u64,
    walk_errors: &mut Vec<String>,
) -> bool {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            return false;
        }
        let entries = match std::fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(err) => {
                walk_errors.push(format!("failed to read {}: {err}", dir.display()));
                continue;
            }
        };

        let mut child_dirs = Vec::new();
        let mut child_files = Vec::new();
        for entry_res in entries {
            if cancel.load(Ordering::Relaxed) {
                return false;
            }
            let entry = match entry_res {
                Ok(e) => e,
                Err(err) => {
                    walk_errors.push(format!("directory entry error in {}: {err}", dir.display()));
                    continue;
                }
            };
            let path = entry.path();
            let file_type = match entry.file_type() {
                Ok(ft) => ft,
                Err(err) => {
                    walk_errors.push(format!("metadata error for {}: {err}", path.display()));
                    continue;
                }
            };
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                child_dirs.push(path);
            } else if file_type.is_file() && is_supported_audio_path(&path) {
                child_files.push(path);
            }
        }

        // Deterministic traversal order across filesystems.
        child_dirs.sort();
        child_files.sort();

        for sub in child_dirs.into_iter().rev() {
            stack.push(sub);
        }

        for path in child_files {
            if cancel.load(Ordering::Relaxed) {
                return false;
            }
            let path_str = path.to_string_lossy().into_owned();
            if claimed_paths.contains(&path_str) {
                continue;
            }
            let meta = match std::fs::metadata(&path) {
                Ok(m) => m,
                Err(err) => {
                    walk_errors.push(format!("stat failed for {}: {err}", path.display()));
                    continue;
                }
            };
            let file_size = meta.len();
            let mtime_ms = file_mtime_ms(&meta);
            claimed_paths.insert(path_str.clone());
            discovered_paths.insert(path_str.clone());
            *total_files += 1;

            if let Some(prev) = existing_fps.get(&path)
                && prev.mtime_ms == mtime_ms
                && prev.file_size == file_size
            {
                *skipped_unchanged += 1;
                continue;
            }

            pending_tasks.push(PendingFileTask {
                folder_id: folder_id.to_owned(),
                path,
                path_str,
                file_size,
                mtime_ms,
            });
        }
    }
    true
}

fn file_mtime_ms(meta: &std::fs::Metadata) -> i64 {
    let Ok(modified) = meta.modified() else {
        return 0;
    };
    match modified.duration_since(UNIX_EPOCH) {
        Ok(dur) => i64::try_from(dur.as_millis()).unwrap_or(i64::MAX),
        Err(err) => i64::try_from(err.duration().as_millis())
            .unwrap_or(i64::MAX)
            .saturating_neg(),
    }
}

fn current_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn display_sample_name(path: &Path) -> String {
    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
        let trimmed = stem.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    "sample".to_owned()
}
