# Verified Crate Reference: `rusqlite` v`0.43.0` (Rust 2024 Edition)

Authoritative, compiler- and runtime-verified API surface for `rusqlite = "0.43.0"` (`features = ["bundled"]`, backed by `libsqlite3-sys = "0.40.0"` bundling SQLite **`3.54.1`**, `version_number() == 3_054_001`), verified on macOS Rust 2024 (`rustc 1.100.1`, `clippy -D warnings`) for `crates/isor-catalog`.

---

## 1. Workspace Dependency, Feature Flags & Bundled SQLite Options

```toml
# Workspace root Cargo.toml (already locked — do not add extra features unless justified)
rusqlite = { version = "0.43.0", features = ["bundled"] }
```

- **Effective Cargo features active in the workspace:**
  - Default features: `cache` (enables `Connection::prepare_cached`, `CachedStatement`, `set_prepared_statement_cache_capacity`, `flush_prepared_statement_cache`) and `ffi-sqlite-wasm-rs` (wasm-only target).
  - Explicit feature: `bundled` (enables `libsqlite3-sys/bundled` + `modern_sqlite`, compiling SQLite `3.54.1` statically via `cc`).
  - **Not enabled** by workspace `Cargo.toml`: `wal` (`Connection::wal_checkpoint_v2`), `hooks`, `backup`, `blob`, `functions`, `limits`, `vtab`, `serde_json`, `chrono`, `uuid`, `column_decltype`, `column_metadata`. Use SQL `PRAGMA wal_checkpoint(...)` instead of `wal_checkpoint_v2`.
- **Verified `libsqlite3-sys 0.40.0` bundled compile options (`PRAGMA compile_options`):**
  - `ENABLE_FTS5` (`SELECT sqlite_compileoption_used('ENABLE_FTS5')` returns `1`) — full FTS5 + `bm25()` support out of the box.
  - `DEFAULT_FOREIGN_KEYS` (`PRAGMA foreign_keys` is `1` on newly opened connections, though issuing `PRAGMA foreign_keys = ON` explicitly remains good defensive practice).
  - `DEFAULT_SYNCHRONOUS=2` and `DEFAULT_WAL_SYNCHRONOUS=2` — bundled SQLite defaults to `FULL` (`2`) even in WAL mode, so `PRAGMA synchronous = NORMAL` (`1`) must be set explicitly per connection.
  - `DEFAULT_WAL_AUTOCHECKPOINT=1000`, `THREADSAFE=1` (serialized library build permitting per-connection `SQLITE_OPEN_NO_MUTEX`), `USE_URI`, `ENABLE_API_ARMOR`, `ENABLE_RTREE`, `ENABLE_STAT4`, `MAX_VARIABLE_NUMBER=32766`.
- **Workspace DAG boundary (`AGENTS.md` §1):** Depend on `rusqlite` strictly in `crates/isor-catalog` (never in `<shared-crates>`, `<ui-crates>`, or RT audio paths). Never execute SQLite I/O on the GPUI foreground thread.

---

## 2. Core Verified Signatures

### 2.1 `Connection` & `OpenFlags`

```rust
use std::path::Path;
use std::time::Duration;
use rusqlite::{Connection, OpenFlags, Result, Row, Statement, CachedStatement, Params, ToSql};

// OpenFlags bitflags (Default = READ_WRITE | CREATE | NO_MUTEX | URI)
pub struct OpenFlags: c_int {
    const SQLITE_OPEN_READ_ONLY;
    const SQLITE_OPEN_READ_WRITE;
    const SQLITE_OPEN_CREATE;
    const SQLITE_OPEN_URI;
    const SQLITE_OPEN_MEMORY;
    const SQLITE_OPEN_NO_MUTEX;
    const SQLITE_OPEN_FULL_MUTEX;
    const SQLITE_OPEN_SHARED_CACHE;
    const SQLITE_OPEN_PRIVATE_CACHE;
    const SQLITE_OPEN_NOFOLLOW;
    const SQLITE_OPEN_EXRESCODE; // automatically OR'd in by InnerConnection::open_with_flags (SQLite >= 3.37)
}

impl Connection {
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self>;
    pub fn open_in_memory() -> Result<Self>;
    pub fn open_with_flags<P: AsRef<Path>>(path: P, flags: OpenFlags) -> Result<Self>;
    pub fn open_in_memory_with_flags(flags: OpenFlags) -> Result<Self>;

    pub fn execute<P: Params>(&self, sql: &str, params: P) -> Result<usize>;
    pub fn execute_batch(&self, sql: &str) -> Result<()>;
    pub fn query_row<T, P: Params, F: FnOnce(&Row<'_>) -> Result<T>>(&self, sql: &str, params: P, f: F) -> Result<T>;
    pub fn query_one<T, P: Params, F: FnOnce(&Row<'_>) -> Result<T>>(&self, sql: &str, params: P, f: F) -> Result<T>;

    pub fn prepare(&self, sql: &str) -> Result<Statement<'_>>;
    pub fn prepare_cached(&self, sql: &str) -> Result<CachedStatement<'_>>; // enabled by default `cache` feature
    pub fn busy_timeout(&self, timeout: Duration) -> Result<()>;
    pub fn last_insert_rowid(&self) -> i64;
    pub fn changes(&self) -> u64;
    pub fn is_autocommit(&self) -> bool;
    pub fn close(self) -> std::result::Result<(), (Self, rusqlite::Error)>;

    // PRAGMA helpers (rusqlite/src/pragma.rs)
    pub fn pragma_query_value<T, F: FnOnce(&Row<'_>) -> Result<T>>(&self, schema_name: Option<&str>, pragma_name: &str, f: F) -> Result<T>;
    pub fn pragma_query<F: FnMut(&Row<'_>) -> Result<()>>(&self, schema_name: Option<&str>, pragma_name: &str, f: F) -> Result<()>;
    pub fn pragma_update<V: ToSql>(&self, schema_name: Option<&str>, pragma_name: &str, pragma_value: V) -> Result<()>;
    pub fn pragma_update_and_check<F: FnOnce(&Row<'_>) -> Result<T>, T, V: ToSql>(
        &self, schema_name: Option<&str>, pragma_name: &str, pragma_value: V, f: F
    ) -> Result<T>;
}
```

