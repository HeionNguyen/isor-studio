//! SQLite WAL + FTS5 local sample and plugin catalog storage.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use isor_protocol::{
    CatalogIndexStatus, CatalogSearchSamplesArgs, CatalogSearchSamplesResult, SampleCatalogQuery,
    SampleCatalogState, SampleCategory, SampleFolderSpec, SampleSearchResponse,
};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};

use crate::error::CatalogError;
use crate::query::{execute_mcp_search, execute_search};

/// Default SQLite `busy_timeout` in milliseconds (`<= i32::MAX`).
pub const DEFAULT_BUSY_TIMEOUT_MS: u64 = 5_000;

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS folders (
    folder_id TEXT PRIMARY KEY,
    path TEXT NOT NULL UNIQUE,
    enabled INTEGER NOT NULL DEFAULT 1,
    indexed_count INTEGER NOT NULL DEFAULT 0,
    last_scanned_epoch_ms INTEGER
);

CREATE TABLE IF NOT EXISTS samples (
    id INTEGER PRIMARY KEY,
    sample_id TEXT NOT NULL UNIQUE,
    folder_id TEXT NOT NULL REFERENCES folders(folder_id) ON DELETE CASCADE,
    path TEXT NOT NULL UNIQUE,
    name TEXT NOT NULL,
    sha256 TEXT NOT NULL,
    file_size INTEGER NOT NULL,
    mtime_ms INTEGER NOT NULL,
    duration_ms INTEGER NOT NULL,
    sample_rate INTEGER NOT NULL,
    bpm REAL,
    root_midi_note INTEGER,
    key_name TEXT,
    integrated_lufs REAL,
    spectral_centroid_hz REAL,
    crest_factor_db REAL,
    category TEXT NOT NULL,
    tags TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_samples_folder_id ON samples(folder_id);
CREATE INDEX IF NOT EXISTS idx_samples_category ON samples(category);
CREATE INDEX IF NOT EXISTS idx_samples_bpm ON samples(bpm);

CREATE VIRTUAL TABLE IF NOT EXISTS samples_fts USING fts5(
    name,
    category,
    tags,
    path,
    content='samples',
    content_rowid='id',
    tokenize='unicode61 remove_diacritics 2'
);

CREATE TRIGGER IF NOT EXISTS samples_ai AFTER INSERT ON samples BEGIN
    INSERT INTO samples_fts(rowid, name, category, tags, path)
    VALUES (new.id, new.name, new.category, new.tags, new.path);
END;

CREATE TRIGGER IF NOT EXISTS samples_ad AFTER DELETE ON samples BEGIN
    INSERT INTO samples_fts(samples_fts, rowid, name, category, tags, path)
    VALUES ('delete', old.id, old.name, old.category, old.tags, old.path);
END;

CREATE TRIGGER IF NOT EXISTS samples_au AFTER UPDATE ON samples BEGIN
    INSERT INTO samples_fts(samples_fts, rowid, name, category, tags, path)
    VALUES ('delete', old.id, old.name, old.category, old.tags, old.path);
    INSERT INTO samples_fts(rowid, name, category, tags, path)
    VALUES (new.id, new.name, new.category, new.tags, new.path);
END;

CREATE TABLE IF NOT EXISTS plugins (
    plugin_id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    vendor TEXT NOT NULL,
    kind TEXT NOT NULL,
    format TEXT NOT NULL,
    default_latency_samples INTEGER NOT NULL DEFAULT 0,
    bundle_path TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS plugin_params (
    plugin_id TEXT NOT NULL REFERENCES plugins(plugin_id) ON DELETE CASCADE,
    param_id TEXT NOT NULL,
    name TEXT NOT NULL,
    unit TEXT,
    default_value REAL NOT NULL,
    PRIMARY KEY (plugin_id, param_id)
);
"#;

/// Lightweight incremental-scan fingerprint persisted per indexed sample file.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct FileFingerprint {
    pub mtime_ms: i64,
    pub file_size: u64,
}

/// Complete sample row ready to be upserted into SQLite (`samples` + `samples_fts`).
#[derive(Clone, Debug, PartialEq)]
pub struct SampleRecord {
    pub sample_id: String,
    pub folder_id: String,
    pub path: String,
    pub name: String,
    pub sha256: String,
    pub file_size: u64,
    pub mtime_ms: i64,
    pub duration_ms: u32,
    pub sample_rate: u32,
    pub bpm: Option<f64>,
    pub root_midi_note: Option<u8>,
    pub key_name: Option<String>,
    pub integrated_lufs: Option<f32>,
    pub spectral_centroid_hz: Option<f32>,
    pub crest_factor_db: Option<f32>,
    pub category: SampleCategory,
    pub tags: Vec<String>,
}

/// Resolves the default macOS user catalog DB path:
/// `~/Library/Application Support/isor-studio/catalog.db`.
pub fn default_catalog_db_path() -> Result<PathBuf, CatalogError> {
    let home = std::env::var_os("HOME").ok_or_else(|| {
        CatalogError::DefaultPathUnavailable("HOME environment variable is not set".to_owned())
    })?;
    if home.is_empty() {
        return Err(CatalogError::DefaultPathUnavailable(
            "HOME environment variable is empty".to_owned(),
        ));
    }
    Ok(PathBuf::from(home)
        .join("Library")
        .join("Application Support")
        .join("isor-studio")
        .join("catalog.db"))
}

/// Sets SQLite `busy_timeout` safely, guarding against `rusqlite`'s internal `i32` overflow panic.
pub fn set_busy_timeout_safe(conn: &Connection, timeout: Duration) -> Result<(), CatalogError> {
    if timeout.as_millis() > i32::MAX as u128 {
        return Err(CatalogError::BusyTimeoutOverflow(timeout));
    }
    conn.busy_timeout(timeout)?;
    Ok(())
}

/// Derives a stable, deterministic folder identifier (`fld_<16 hex>`) from a normalized folder path.
#[must_use]
pub fn deterministic_folder_id(path: &Path) -> String {
    let digest = Sha256::digest(path.to_string_lossy().as_bytes());
    let mut id = String::with_capacity(4 + 16);
    id.push_str("fld_");
    for byte in &digest[..8] {
        use std::fmt::Write;
        let _ = write!(&mut id, "{byte:02x}");
    }
    id
}

/// Derives a stable, deterministic sample identifier (`smp_<16 hex>`) from a sample file path.
#[must_use]
pub fn deterministic_sample_id(path: &Path) -> String {
    let digest = Sha256::digest(path.to_string_lossy().as_bytes());
    let mut id = String::with_capacity(4 + 16);
    id.push_str("smp_");
    for byte in &digest[..8] {
        use std::fmt::Write;
        let _ = write!(&mut id, "{byte:02x}");
    }
    id
}

/// Local SQLite WAL + FTS5 semantic sample and plugin catalog database handle.
pub struct SampleCatalogDb {
    conn: Connection,
    db_path: Option<PathBuf>,
}

impl SampleCatalogDb {
    /// Opens (or creates) a file-backed SQLite WAL + FTS5 catalog database at `path`.
    pub fn open(path: &Path) -> Result<Self, CatalogError> {
        if path.as_os_str().is_empty() {
            return Err(CatalogError::InvalidFolder {
                path: path.to_path_buf(),
                reason: "database path must not be empty".to_owned(),
            });
        }
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|source| CatalogError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }

        let conn = Connection::open_with_flags(path, OpenFlags::default())?;
        set_busy_timeout_safe(&conn, Duration::from_millis(DEFAULT_BUSY_TIMEOUT_MS))?;

        let mode: String =
            conn.pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(CatalogError::UnexpectedJournalMode(mode));
        }
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.execute_batch(SCHEMA_SQL)?;

        Ok(Self {
            conn,
            db_path: Some(path.to_path_buf()),
        })
    }

    /// Opens (or creates) the default user catalog database at
    /// `~/Library/Application Support/isor-studio/catalog.db`.
    pub fn open_default() -> Result<Self, CatalogError> {
        let path = default_catalog_db_path()?;
        Self::open(&path)
    }

    /// Opens an ephemeral in-memory catalog database (skips file-only WAL assertion).
    pub fn open_in_memory() -> Result<Self, CatalogError> {
        let conn = Connection::open_in_memory()?;
        set_busy_timeout_safe(&conn, Duration::from_millis(DEFAULT_BUSY_TIMEOUT_MS))?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.execute_batch(SCHEMA_SQL)?;

        Ok(Self {
            conn,
            db_path: None,
        })
    }

    /// Returns a read-only reference to the underlying `rusqlite::Connection`.
    #[must_use]
    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// Returns the filesystem path for file-backed databases, or `None` for `:memory:`.
    #[must_use]
    pub fn db_path(&self) -> Option<&Path> {
        self.db_path.as_deref()
    }

    /// Registers (or re-enables) a local sample folder in the `folders` table.
    pub fn add_folder(&self, path: &Path) -> Result<SampleFolderSpec, CatalogError> {
        let path_str = normalize_folder_path_str(path)?;
        let folder_id = deterministic_folder_id(Path::new(&path_str));

        self.conn.execute(
            "INSERT INTO folders (folder_id, path, enabled, indexed_count, last_scanned_epoch_ms)
             VALUES (?1, ?2, 1, 0, NULL)
             ON CONFLICT(path) DO UPDATE SET enabled = 1",
            params![folder_id, path_str],
        )?;

        self.conn.query_row(
            "SELECT folder_id, path, enabled, indexed_count, last_scanned_epoch_ms
             FROM folders
             WHERE path = ?1",
            params![path_str],
            read_folder_row,
        )?
    }

    /// Removes a configured sample folder by `folder_id` (cascading deletes to `samples` & `samples_fts`).
    pub fn remove_folder(&self, folder_id: &str) -> Result<bool, CatalogError> {
        let trimmed = folder_id.trim();
        if trimmed.is_empty() {
            return Ok(false);
        }
        let deleted = self
            .conn
            .execute("DELETE FROM folders WHERE folder_id = ?1", params![trimmed])?;
        Ok(deleted > 0)
    }

    /// Returns all configured sample folders ordered deterministically by `path`.
    pub fn list_folders(&self) -> Result<Vec<SampleFolderSpec>, CatalogError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT folder_id, path, enabled, indexed_count, last_scanned_epoch_ms
             FROM folders
             ORDER BY path ASC, folder_id ASC",
        )?;
        let rows = stmt.query_map([], read_folder_row)?;
        let mut folders = Vec::new();
        for item in rows {
            folders.push(item??);
        }
        Ok(folders)
    }

    /// Builds a validated [`SampleCatalogState`] snapshot pairing current folders with `status`.
    pub fn catalog_state(
        &self,
        status: CatalogIndexStatus,
    ) -> Result<SampleCatalogState, CatalogError> {
        let folders = self.list_folders()?;
        Ok(SampleCatalogState::new(folders, status)?)
    }

    /// Returns the total number of indexed samples currently stored across all folders.
    pub fn sample_count(&self) -> Result<u64, CatalogError> {
        let count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM samples", [], |row| row.get(0))?;
        Ok(count.max(0) as u64)
    }

    /// Returns `(path -> FileFingerprint)` for incremental re-scan skipping within `folder_id`.
    pub fn folder_file_fingerprints(
        &self,
        folder_id: &str,
    ) -> Result<HashMap<PathBuf, FileFingerprint>, CatalogError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT path, mtime_ms, file_size
             FROM samples
             WHERE folder_id = ?1",
        )?;
        let rows = stmt.query_map(params![folder_id], |row| {
            let path: String = row.get(0)?;
            let mtime_ms: i64 = row.get(1)?;
            let file_size: i64 = row.get(2)?;
            Ok((
                PathBuf::from(path),
                FileFingerprint {
                    mtime_ms,
                    file_size: file_size.max(0) as u64,
                },
            ))
        })?;
        let mut map = HashMap::new();
        for item in rows {
            let (path, fp) = item?;
            map.insert(path, fp);
        }
        Ok(map)
    }

    /// Upserts a batch of [`SampleRecord`]s inside a single `BEGIN IMMEDIATE` transaction.
    ///
    /// Automatic rollback occurs if any row fails prior to commit (including missing `folder_id`
    /// foreign-key violations).
    pub fn upsert_samples(&mut self, records: &[SampleRecord]) -> Result<usize, CatalogError> {
        self.upsert_samples_inner(records, false)
    }

    /// Upserts a batch of [`SampleRecord`]s inside a single `BEGIN IMMEDIATE` transaction,
    /// skipping any records whose `folder_id` is no longer present in `folders`.
    ///
    /// Used by background WAL scans so concurrent `remove_folder` calls never abort the batch
    /// with `SQLITE_CONSTRAINT_FOREIGNKEY` or discard sibling-folder records.
    pub fn upsert_samples_for_existing_folders(
        &mut self,
        records: &[SampleRecord],
    ) -> Result<usize, CatalogError> {
        self.upsert_samples_inner(records, true)
    }

    fn upsert_samples_inner(
        &mut self,
        records: &[SampleRecord],
        skip_missing_folders: bool,
    ) -> Result<usize, CatalogError> {
        if records.is_empty() {
            return Ok(0);
        }

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let active_folders: Option<HashSet<String>> = if skip_missing_folders {
            let mut folder_stmt = tx.prepare_cached("SELECT folder_id FROM folders")?;
            let rows = folder_stmt.query_map([], |row| row.get::<_, String>(0))?;
            let mut set = HashSet::new();
            for item in rows {
                set.insert(item?);
            }
            Some(set)
        } else {
            None
        };

        let mut upserted = 0_usize;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO samples (
                    sample_id, folder_id, path, name, sha256,
                    file_size, mtime_ms, duration_ms, sample_rate,
                    bpm, root_midi_note, key_name, integrated_lufs,
                    spectral_centroid_hz, crest_factor_db, category, tags
                ) VALUES (
                    ?1, ?2, ?3, ?4, ?5,
                    ?6, ?7, ?8, ?9,
                    ?10, ?11, ?12, ?13,
                    ?14, ?15, ?16, ?17
                )
                ON CONFLICT(path) DO UPDATE SET
                    sample_id = excluded.sample_id,
                    folder_id = excluded.folder_id,
                    name = excluded.name,
                    sha256 = excluded.sha256,
                    file_size = excluded.file_size,
                    mtime_ms = excluded.mtime_ms,
                    duration_ms = excluded.duration_ms,
                    sample_rate = excluded.sample_rate,
                    bpm = excluded.bpm,
                    root_midi_note = excluded.root_midi_note,
                    key_name = excluded.key_name,
                    integrated_lufs = excluded.integrated_lufs,
                    spectral_centroid_hz = excluded.spectral_centroid_hz,
                    crest_factor_db = excluded.crest_factor_db,
                    category = excluded.category,
                    tags = excluded.tags",
            )?;

            for rec in records {
                if let Some(ref existing) = active_folders
                    && !existing.contains(&rec.folder_id)
                {
                    continue;
                }
                let tags_text = serialize_tags(&rec.tags);
                stmt.execute(params![
                    rec.sample_id,
                    rec.folder_id,
                    rec.path,
                    rec.name,
                    rec.sha256,
                    i64::try_from(rec.file_size).unwrap_or(i64::MAX),
                    rec.mtime_ms,
                    i64::from(rec.duration_ms),
                    i64::from(rec.sample_rate),
                    rec.bpm,
                    rec.root_midi_note.map(i64::from),
                    rec.key_name,
                    rec.integrated_lufs.map(f64::from),
                    rec.spectral_centroid_hz.map(f64::from),
                    rec.crest_factor_db.map(f64::from),
                    rec.category.as_str(),
                    tags_text,
                ])?;
                upserted += 1;
            }
        }
        tx.commit()?;
        Ok(upserted)
    }

    /// Removes database rows in `folder_id` whose paths no longer exist in `existing_paths`
    /// inside a single `BEGIN IMMEDIATE` transaction.
    pub fn prune_folder_samples(
        &mut self,
        folder_id: &str,
        existing_paths: &HashSet<String>,
    ) -> Result<usize, CatalogError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let stale_ids: Vec<i64> = {
            let mut stmt =
                tx.prepare_cached("SELECT id, path FROM samples WHERE folder_id = ?1")?;
            let rows = stmt.query_map(params![folder_id], |row| {
                let id: i64 = row.get(0)?;
                let path: String = row.get(1)?;
                Ok((id, path))
            })?;
            let mut stale = Vec::new();
            for item in rows {
                let (id, path) = item?;
                if !existing_paths.contains(&path) {
                    stale.push(id);
                }
            }
            stale
        };

        if stale_ids.is_empty() {
            tx.commit()?;
            return Ok(0);
        }

        {
            let mut del = tx.prepare_cached("DELETE FROM samples WHERE id = ?1")?;
            for id in &stale_ids {
                del.execute(params![id])?;
            }
        }
        tx.commit()?;
        Ok(stale_ids.len())
    }

    /// Recomputes `folders.indexed_count` from `samples` and updates `last_scanned_epoch_ms`
    /// inside a `BEGIN IMMEDIATE` transaction.
    pub fn update_folder_scan_stats(
        &mut self,
        folder_id: &str,
        last_scanned_epoch_ms: Option<u64>,
    ) -> Result<u64, CatalogError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let count: i64 = tx.query_row(
            "SELECT COUNT(*) FROM samples WHERE folder_id = ?1",
            params![folder_id],
            |row| row.get(0),
        )?;
        let scanned_i64 = last_scanned_epoch_ms.map(|ms| i64::try_from(ms).unwrap_or(i64::MAX));
        tx.execute(
            "UPDATE folders
             SET indexed_count = ?1,
                 last_scanned_epoch_ms = COALESCE(?2, last_scanned_epoch_ms)
             WHERE folder_id = ?3",
            params![count, scanned_i64, folder_id],
        )?;
        tx.commit()?;
        Ok(count.max(0) as u64)
    }

    /// Looks up a single sample record's folder ID by path, if present.
    pub fn sample_folder_id_by_path(&self, path: &Path) -> Result<Option<String>, CatalogError> {
        let path_str = path.to_string_lossy();
        let found = self
            .conn
            .query_row(
                "SELECT folder_id FROM samples WHERE path = ?1",
                params![path_str.as_ref()],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        Ok(found)
    }

    /// Executes a semantic FTS5 + acoustic-ranking search against the catalog.
    pub fn search(&self, query: &SampleCatalogQuery) -> Result<SampleSearchResponse, CatalogError> {
        execute_search(&self.conn, query)
    }

    /// Executes an MCP `catalog.search_samples` query against the catalog.
    pub fn search_mcp(
        &self,
        args: &CatalogSearchSamplesArgs,
    ) -> Result<CatalogSearchSamplesResult, CatalogError> {
        execute_mcp_search(&self.conn, args)
    }

    /// Runs a safe `PRAGMA wal_checkpoint(PASSIVE)` (for file-backed DBs) and explicitly closes
    /// the SQLite connection, returning any underlying close error.
    pub fn close(self) -> Result<(), CatalogError> {
        if self.db_path.is_some() {
            let _checkpoint: (i64, i64, i64) =
                self.conn
                    .query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |row| {
                        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                    })?;
        }
        self.conn
            .close()
            .map_err(|(_conn, err)| CatalogError::Sqlite(err))
    }
}

