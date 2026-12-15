//! Safe FTS5 query sanitization and semantic + acoustic sample ranking (`bm25` + BPM + key + category).

use std::time::Instant;

use isor_protocol::{
    CatalogSearchSamplesArgs, CatalogSearchSamplesResult, SampleCatalogQuery, SampleCategory,
    SampleMatch, SampleSearchResponse,
};
use rusqlite::{Connection, Row, params};

use crate::analyzer::parse_pitch_class_case_insensitive;
use crate::error::CatalogError;

/// Sanitizes arbitrary raw user search text into safe double-quoted FTS5 prefix terms
/// (`"tok1"* "tok2"*`).
///
/// Escapes/strips quotes, wildcards, and control characters and drops punctuation-only tokens so
/// inputs like `"lo-fi"`, `"808.kick"`, `"\"unterminated"`, `"*"`, or `""` never trigger SQLite
/// FTS5 syntax errors. Returns `None` for empty/wildcard-only queries.
#[must_use]
pub fn sanitize_fts5_query(raw: &str) -> Option<String> {
    let terms: Vec<String> = raw
        .split_whitespace()
        .filter_map(|tok| {
            let cleaned: String = tok
                .chars()
                .filter(|c| *c != '"' && *c != '*' && !c.is_control())
                .collect();
            let trimmed = cleaned.trim();
            if trimmed.is_empty() || !trimmed.chars().any(char::is_alphanumeric) {
                return None;
            }
            Some(format!("\"{trimmed}\"*"))
        })
        .collect();
    (!terms.is_empty()).then(|| terms.join(" "))
}

/// Executes a validated [`SampleCatalogQuery`] against `samples` / `samples_fts`, combining
/// weighted FTS5 `bm25(samples_fts, 3.0, 2.0, 1.5, 0.5)` relevance with category filtering,
/// BPM proximity (including `0.5x` half-time and `2.0x` double-time), and key / root-MIDI matching.
pub fn execute_search(
    conn: &Connection,
    query: &SampleCatalogQuery,
) -> Result<SampleSearchResponse, CatalogError> {
    query.validate()?;
    let started = Instant::now();
    let category_filter = query.category.map(|c| c.as_str().to_owned());
    let matches = execute_ranked_query(
        conn,
        &query.query,
        category_filter.as_deref(),
        query.target_bpm,
        query.target_key.as_deref(),
        query.limit,
    )?;
    let elapsed_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
    Ok(SampleSearchResponse::new(
        query.clone(),
        matches,
        elapsed_us,
    )?)
}

/// Executes an MCP `catalog.search_samples` query against the SQLite WAL + FTS5 catalog.
pub fn execute_mcp_search(
    conn: &Connection,
    args: &CatalogSearchSamplesArgs,
) -> Result<CatalogSearchSamplesResult, CatalogError> {
    let validated = CatalogSearchSamplesArgs::new(
        args.query.clone(),
        args.category.clone(),
        args.target_bpm,
        args.target_key.clone(),
        args.limit,
    )?;
    let category_filter = validated.category.as_deref().map(|raw| {
        SampleCategory::parse(raw)
            .map(|c| c.as_str().to_owned())
            .unwrap_or_else(|| raw.trim().to_ascii_lowercase())
    });
    let matches = execute_ranked_query(
        conn,
        &validated.query,
        category_filter.as_deref(),
        validated.target_bpm,
        validated.target_key.as_deref(),
        validated.limit,
    )?;
    Ok(CatalogSearchSamplesResult { matches })
}

struct RawRow {
    sample_id: String,
    name: String,
    path: String,
    category: String,
    bpm: Option<f64>,
    key_name: Option<String>,
    sha256: String,
    duration_ms: u32,
    sample_rate: u32,
    integrated_lufs: Option<f32>,
    spectral_centroid_hz: Option<f32>,
    crest_factor_db: Option<f32>,
    root_midi_note: Option<u8>,
    tags_text: String,
    fts_bm25: f64,
}