- **Thread safety (`Send`, `!Sync`):** `Connection` holds `RefCell<InnerConnection>` and `StatementCache(RefCell<...>)`, so it is `Send` (can be moved to a dedicated catalog worker thread or wrapped in `Mutex<Connection>` for background-thread access) and **`!Sync`**.
- **Default `busy_timeout`:** `InnerConnection::open_with_flags` automatically sets `sqlite3_busy_timeout(db, 5000)` (`5000ms`) and `SQLITE_OPEN_EXRESCODE` on every new connection. Still set `busy_timeout` explicitly during connection initialization because `rusqlite` documents the `5000ms` default as subject to change.

### 2.2 `Transaction`, `TransactionBehavior` & `DropBehavior`

```rust
use rusqlite::{Connection, DropBehavior, Result, Savepoint, Transaction, TransactionBehavior};

pub enum TransactionBehavior { Deferred, Immediate, Exclusive }
pub enum DropBehavior { Rollback, Commit, Ignore, Panic }

impl Connection {
    pub fn transaction(&mut self) -> Result<Transaction<'_>>;
    pub fn transaction_with_behavior(&mut self, behavior: TransactionBehavior) -> Result<Transaction<'_>>;
    pub fn unchecked_transaction(&self) -> Result<Transaction<'_>>;
    pub fn savepoint(&mut self) -> Result<Savepoint<'_>>;
    pub fn set_transaction_behavior(&mut self, behavior: TransactionBehavior);
}

impl Transaction<'_> {
    pub fn new(conn: &mut Connection, behavior: TransactionBehavior) -> Result<Transaction<'_>>;
    pub fn drop_behavior(&self) -> DropBehavior; // defaults to DropBehavior::Rollback
    pub fn set_drop_behavior(&mut self, drop_behavior: DropBehavior);
    pub fn commit(mut self) -> Result<()>;
    pub fn rollback(mut self) -> Result<()>;
    pub fn finish(mut self) -> Result<()>;
}
// Transaction<'_> implements Deref<Target = Connection> and Drop (calls finish_()).
```

- **Prefer `TransactionBehavior::Immediate` for write transactions in WAL mode:** `BEGIN IMMEDIATE` acquires the write lock upfront (respecting `busy_timeout`) instead of failing later with `SQLITE_BUSY` on a `DEFERRED` read-to-write upgrade.
- **Automatic rollback on `?`:** Because `DropBehavior::Rollback` is the default, any early `?` return before `tx.commit()?` rolls back the transaction on drop.

### 2.3 Parameter Binding (`params!`, `named_params!`, `params_from_iter`)

```rust
use rusqlite::{named_params, params, params_from_iter};

// 1. Empty parameters:
conn.query_row("SELECT COUNT(*) FROM samples", [], |row| row.get::<_, i64>(0))?;

// 2. Positional heterogeneous parameters (expands to &[&dyn ToSql]):
tx.execute(
    "INSERT INTO samples (path, title, tags, bpm) VALUES (?1, ?2, ?3, ?4)",
    params![path, title, tags, bpm],
)?;

// 3. Named parameters (parameter names MUST include prefix `:`, `@`, or `$`):
tx.execute(
    "UPDATE samples SET bpm = :bpm WHERE id = :id",
    named_params! { ":bpm": 124.0_f64, ":id": sample_id },
)?;

// 4. Dynamic homogeneous parameter lists (e.g., generated `IN (?1, ?2, ...)`):
let count: i64 = conn.query_row(
    "SELECT COUNT(*) FROM samples WHERE id IN (?1, ?2)",
    params_from_iter([id_a, id_b]),
    |row| row.get(0),
)?;
```

