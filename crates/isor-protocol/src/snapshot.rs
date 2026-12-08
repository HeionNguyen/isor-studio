use std::collections::BTreeMap;
use std::sync::Arc;

use isor_core::{
    BarBeat, CoreError, DEFAULT_BPM, DEFAULT_PPQ, MAX_BPM, MAX_PPQ, MIN_BPM, RevisionId, Scale,
    SectionId, TimeSignature, TrackId,
};
use serde::{Deserialize, Serialize};

use crate::format::{
    FormatError, MAX_CEILING_DBTP, MAX_GAIN_DB, MAX_HPF_HZ, MAX_RELEASE_MS, MAX_SIDECHAIN_DB,
    MIN_CEILING_DBTP, MIN_GAIN_DB, MIN_HPF_HZ, MIN_RELEASE_MS, MIN_SIDECHAIN_DB, round_bpm,
    round_db_f32, validate_f32_range, validate_f64_range, validate_relative_isor_path,
};
use crate::media::AudioClipSnapshot;
use crate::rack::CoreRackSpec;
use crate::score::{CompiledMidiClip, ScoreDiagnostic};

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

#[derive(Copy, Clone, Debug, Deserialize)]
struct RawLoopRange {
    start_bar: u32,
    end_bar: u32,
    enabled: bool,
}

/// Inclusive-start / exclusive-end bar loop region (`start_bar >= 1`, `start_bar < end_bar`).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "RawLoopRange")]
pub struct LoopRange {
    pub start_bar: u32,
    pub end_bar: u32,
    pub enabled: bool,
}

impl LoopRange {
    pub fn new(start_bar: u32, end_bar: u32, enabled: bool) -> Result<Self, FormatError> {
        if start_bar == 0 || end_bar <= start_bar {
            return Err(FormatError::OutOfRange {
                field: "loop_range",
                value: f64::from(end_bar),
                min: f64::from(start_bar).max(1.0) + 1.0,
                max: f64::from(u32::MAX),
            });
        }
        Ok(Self {
            start_bar,
            end_bar,
            enabled,
        })
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        let _ = Self::new(self.start_bar, self.end_bar, self.enabled)?;
        Ok(())
    }
}

impl TryFrom<RawLoopRange> for LoopRange {
    type Error = FormatError;

    fn try_from(raw: RawLoopRange) -> Result<Self, Self::Error> {
        Self::new(raw.start_bar, raw.end_bar, raw.enabled)
    }
}

#[derive(Clone, Debug, Deserialize)]
struct RawTransportMeta {
    title: Arc<str>,
    bpm: f64,
    time_signature: TimeSignature,
    ppq: u32,
    scale: Scale,
    is_playing: bool,
    #[serde(default)]
    loop_range: Option<LoopRange>,
}

/// Global transport & musical context metadata displayed in Zone 1 Top Bar.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawTransportMeta")]
pub struct TransportMeta {
    pub title: Arc<str>,
    pub bpm: f64,
    pub time_signature: TimeSignature,
    pub ppq: u32,
    pub scale: Scale,
    pub is_playing: bool,
    pub loop_range: Option<LoopRange>,
}

impl TransportMeta {
    pub fn new(
        title: impl Into<Arc<str>>,
        bpm: f64,
        time_signature: TimeSignature,
        ppq: u32,
        scale: Scale,
        is_playing: bool,
        loop_range: Option<LoopRange>,
    ) -> Result<Self, FormatError> {
        let title = title.into();
        if title.trim().is_empty() {
            return Err(FormatError::EmptyField {
                field: "transport.title",
            });
        }
        validate_f64_range("transport.bpm", bpm, MIN_BPM, MAX_BPM)?;
        let _ = TimeSignature::new(time_signature.numerator(), time_signature.denominator())?;
        if ppq == 0 || ppq > MAX_PPQ || !ppq.is_multiple_of(8) {
            return Err(FormatError::Core(CoreError::InvalidPpq(ppq)));
        }
        if let Some(lr) = loop_range {
            lr.validate()?;
        }
        Ok(Self {
            title,
            bpm: round_bpm(bpm),
            time_signature,
            ppq,
            scale,
            is_playing,
            loop_range,
        })
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        let _ = Self::new(
            Arc::clone(&self.title),
            self.bpm,
            self.time_signature,
            self.ppq,
            self.scale,
            self.is_playing,
            self.loop_range,
        )?;
        Ok(())
    }
}

