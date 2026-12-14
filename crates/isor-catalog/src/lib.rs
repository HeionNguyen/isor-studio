//! SQLite WAL + FTS5 local sample and plugin semantic catalog indexer.
//!
//! Provides file-backed and in-memory SQLite WAL + FTS5 storage ([`SampleCatalogDb`]),
//! deterministic Symphonia + EBU R128 + spectral/tempo/pitch extraction ([`analyzer`]),
//! bounded multi-threaded incremental indexing ([`SampleIndexer`]), and sanitized `bm25()` +
//! BPM/key/category semantic search ([`query`]).

pub mod analyzer;
pub mod db;
pub mod error;
pub mod indexer;
pub mod query;

pub use analyzer::{
    AnalyzedSample, analyze_audio_file, analyze_pcm, is_supported_audio_path, sha256_hex_bytes,
};
pub use db::{
    DEFAULT_BUSY_TIMEOUT_MS, FileFingerprint, SampleCatalogDb, SampleRecord,
    default_catalog_db_path, deterministic_folder_id, deterministic_sample_id,
    set_busy_timeout_safe,
};
pub use error::CatalogError;
pub use indexer::{CatalogScanReport, SampleIndexer};
pub use query::{execute_mcp_search, execute_search, sanitize_fts5_query};