### 2.4 `Error`, `ErrorCode` & `OptionalExtension`

```rust
use rusqlite::{Error, ErrorCode, OptionalExtension};

// Key Error inspection methods:
//   err.sqlite_error() -> Option<&rusqlite::ffi::Error>
//   err.sqlite_error_code() -> Option<ErrorCode>
//   err.sqlite_extended_error_code() -> Option<std::ffi::c_int>

// Convert QueryReturnedNoRows into Ok(None) while preserving all real SQLite errors:
let maybe_id: Option<i64> = conn
    .query_row("SELECT id FROM samples WHERE path = ?1", params![path], |r| r.get(0))
    .optional()?;
```

- `query_row` returns `Err(Error::QueryReturnedNoRows)` on 0 rows and ignores extra rows (`>1`).
- `query_one` returns `Err(Error::QueryReturnedNoRows)` on 0 rows **and** `Err(Error::QueryReturnedMoreThanOneRow)` on `>1` rows.
- Because `SQLITE_OPEN_EXRESCODE` is automatically enabled, `err.sqlite_extended_error_code()` distinguishes specific codes such as `2067` (`SQLITE_CONSTRAINT_UNIQUE`) while `err.sqlite_error_code()` returns `Some(ErrorCode::ConstraintViolation)`.

---

## 3. Verified WAL, PRAGMAs, FTS5 & `bm25()` Pattern

```rust
use std::path::Path;
use std::time::Duration;
use rusqlite::{Connection, Error, OpenFlags, TransactionBehavior, params};

#[derive(Debug, thiserror::Error)]
pub enum CatalogError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] Error),
    #[error("expected WAL journal mode, got '{0}'")]
    JournalMode(String),
    #[error("busy timeout exceeds SQLite i32 ms limit: {0:?}")]
    BusyTimeoutOverflow(Duration),
}

pub fn set_busy_timeout_safe(conn: &Connection, timeout: Duration) -> Result<(), CatalogError> {
    if timeout.as_millis() > i32::MAX as u128 {
        return Err(CatalogError::BusyTimeoutOverflow(timeout));
    }
    conn.busy_timeout(timeout)?;
    Ok(())
}

pub fn open_catalog_db(path: &Path) -> Result<Connection, CatalogError> {
    let conn = Connection::open_with_flags(path, OpenFlags::default())?;
    set_busy_timeout_safe(&conn, Duration::from_millis(5_000))?;

    // Set WAL and verify the returned mode (fails cleanly if filesystem cannot use WAL).
    let mode: String = conn.pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get(0))?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(CatalogError::JournalMode(mode));
    }

    // Standard WAL durability/latency settings:
    conn.pragma_update(None, "synchronous", "NORMAL")?; // queried value: 1
    conn.pragma_update(None, "busy_timeout", 5_000_i64)?;
    conn.pragma_update(None, "foreign_keys", "ON")?;

    // External-content FTS5 table kept in sync via triggers:
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS samples (
            id INTEGER PRIMARY KEY,
            path TEXT NOT NULL UNIQUE,
            title TEXT NOT NULL,
            tags TEXT NOT NULL,
            bpm REAL
        );
        CREATE VIRTUAL TABLE IF NOT EXISTS samples_fts USING fts5(
            title,
            tags,
            content='samples',
            content_rowid='id',
            tokenize='unicode61 remove_diacritics 2'
        );
        CREATE TRIGGER IF NOT EXISTS samples_ai AFTER INSERT ON samples BEGIN
            INSERT INTO samples_fts(rowid, title, tags) VALUES (new.id, new.title, new.tags);
        END;
        CREATE TRIGGER IF NOT EXISTS samples_ad AFTER DELETE ON samples BEGIN
            INSERT INTO samples_fts(samples_fts, rowid, title, tags)
            VALUES ('delete', old.id, old.title, old.tags);
        END;
        CREATE TRIGGER IF NOT EXISTS samples_au AFTER UPDATE ON samples BEGIN
            INSERT INTO samples_fts(samples_fts, rowid, title, tags)
            VALUES ('delete', old.id, old.title, old.tags);
            INSERT INTO samples_fts(rowid, title, tags) VALUES (new.id, new.title, new.tags);
        END;",
    )?;
    Ok(conn)
}

/// Sanitize raw user input into safe quoted prefix terms (`"tok1"* "tok2"*`).
pub fn sanitize_fts5_query(raw: &str) -> Option<String> {
    let terms: Vec<String> = raw
        .split_whitespace()
        .filter_map(|tok| {
            let cleaned: String = tok.chars().filter(|c| *c != '"' && !c.is_control()).collect();
            (!cleaned.is_empty()).then(|| format!("\"{cleaned}\"*"))
        })
        .collect();
    (!terms.is_empty()).then(|| terms.join(" "))
}

pub fn search_samples(conn: &Connection, query: &str) -> Result<Vec<(i64, String, f64)>, CatalogError> {
    let Some(fts_query) = sanitize_fts5_query(query) else {
        return Ok(Vec::new());
    };
    // bm25() returns NEGATIVE scores (more negative = better relevance) -> ORDER BY score ASC.
    let mut stmt = conn.prepare_cached(
        "SELECT s.id, s.title, bm25(samples_fts, 2.0, 1.0) AS score
         FROM samples_fts
         JOIN samples s ON s.id = samples_fts.rowid
         WHERE samples_fts MATCH ?1
         ORDER BY score ASC, s.id ASC",
    )?;
    let rows = stmt
        .query_map(params![fts_query], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}
```