impl TryFrom<RawTransportMeta> for TransportMeta {
    type Error = FormatError;

    fn try_from(raw: RawTransportMeta) -> Result<Self, Self::Error> {
        Self::new(
            raw.title,
            raw.bpm,
            raw.time_signature,
            raw.ppq,
            raw.scale,
            raw.is_playing,
            raw.loop_range,
        )
    }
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

#[derive(Copy, Clone, Debug, Deserialize)]
struct RawMasterBusSnapshot {
    gain_db: f32,
    limiter_ceiling_dbtp: f32,
}

/// Master bus gain and brickwall limiter ceiling (`mixer.toml` `[master]`).
#[derive(Copy, Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawMasterBusSnapshot")]
pub struct MasterBusSnapshot {
    pub gain_db: f32,
    pub limiter_ceiling_dbtp: f32,
}

impl MasterBusSnapshot {
    pub fn new(gain_db: f32, limiter_ceiling_dbtp: f32) -> Result<Self, FormatError> {
        validate_f32_range("master.gain_db", gain_db, MIN_GAIN_DB, MAX_GAIN_DB)?;
        validate_f32_range(
            "master.limiter_ceiling_dbtp",
            limiter_ceiling_dbtp,
            MIN_CEILING_DBTP,
            MAX_CEILING_DBTP,
        )?;
        Ok(Self {
            gain_db: round_db_f32(gain_db),
            limiter_ceiling_dbtp: round_db_f32(limiter_ceiling_dbtp),
        })
    }
}

impl Default for MasterBusSnapshot {
    fn default() -> Self {
        Self {
            gain_db: 0.0,
            limiter_ceiling_dbtp: -1.0,
        }
    }
}

impl TryFrom<RawMasterBusSnapshot> for MasterBusSnapshot {
    type Error = FormatError;

    fn try_from(raw: RawMasterBusSnapshot) -> Result<Self, Self::Error> {
        Self::new(raw.gain_db, raw.limiter_ceiling_dbtp)
    }
}

#[derive(Clone, Debug, Deserialize)]
struct RawSidechainRoute {
    source_track_id: TrackId,
    amount_db: f32,
    release_ms: f32,
}

/// Mixer strip external sidechain ducking route.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawSidechainRoute")]
pub struct SidechainRoute {
    pub source_track_id: TrackId,
    pub amount_db: f32,
    pub release_ms: f32,
}

impl SidechainRoute {
    pub fn new(
        source_track_id: TrackId,
        amount_db: f32,
        release_ms: f32,
    ) -> Result<Self, FormatError> {
        validate_f32_range(
            "sidechain.amount_db",
            amount_db,
            MIN_SIDECHAIN_DB,
            MAX_SIDECHAIN_DB,
        )?;
        validate_f32_range(
            "sidechain.release_ms",
            release_ms,
            MIN_RELEASE_MS,
            MAX_RELEASE_MS,
        )?;
        Ok(Self {
            source_track_id,
            amount_db: round_db_f32(amount_db),
            release_ms: round_db_f32(release_ms),
        })
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        let _ = Self::new(
            self.source_track_id.clone(),
            self.amount_db,
            self.release_ms,
        )?;
        Ok(())
    }
}

impl TryFrom<RawSidechainRoute> for SidechainRoute {
    type Error = FormatError;