fn normalize_folder_path_str(path: &Path) -> Result<String, CatalogError> {
    if path.as_os_str().is_empty() {
        return Err(CatalogError::InvalidFolder {
            path: path.to_path_buf(),
            reason: "folder path must not be empty".to_owned(),
        });
    }
    let raw = path.to_string_lossy();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CatalogError::InvalidFolder {
            path: path.to_path_buf(),
            reason: "folder path must not be whitespace-only".to_owned(),
        });
    }
    let normalized = trimmed.trim_end_matches('/');
    if normalized.is_empty() {
        Ok("/".to_owned())
    } else {
        Ok(normalized.to_owned())
    }
}

fn read_folder_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<Result<SampleFolderSpec, CatalogError>> {
    let folder_id: String = row.get(0)?;
    let path: String = row.get(1)?;
    let enabled: i64 = row.get(2)?;
    let indexed_count: i64 = row.get(3)?;
    let last_scanned: Option<i64> = row.get(4)?;
    Ok(SampleFolderSpec::new(
        folder_id,
        PathBuf::from(path),
        enabled != 0,
        indexed_count.max(0) as u64,
        last_scanned.map(|ms| ms.max(0) as u64),
    )
    .map_err(CatalogError::Format))
}

pub(crate) fn serialize_tags(tags: &[String]) -> String {
    let mut seen = HashSet::with_capacity(tags.len());
    let mut normalized = Vec::with_capacity(tags.len());
    for raw in tags {
        for part in raw.split_whitespace() {
            let lower = part.trim().to_ascii_lowercase();
            if !lower.is_empty() && seen.insert(lower.clone()) {
                normalized.push(lower);
            }
        }
    }
    normalized.join(" ")
}
