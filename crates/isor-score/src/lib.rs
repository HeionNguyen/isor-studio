//! `IsorScore` v1 symbolic DSL parser, Scale-Lock validator, and deterministic Groove/Humanizer compiler.

pub mod chord;
pub mod formatter;
pub mod humanize;
pub mod parser;
pub mod scale_lock;

pub use chord::{ParsedChord, parse_chord_symbol};
pub use formatter::{format_score, format_score_arcs};
pub use humanize::{
    AuthoredNoteInput, CANONICAL_GROOVES, humanize_authored_notes, is_clip_loop_periodic,
    is_valid_groove, rehumanize_clip, validate_groove_name,
};
pub use parser::{ScoreCompileContext, ScoreCompileOutput, compile_score};
pub use scale_lock::{
    ScaleLockNoteCandidate, validate_clip_scale_lock, validate_clips_scale_lock,
    validate_scale_lock,
};