    fn try_from(raw: RawSidechainRoute) -> Result<Self, Self::Error> {
        Self::new(raw.source_track_id, raw.amount_db, raw.release_ms)
    }
}

#[derive(Clone, Debug, Deserialize)]
struct RawSongSection {
    id: SectionId,
    name: Arc<str>,
    bar_start: u32,
    length_bars: u32,
    color: Arc<str>,
}

/// Song-Block arrangement section (`Intro`, `Verse`, `Chorus`, etc.).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawSongSection")]
pub struct SongSection {
    pub id: SectionId,
    pub name: Arc<str>,
    pub bar_start: u32,
    pub length_bars: u32,
    pub color: Arc<str>,
}

impl SongSection {
    pub fn new(
        id: SectionId,
        name: impl Into<Arc<str>>,
        bar_start: u32,
        length_bars: u32,
        color: impl Into<Arc<str>>,
    ) -> Result<Self, FormatError> {
        let name = name.into();
        let color = color.into();
        if name.trim().is_empty() {
            return Err(FormatError::EmptyField {
                field: "section.name",
            });
        }
        if color.trim().is_empty() {
            return Err(FormatError::EmptyField {
                field: "section.color",
            });
        }
        if bar_start == 0
            || length_bars == 0
            || u64::from(bar_start).saturating_add(u64::from(length_bars)) - 1 > u64::from(u32::MAX)
        {
            return Err(FormatError::InvalidSectionSpan {
                id: id.to_string(),
                bar_start,
                length_bars,
            });
        }
        Ok(Self {
            id,
            name,
            bar_start,
            length_bars,
            color,
        })
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        let _ = Self::new(
            self.id.clone(),
            Arc::clone(&self.name),
            self.bar_start,
            self.length_bars,
            Arc::clone(&self.color),
        )?;
        Ok(())
    }

    #[must_use]
    pub fn end_bar_exclusive(&self) -> u64 {
        u64::from(self.bar_start) + u64::from(self.length_bars)
    }
}

impl TryFrom<RawSongSection> for SongSection {
    type Error = FormatError;

    fn try_from(raw: RawSongSection) -> Result<Self, Self::Error> {
        Self::new(raw.id, raw.name, raw.bar_start, raw.length_bars, raw.color)
    }
}

#[derive(Clone, Debug, Deserialize)]
struct RawChordEvent {
    position: BarBeat,
    symbol: Arc<str>,
}

/// Global chord track event (`<bar>.<beat>: <ChordSymbol>`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawChordEvent")]
pub struct ChordEvent {
    pub position: BarBeat,
    pub symbol: Arc<str>,
}

impl ChordEvent {
    pub fn new(position: BarBeat, symbol: impl Into<Arc<str>>) -> Result<Self, FormatError> {
        let symbol = symbol.into();
        let trimmed = symbol.trim();
        if trimmed.is_empty() {
            return Err(FormatError::EmptyField {
                field: "chord.symbol",
            });
        }
        if position.bar == 0 || position.beat == 0 {
            return Err(FormatError::Core(CoreError::InvalidBarBeat {
                bar: position.bar,
                beat: position.beat,
                sub_tick: position.tick,
                max_beat: 32,
                ticks_per_beat: DEFAULT_PPQ,
            }));
        }
        let normalized_symbol: Arc<str> = if trimmed.len() == symbol.len() {
            symbol
        } else {
            Arc::from(trimmed)
        };
        Ok(Self {
            position,
            symbol: normalized_symbol,
        })
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        let _ = Self::new(self.position, Arc::clone(&self.symbol))?;
        Ok(())
    }

    /// Parses `<bar>.<beat>: <ChordSymbol>` or `<bar>.<beat>.<tick>: <ChordSymbol>`.
    pub fn parse_wire(raw: &str) -> Result<Self, FormatError> {
        let (lhs, rhs) = raw
            .split_once(':')
            .ok_or_else(|| FormatError::InvalidChordEvent {
                raw: raw.to_owned(),
                reason: "missing ':' separator",
            })?;
        let symbol = rhs.trim();
        if symbol.is_empty() {
            return Err(FormatError::InvalidChordEvent {
                raw: raw.to_owned(),
                reason: "empty chord symbol",
            });
        }
        let parts: Vec<&str> = lhs.trim().split('.').collect();
        let (bar_str, beat_str, tick_val) = match parts.as_slice() {
            [b, bt] => (*b, *bt, 0_u32),
            [b, bt, tk] => {
                let tick_parsed: u32 =
                    tk.parse().map_err(|_| FormatError::InvalidChordEvent {
                        raw: raw.to_owned(),
                        reason: "invalid tick integer",
                    })?;
                (*b, *bt, tick_parsed)
            }
            _ => {
                return Err(FormatError::InvalidChordEvent {
                    raw: raw.to_owned(),
                    reason: "position must be <bar>.<beat> or <bar>.<beat>.<tick>",
                });
            }
        };
        let bar: u32 = bar_str
            .parse()
            .map_err(|_| FormatError::InvalidChordEvent {
                raw: raw.to_owned(),
                reason: "invalid bar number",
            })?;
        let beat: u8 = beat_str
            .parse()
            .map_err(|_| FormatError::InvalidChordEvent {
                raw: raw.to_owned(),
                reason: "invalid beat number",
            })?;
        if bar == 0 || beat == 0 {
            return Err(FormatError::InvalidChordEvent {
                raw: raw.to_owned(),
                reason: "bar and beat are 1-indexed (>= 1)",
            });
        }
        Self::new(BarBeat::new(bar, beat, tick_val), symbol)
    }