- **WAL checkpointing without the `wal` Cargo feature:** Query `PRAGMA wal_checkpoint(PASSIVE)` (or `TRUNCATE` on clean shutdown) via `conn.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)))` to inspect `(busy, log_frames, checkpointed_frames)`.

---

## 4. Zero-Panic Error Handling & Gotchas (`AGENTS.md` §4.1)

1. **Never use `Row::get_unwrap` or `Row::get_ref_unwrap`:** Both call `.unwrap()` internally and violate repository zero-panic rules. Always use `row.get(idx)?` and propagate `rusqlite::Result` into a typed `thiserror` error.
2. **`Connection::busy_timeout(Duration)` panics on `i32` overflow:** `rusqlite/src/busy.rs` converts `Duration` milliseconds via `.expect("too big")` if `ms > i32::MAX` (~24.8 days). Validate `timeout.as_millis() <= i32::MAX as u128` before calling `conn.busy_timeout(timeout)` (or use `pragma_update(None, "busy_timeout", ms_i32)`).
3. **Never set `DropBehavior::Panic`:** `Transaction::set_drop_behavior(DropBehavior::Panic)` panics inside `Drop` if an uncommitted transaction unwinds. Keep the default `DropBehavior::Rollback`.
4. **Row-returning `PRAGMA`s fail under `Connection::execute`:** `conn.execute("PRAGMA journal_mode = WAL", [])` returns `Err(Error::ExecuteReturnedResults)` because SQLite yields a result row (`"wal"`). Use `pragma_update_and_check` (to verify `"wal"`), `pragma_update`, or `execute_batch`.
5. **In-memory DBs cannot enter WAL mode:** Calling `PRAGMA journal_mode = WAL` on `Connection::open_in_memory()` returns `"memory"`, not `"wal"`. Only assert `"wal"` on file-backed connections (or skip the WAL assertion for `:memory:` test fixtures).
6. **Raw user input crashes FTS5 `MATCH` queries with `SqliteFailure`:** Unescaped hyphens, colons, or quotes (e.g., `"lo-fi"` -> `Error::SqliteFailure(..., Some("no such column: fi"))`, `"\"unterminated"` -> `Some("unterminated string")`) are parsed as FTS5 syntax. Always sanitize/quote user search terms before binding to `MATCH ?1`.
7. **`bm25()` scores are negative:** FTS5 `bm25(...)` returns negative `f64` values where **lower (more negative) = higher relevance**. Always sort `ORDER BY bm25(...) ASC` (never `DESC`). Column weights in `bm25(table, w0, w1, ...)` must match the exact number of indexed FTS5 columns.
8. **`Statement` / `CachedStatement` borrows `&Connection`:** Drop active `Statement` / `CachedStatement` guards before calling `&mut Connection` methods such as `conn.transaction()` or `conn.close()`; subsequent `prepare_cached(sql)` calls reuse the LRU statement cache automatically.
9. **`Connection::close(self)` returns `Result<(), (Connection, Error)>`:** Dropping `Connection` silently ignores close errors (e.g., `SQLITE_BUSY` from an unfinalized statement). On explicit shutdown paths, map `conn.close().map_err(|(_conn, err)| err)` into your typed error.
10. **Avoid `Statement::column_name(col)` on untrusted non-UTF-8 aliases:** `Statement::column_name` panics via `.expect(...)` if a SQLite column name contains invalid UTF-8; prefer positional `row.get(0)?` over dynamic name reflection.