fn execute_ranked_query(
    conn: &Connection,
    raw_query: &str,
    category_filter: Option<&str>,
    target_bpm: Option<f64>,
    target_key: Option<&str>,
    limit: usize,
) -> Result<Vec<SampleMatch>, CatalogError> {
    let fts_query = sanitize_fts5_query(raw_query);
    let parsed_key = target_key.and_then(parse_target_key);
    let key_raw_lower = target_key
        .map(|k| k.trim().to_ascii_lowercase())
        .filter(|k| !k.is_empty());
    let key_canonical = parsed_key.as_ref().map(|(canon, _)| canon.as_str());
    let key_semitone = parsed_key.as_ref().map(|(_, semi)| i64::from(*semi));
    let limit_i64 = i64::try_from(limit.max(1)).unwrap_or(i64::MAX);

    let raw_rows: Vec<RawRow> = if let Some(ref fts) = fts_query {
        // bm25() returns NEGATIVE scores (more negative = better relevance) -> ORDER BY ... ASC.
        let mut stmt = conn.prepare_cached(
            "SELECT
                s.sample_id,
                s.name,
                s.path,
                s.category,
                s.bpm,
                s.key_name,
                s.sha256,
                s.duration_ms,
                s.sample_rate,
                s.integrated_lufs,
                s.spectral_centroid_hz,
                s.crest_factor_db,
                s.root_midi_note,
                s.tags,
                bm25(samples_fts, 3.0, 2.0, 1.5, 0.5) AS fts_bm25
             FROM samples_fts
             JOIN samples s ON s.id = samples_fts.rowid
             WHERE samples_fts MATCH ?1
               AND (?2 IS NULL OR s.category = ?2)
             ORDER BY (
                fts_bm25
                - CASE
                    WHEN ?3 IS NOT NULL AND s.bpm IS NOT NULL AND s.bpm > 0.0 THEN
                        MAX(
                            MAX(0.0, 3.0 - ABS(s.bpm - ?3) / 4.0),
                            MAX(0.0, 2.4 - MIN(ABS(s.bpm * 2.0 - ?3), ABS(s.bpm * 0.5 - ?3)) / 4.0)
                        )
                    ELSE 0.0
                  END
                - CASE
                    WHEN ?4 IS NOT NULL AND (
                        (s.key_name IS NOT NULL AND LOWER(s.key_name) = ?4)
                        OR (?5 IS NOT NULL AND s.key_name IS NOT NULL AND LOWER(s.key_name) = LOWER(?5))
                        OR (?6 IS NOT NULL AND s.root_midi_note IS NOT NULL AND (s.root_midi_note % 12) = ?6)
                    ) THEN 2.5
                    ELSE 0.0
                  END
             ) ASC, s.id ASC
             LIMIT ?7",
        )?;
        let iter = stmt.query_map(
            params![
                fts,
                category_filter,
                target_bpm,
                key_raw_lower,
                key_canonical,
                key_semitone,
                limit_i64,
            ],
            decode_raw_row,
        )?;
        let mut out = Vec::new();
        for row in iter {
            out.push(row?);
        }
        out
    } else {
        let mut stmt = conn.prepare_cached(
            "SELECT
                s.sample_id,
                s.name,
                s.path,
                s.category,
                s.bpm,
                s.key_name,
                s.sha256,
                s.duration_ms,
                s.sample_rate,
                s.integrated_lufs,
                s.spectral_centroid_hz,
                s.crest_factor_db,
                s.root_midi_note,
                s.tags,
                0.0 AS fts_bm25
             FROM samples s
             WHERE (?1 IS NULL OR s.category = ?1)
             ORDER BY (
                0.0
                - CASE
                    WHEN ?2 IS NOT NULL AND s.bpm IS NOT NULL AND s.bpm > 0.0 THEN
                        MAX(
                            MAX(0.0, 3.0 - ABS(s.bpm - ?2) / 4.0),
                            MAX(0.0, 2.4 - MIN(ABS(s.bpm * 2.0 - ?2), ABS(s.bpm * 0.5 - ?2)) / 4.0)
                        )
                    ELSE 0.0
                  END
                - CASE
                    WHEN ?3 IS NOT NULL AND (
                        (s.key_name IS NOT NULL AND LOWER(s.key_name) = ?3)
                        OR (?4 IS NOT NULL AND s.key_name IS NOT NULL AND LOWER(s.key_name) = LOWER(?4))
                        OR (?5 IS NOT NULL AND s.root_midi_note IS NOT NULL AND (s.root_midi_note % 12) = ?5)
                    ) THEN 2.5
                    ELSE 0.0
                  END
             ) ASC, s.id ASC
             LIMIT ?6",
        )?;
        let iter = stmt.query_map(
            params![
                category_filter,
                target_bpm,
                key_raw_lower,
                key_canonical,
                key_semitone,
                limit_i64,
            ],
            decode_raw_row,
        )?;
        let mut out = Vec::new();
        for row in iter {
            out.push(row?);
        }
        out
    };

    let has_fts = fts_query.is_some();
    let mut matches = Vec::with_capacity(raw_rows.len());
    for row in raw_rows {
        let text_score = if has_fts {
            (-row.fts_bm25).max(0.0) + 1.0
        } else {
            1.0
        };
        let bpm_bonus = match (target_bpm, row.bpm) {
            (Some(target), Some(sample_bpm)) => bpm_proximity_bonus(target, sample_bpm),
            _ => 0.0,
        };
        let key_bonus = key_match_bonus(
            key_raw_lower.as_deref(),
            key_canonical,
            key_semitone.map(|s| s as u8),
            row.key_name.as_deref(),
            row.root_midi_note,
        );
        let score = (text_score + bpm_bonus + key_bonus).clamp(0.0, 1_000_000.0) as f32;
        let tags: Vec<String> = row
            .tags_text
            .split_whitespace()
            .filter(|t| !t.is_empty())
            .map(ToOwned::to_owned)
            .collect();

        let sample_match = SampleMatch::with_acoustics(
            row.sample_id,
            row.name,
            row.path,
            Some(row.category),
            row.bpm,
            row.key_name,
            score,
            Some(row.sha256),
            Some(row.duration_ms),
            Some(row.sample_rate),
            row.integrated_lufs,
            row.spectral_centroid_hz,
            row.crest_factor_db,
            row.root_midi_note,
            tags,
        )?;
        matches.push(sample_match);
    }

    Ok(matches)
}