    /// Formats as `<bar>.<beat>: <ChordSymbol>` (or `<bar>.<beat>.<tick>: <ChordSymbol>` when `tick > 0`).
    #[must_use]
    pub fn to_wire_string(&self) -> String {
        if self.position.tick == 0 {
            format!("{}.{}: {}", self.position.bar, self.position.beat, self.symbol)
        } else {
            format!(
                "{}.{}.{}: {}",
                self.position.bar, self.position.beat, self.position.tick, self.symbol
            )
        }
    }
}

impl TryFrom<RawChordEvent> for ChordEvent {
    type Error = FormatError;

    fn try_from(raw: RawChordEvent) -> Result<Self, Self::Error> {
        Self::new(raw.position, raw.symbol)
    }
}

/// Track signal domain classification.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrackKind {
    Midi,
    Audio,
    Bus,
}

#[derive(Clone, Debug, Deserialize)]
struct RawTrackSnapshot {
    id: TrackId,
    name: Arc<str>,
    kind: TrackKind,
    gain_db: f32,
    pan: f32,
    mute: bool,
    solo: bool,
    #[serde(default)]
    hpf_hz: Option<f32>,
    #[serde(default)]
    register_hint: Option<Arc<str>>,
    #[serde(default)]
    score_file: Option<Arc<str>>,
    #[serde(default)]
    rack_file: Option<Arc<str>>,
    #[serde(default)]
    sidechain: Option<SidechainRoute>,
    #[serde(default)]
    rack: Option<CoreRackSpec>,
    #[serde(default)]
    clips: Vec<CompiledMidiClip>,
    #[serde(default)]
    audio_clips: Vec<AudioClipSnapshot>,
    #[serde(default)]
    score_diagnostics: Vec<ScoreDiagnostic>,
}

fn is_empty_arc_slice<T>(slice: &Arc<[T]>) -> bool {
    slice.is_empty()
}

/// Structural-sharing immutable snapshot of a single track strip and arrangement lane.
///
/// Scalar fields precede nested tables (`sidechain`, `rack`, `clips`, `score_diagnostics`)
/// so `toml::to_string_pretty` always serializes without `ValueAfterTable`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawTrackSnapshot")]
pub struct TrackSnapshot {
    pub id: TrackId,
    pub name: Arc<str>,
    pub kind: TrackKind,
    pub gain_db: f32,
    pub pan: f32,
    pub mute: bool,
    pub solo: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hpf_hz: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub register_hint: Option<Arc<str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score_file: Option<Arc<str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rack_file: Option<Arc<str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sidechain: Option<SidechainRoute>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rack: Option<Arc<CoreRackSpec>>,
    #[serde(default, skip_serializing_if = "is_empty_arc_slice")]
    pub clips: Arc<[Arc<CompiledMidiClip>]>,
    #[serde(default, skip_serializing_if = "is_empty_arc_slice")]
    pub audio_clips: Arc<[Arc<AudioClipSnapshot>]>,
    #[serde(default, skip_serializing_if = "is_empty_arc_slice")]
    pub score_diagnostics: Arc<[ScoreDiagnostic]>,
}

