use std::sync::Arc;

use isor_core::{
    BarBeat, DEFAULT_BPM, DEFAULT_PPQ, RevisionId, Scale, SectionId, TimeSignature, TrackId,
};
use serde::{Deserialize, Serialize};

/// Active playback/view slot during non-destructive Musical Diff comparison.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AbSlot {
    #[default]
    OriginalA,
    PreviewB,
}

impl AbSlot {
    #[must_use]
    pub const fn toggle(self) -> Self {
        match self {
            Self::OriginalA => Self::PreviewB,
            Self::PreviewB => Self::OriginalA,
        }
    }
}

/// Inclusive-start / exclusive-end bar loop region (`start_bar < end_bar`, 1-indexed).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LoopRange {
    pub start_bar: u32,
    pub end_bar: u32,
    pub enabled: bool,
}

/// Global transport & musical context metadata displayed in Zone 1 Top Bar.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TransportMeta {
    pub title: Arc<str>,
    pub bpm: f64,
    pub time_signature: TimeSignature,
    pub ppq: u32,
    pub scale: Scale,
    pub is_playing: bool,
    pub loop_range: Option<LoopRange>,
}

impl Default for TransportMeta {
    fn default() -> Self {
        Self {
            title: Arc::from("Untitled Session"),
            bpm: DEFAULT_BPM,
            time_signature: TimeSignature::COMMON_4_4,
            ppq: DEFAULT_PPQ,
            scale: Scale::default(),
            is_playing: false,
            loop_range: None,
        }
    }
}

/// Song-Block arrangement section (`Intro`, `Verse`, `Chorus`, etc.).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SongSection {
    pub id: SectionId,
    pub name: Arc<str>,
    pub bar_start: u32,
    pub length_bars: u32,
    pub color: Arc<str>,
}

/// Global chord track event (`<bar>.<beat>: <ChordSymbol>`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChordEvent {
    pub position: BarBeat,
    pub symbol: Arc<str>,
}

/// Track signal domain classification.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrackKind {
    Midi,
    Audio,
    Bus,
}

/// Structural-sharing immutable snapshot of a single track strip and arrangement lane.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TrackSnapshot {
    pub id: TrackId,
    pub name: Arc<str>,
    pub kind: TrackKind,
    pub gain_db: f32,
    pub pan: f32,
    pub mute: bool,
    pub solo: bool,
    pub register_hint: Option<Arc<str>>,
}

/// Acoustic & structural summary displayed on the Sticky Musical Diff A/B Bar.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MusicalDiffSummary {
    pub base_revision: RevisionId,
    pub preview_revision: RevisionId,
    pub summary: Arc<str>,
    pub integrated_lufs: Option<f32>,
    pub true_peak_dbtp: Option<f32>,
    pub clipped_samples: u64,
}

/// Structural-sharing (`O(1)` clone) immutable state snapshot published from Backend to GPUI.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionViewSnapshot {
    pub revision_id: RevisionId,
    pub active_ab_slot: AbSlot,
    pub has_pending_preview: bool,
    pub transport: TransportMeta,
    pub sections: Arc<[SongSection]>,
    pub chords: Arc<[ChordEvent]>,
    pub tracks: Arc<[Arc<TrackSnapshot>]>,
    pub pending_diff: Option<Arc<MusicalDiffSummary>>,
}

impl Default for SessionViewSnapshot {
    fn default() -> Self {
        Self {
            revision_id: RevisionId::INITIAL,
            active_ab_slot: AbSlot::OriginalA,
            has_pending_preview: false,
            transport: TransportMeta::default(),
            sections: Arc::from([]),
            chords: Arc::from([]),
            tracks: Arc::from([]),
            pending_diff: None,
        }
    }
}