fn decode_raw_row(row: &Row<'_>) -> rusqlite::Result<RawRow> {
    let duration_i64: i64 = row.get(7)?;
    let sample_rate_i64: i64 = row.get(8)?;
    let lufs_opt: Option<f64> = row.get(9)?;
    let centroid_opt: Option<f64> = row.get(10)?;
    let crest_opt: Option<f64> = row.get(11)?;
    let root_midi_opt: Option<i64> = row.get(12)?;

    Ok(RawRow {
        sample_id: row.get(0)?,
        name: row.get(1)?,
        path: row.get(2)?,
        category: row.get(3)?,
        bpm: row.get(4)?,
        key_name: row.get(5)?,
        sha256: row.get(6)?,
        duration_ms: duration_i64.clamp(0, i64::from(u32::MAX)) as u32,
        sample_rate: sample_rate_i64.clamp(0, i64::from(u32::MAX)) as u32,
        integrated_lufs: lufs_opt.map(|v| v as f32),
        spectral_centroid_hz: centroid_opt.map(|v| v as f32),
        crest_factor_db: crest_opt.map(|v| v as f32),
        root_midi_note: root_midi_opt.map(|v| v.clamp(0, 127) as u8),
        tags_text: row.get(13)?,
        fts_bm25: row.get(14)?,
    })
}

fn bpm_proximity_bonus(target_bpm: f64, sample_bpm: f64) -> f64 {
    if !target_bpm.is_finite() || !sample_bpm.is_finite() || sample_bpm <= 0.0 {
        return 0.0;
    }
    let direct = (3.0 - (sample_bpm - target_bpm).abs() / 4.0).max(0.0);
    let harmonic_diff = (sample_bpm * 2.0 - target_bpm)
        .abs()
        .min((sample_bpm * 0.5 - target_bpm).abs());
    let harmonic = (2.4 - harmonic_diff / 4.0).max(0.0);
    direct.max(harmonic)
}

fn key_match_bonus(
    target_raw_lower: Option<&str>,
    target_canonical: Option<&str>,
    target_semitone: Option<u8>,
    sample_key: Option<&str>,
    sample_root_midi: Option<u8>,
) -> f64 {
    let Some(raw_lower) = target_raw_lower else {
        return 0.0;
    };
    if let Some(sk) = sample_key {
        if sk.eq_ignore_ascii_case(raw_lower) {
            return 2.5;
        }
        if let Some(canon) = target_canonical
            && sk.eq_ignore_ascii_case(canon)
        {
            return 2.5;
        }
    }
    if let (Some(target_semi), Some(midi)) = (target_semitone, sample_root_midi)
        && (midi % 12) == target_semi
    {
        return 2.5;
    }
    0.0
}

fn parse_target_key(raw: &str) -> Option<(String, u8)> {
    let first = raw.split_whitespace().next()?.trim();
    if first.is_empty() {
        return None;
    }
    let lower = first.to_ascii_lowercase();
    let stripped = lower
        .strip_suffix("minor")
        .or_else(|| lower.strip_suffix("major"))
        .or_else(|| lower.strip_suffix("min"))
        .or_else(|| lower.strip_suffix("maj"))
        .or_else(|| lower.strip_suffix('m'))
        .unwrap_or(lower.as_str());
    let pc = parse_pitch_class_case_insensitive(stripped)?;
    Some((pc.sharp_name().to_owned(), pc.semitone()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_target_key_handles_mixed_and_uppercase_mode_suffixes() {
        assert_eq!(parse_target_key("AMin"), Some(("A".to_owned(), 9)));
        assert_eq!(parse_target_key("AMinor"), Some(("A".to_owned(), 9)));
        assert_eq!(parse_target_key("F#Minor"), Some(("F#".to_owned(), 6)));
        assert_eq!(parse_target_key("CMaj"), Some(("C".to_owned(), 0)));
        assert_eq!(parse_target_key("AMIN"), Some(("A".to_owned(), 9)));
        assert_eq!(parse_target_key("CMAJ"), Some(("C".to_owned(), 0)));
        assert_eq!(parse_target_key("BbMaj"), Some(("A#".to_owned(), 10)));
        assert_eq!(parse_target_key("C#M"), Some(("C#".to_owned(), 1)));
        assert_eq!(parse_target_key("A Minor"), Some(("A".to_owned(), 9)));
        assert_eq!(parse_target_key("   "), None);
        assert_eq!(parse_target_key("minor"), None);
    }
}