impl TrackSnapshot {
    pub fn new(
        id: TrackId,
        name: impl Into<Arc<str>>,
        kind: TrackKind,
    ) -> Result<Self, FormatError> {
        let name = name.into();
        if name.trim().is_empty() {
            return Err(FormatError::EmptyField {
                field: "track.name",
            });
        }
        let default_score = (kind == TrackKind::Midi)
            .then(|| Arc::<str>::from(format!("scores/{id}.score")));
        let default_rack = Some(Arc::<str>::from(format!("racks/{id}.rack.toml")));
        Ok(Self {
            id,
            name,
            kind,
            gain_db: 0.0,
            pan: 0.0,
            mute: false,
            solo: false,
            hpf_hz: None,
            register_hint: None,
            score_file: default_score,
            rack_file: default_rack,
            sidechain: None,
            rack: None,
            clips: Arc::from([]),
            audio_clips: Arc::from([]),
            score_diagnostics: Arc::from([]),
        })
    }

    /// Returns `true` when `register_hint` declares `"percussion"` (drum kit pad mapping, exempt from tonal Scale-Lock).
    #[must_use]
    pub fn is_percussion(&self) -> bool {
        self.register_hint
            .as_ref()
            .is_some_and(|h| h.trim().eq_ignore_ascii_case("percussion"))
    }

    /// Returns the authored [`CoreRackSpec`] if present, or synthesizes [`CoreRackSpec::default_for_track`].
    #[must_use]
    pub fn resolved_rack(&self) -> Arc<CoreRackSpec> {
        match self.rack {
            Some(ref r) => Arc::clone(r),
            None => Arc::new(CoreRackSpec::default_for_track(
                self.kind,
                self.is_percussion(),
            )),
        }
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        if self.name.trim().is_empty() {
            return Err(FormatError::EmptyField {
                field: "track.name",
            });
        }
        validate_f32_range("track.gain_db", self.gain_db, MIN_GAIN_DB, MAX_GAIN_DB)?;
        validate_f32_range("track.pan", self.pan, -1.0, 1.0)?;
        if let Some(hz) = self.hpf_hz {
            validate_f32_range("track.hpf_hz", hz, MIN_HPF_HZ, MAX_HPF_HZ)?;
        }
        if let Some(ref sc) = self.sidechain {
            sc.validate()?;
            if sc.source_track_id == self.id {
                return Err(FormatError::SelfSidechain(self.id.to_string()));
            }
        }
        if let Some(ref rack) = self.rack {
            rack.validate()?;
        }
        if let Some(ref hint) = self.register_hint
            && hint.trim().is_empty()
        {
            return Err(FormatError::EmptyField {
                field: "track.register_hint",
            });
        }
        if let Some(ref sf) = self.score_file {
            validate_relative_isor_path(sf, "track.score_file")?;
        }
        if let Some(ref rf) = self.rack_file {
            validate_relative_isor_path(rf, "track.rack_file")?;
        }
        if !self.clips.is_empty() && self.kind != TrackKind::Midi {
            return Err(FormatError::NonMidiTrackClips {
                track_id: self.id.to_string(),
                kind: self.kind,
            });
        }
        let mut seen_clip_ids = std::collections::BTreeSet::new();
        for clip in self.clips.iter() {
            clip.validate()?;
            if !seen_clip_ids.insert(clip.id.clone()) {
                return Err(FormatError::DuplicateId {
                    kind: "ClipId",
                    id: clip.id.to_string(),
                });
            }
        }
        let mut sorted_clips: Vec<&Arc<CompiledMidiClip>> = self.clips.iter().collect();
        sorted_clips.sort_by_key(|c| c.bar_start);
        for pair in sorted_clips.windows(2) {
            if pair[0].end_bar_exclusive() > u64::from(pair[1].bar_start) {
                return Err(FormatError::OverlappingClips {
                    track_id: self.id.to_string(),
                    first: pair[0].id.to_string(),
                    second: pair[1].id.to_string(),
                    bar: pair[1].bar_start,
                });
            }
        }
        if !self.audio_clips.is_empty() && self.kind != TrackKind::Audio {
            return Err(FormatError::NonAudioTrackClips {
                track_id: self.id.to_string(),
                kind: self.kind,
            });
        }
        let mut seen_audio_clip_ids = std::collections::BTreeSet::new();
        for clip in self.audio_clips.iter() {
            clip.validate()?;
            if !seen_audio_clip_ids.insert(clip.id.clone()) {
                return Err(FormatError::DuplicateId {
                    kind: "ClipId",
                    id: clip.id.to_string(),
                });
            }
        }
        for diag in self.score_diagnostics.iter() {
            diag.validate()?;
        }
        Ok(())
    }
}

impl TryFrom<RawTrackSnapshot> for TrackSnapshot {
    type Error = FormatError;

    fn try_from(mut raw: RawTrackSnapshot) -> Result<Self, Self::Error> {
        raw.clips.sort_by(|a, b| a.bar_start.cmp(&b.bar_start).then_with(|| a.id.cmp(&b.id)));
        raw.audio_clips
            .sort_by(|a, b| a.start_tick.cmp(&b.start_tick).then_with(|| a.id.cmp(&b.id)));
        let arc_clips: Vec<Arc<CompiledMidiClip>> = raw.clips.into_iter().map(Arc::new).collect();
        let arc_audio_clips: Vec<Arc<AudioClipSnapshot>> =
            raw.audio_clips.into_iter().map(Arc::new).collect();
        let snap = Self {
            id: raw.id,
            name: raw.name,
            kind: raw.kind,
            gain_db: round_db_f32(raw.gain_db),
            pan: round_db_f32(raw.pan),
            mute: raw.mute,
            solo: raw.solo,
            hpf_hz: raw.hpf_hz.map(round_db_f32),
            register_hint: raw.register_hint,
            score_file: raw.score_file,
            rack_file: raw.rack_file,
            sidechain: raw.sidechain,
            rack: raw.rack.map(Arc::new),
            clips: Arc::from(arc_clips),
            audio_clips: Arc::from(arc_audio_clips),
            score_diagnostics: Arc::from(raw.score_diagnostics),
        };
        snap.validate()?;
        Ok(snap)
    }
}

/// Computes a deterministic stable topological execution order of track indices `[0..tracks.len())`
/// such that every `sidechain.source_track_id` appears strictly before any track tapping it.
///
/// Preserves the original session track order whenever unconstrained, and rejects self-sidechains,
/// dangling source tracks, duplicate `TrackId`s, and multi-hop sidechain cycles (`A -> B -> A`).
pub fn topological_sidechain_order(
    tracks: &[Arc<TrackSnapshot>],
) -> Result<Vec<usize>, FormatError> {
    let n = tracks.len();
    let mut id_to_idx: BTreeMap<&TrackId, usize> = BTreeMap::new();
    for (idx, trk) in tracks.iter().enumerate() {
        if id_to_idx.insert(&trk.id, idx).is_some() {
            return Err(FormatError::DuplicateId {
                kind: "TrackId",
                id: trk.id.to_string(),
            });
        }
    }

    let mut dep: Vec<Option<usize>> = Vec::with_capacity(n);
    for (idx, trk) in tracks.iter().enumerate() {
        if let Some(ref sc) = trk.sidechain {
            if sc.source_track_id == trk.id {
                return Err(FormatError::SelfSidechain(trk.id.to_string()));
            }
            let Some(&src_idx) = id_to_idx.get(&sc.source_track_id) else {
                return Err(FormatError::DanglingSidechain {
                    track_id: trk.id.to_string(),
                    source_track_id: sc.source_track_id.to_string(),
                });
            };
            let _ = idx;
            dep.push(Some(src_idx));
        } else {
            dep.push(None);
        }
    }

    // 0 = unvisited, 1 = active in current dependency walk, 2 = emitted
    let mut state = vec![0_u8; n];
    let mut order = Vec::with_capacity(n);
    let mut chain = Vec::new();

    for start in 0..n {
        if state[start] == 2 {
            continue;
        }
        chain.clear();
        let mut cur = start;
        loop {
            state[cur] = 1;
            chain.push(cur);
            match dep[cur] {
                None => break,
                Some(src) => {
                    if state[src] == 1 {
                        return Err(FormatError::CyclicSidechain {
                            track_id: tracks[cur].id.to_string(),
                            source_track_id: tracks[src].id.to_string(),
                        });
                    }
                    if state[src] == 2 {
                        break;
                    }
                    cur = src;
                }
            }
        }
        while let Some(emitted_idx) = chain.pop() {
            state[emitted_idx] = 2;
            order.push(emitted_idx);
        }
    }

    Ok(order)
}

/// Returns all candidate `TrackId`s in `tracks` (in session order) that can legally feed
/// `target_track_id`'s sidechain input without causing a self-sidechain or multi-hop cycle.
#[must_use]
pub fn valid_sidechain_sources(
    tracks: &[Arc<TrackSnapshot>],
    target_track_id: &TrackId,
) -> Vec<TrackId> {
    let Some(target_idx) = tracks.iter().position(|t| t.id == *target_track_id) else {
        return Vec::new();
    };

    let mut trial = tracks.to_vec();
    let base_target = (*tracks[target_idx]).clone();
    let mut valid = Vec::new();

    for (cand_idx, cand) in tracks.iter().enumerate() {
        if cand_idx == target_idx || cand.id == *target_track_id {
            continue;
        }
        let mut mutated = base_target.clone();
        mutated.sidechain = Some(SidechainRoute {
            source_track_id: cand.id.clone(),
            amount_db: -3.5,
            release_ms: 140.0,
        });
        trial[target_idx] = Arc::new(mutated);
        if topological_sidechain_order(&trial).is_ok() {
            valid.push(cand.id.clone());
        }
    }

    valid
}

#[derive(Clone, Debug, Deserialize)]
struct RawMusicalDiffSummary {
    base_revision: RevisionId,
    preview_revision: RevisionId,
    summary: Arc<str>,
    #[serde(default)]
    integrated_lufs: Option<f32>,
    #[serde(default)]
    true_peak_dbtp: Option<f32>,
    clipped_samples: u64,
}

/// Acoustic & structural summary displayed on the Sticky Musical Diff A/B Bar.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawMusicalDiffSummary")]
pub struct MusicalDiffSummary {
    pub base_revision: RevisionId,
    pub preview_revision: RevisionId,
    pub summary: Arc<str>,
    pub integrated_lufs: Option<f32>,
    pub true_peak_dbtp: Option<f32>,
    pub clipped_samples: u64,
}

impl MusicalDiffSummary {
    pub fn validate(&self) -> Result<(), FormatError> {
        if self.summary.trim().is_empty() {
            return Err(FormatError::EmptyField {
                field: "diff.summary",
            });
        }
        if let Some(lufs) = self.integrated_lufs {
            validate_f32_range("diff.integrated_lufs", lufs, -200.0, 48.0)?;
        }
        if let Some(tp) = self.true_peak_dbtp {
            validate_f32_range("diff.true_peak_dbtp", tp, -200.0, 48.0)?;
        }
        Ok(())
    }
}

impl TryFrom<RawMusicalDiffSummary> for MusicalDiffSummary {
    type Error = FormatError;

    fn try_from(raw: RawMusicalDiffSummary) -> Result<Self, Self::Error> {
        let diff = Self {
            base_revision: raw.base_revision,
            preview_revision: raw.preview_revision,
            summary: raw.summary,
            integrated_lufs: raw.integrated_lufs.map(round_db_f32),
            true_peak_dbtp: raw.true_peak_dbtp.map(round_db_f32),
            clipped_samples: raw.clipped_samples,
        };
        diff.validate()?;
        Ok(diff)
    }
}

/// Structural-sharing (`O(1)` clone) immutable state snapshot published from Backend to GPUI.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionViewSnapshot {
    pub revision_id: RevisionId,
    pub active_ab_slot: AbSlot,
    pub has_pending_preview: bool,
    pub can_undo: bool,
    pub can_redo: bool,
    pub transport: TransportMeta,
    pub master: MasterBusSnapshot,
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
            can_undo: false,
            can_redo: false,
            transport: TransportMeta::default(),
            master: MasterBusSnapshot::default(),
            sections: Arc::from([]),
            chords: Arc::from([]),
            tracks: Arc::from([]),
            pending_diff: None,
        }
    }
}
