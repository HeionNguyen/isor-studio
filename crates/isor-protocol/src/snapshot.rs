use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use isor_core::{
    BarBeat, CoreError, DEFAULT_BPM, DEFAULT_PPQ, MAX_BPM, MAX_PPQ, MIN_BPM, RevisionId, Scale,
    SectionId, TimeSignature, TrackId,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::format::{
    FormatError, MAX_CEILING_DBTP, MAX_GAIN_DB, MAX_HPF_HZ, MAX_RELEASE_MS, MAX_SIDECHAIN_DB,
    MIN_CEILING_DBTP, MIN_GAIN_DB, MIN_HPF_HZ, MIN_RELEASE_MS, MIN_SIDECHAIN_DB,
    TRUE_PEAK_WARNING_THRESHOLD_DBTP, round_bpm, round_db_f32, round_norm_f64, validate_f32_range,
    validate_f64_range, validate_relative_isor_path,
};
use crate::media::AudioClipSnapshot;
use crate::rack::{CoreRackSpec, MAX_RACK_PARAM_VALUE, MIN_RACK_PARAM_VALUE};
use crate::score::{CompiledMidiClip, ScoreDiagnostic};

/// Conversion trait allowing optional text builders (such as `.with_energy_hint(...)`)
/// to accept either bare strings (`"high"`) or `Option<String>` / `Option<&str>` / `Option<Arc<str>>`.
pub trait IntoOptionalText {
    fn into_optional_text(self) -> Option<String>;
}

impl IntoOptionalText for &str {
    fn into_optional_text(self) -> Option<String> {
        Some(self.to_owned())
    }
}

impl IntoOptionalText for String {
    fn into_optional_text(self) -> Option<String> {
        Some(self)
    }
}

impl IntoOptionalText for &String {
    fn into_optional_text(self) -> Option<String> {
        Some(self.clone())
    }
}

impl IntoOptionalText for Arc<str> {
    fn into_optional_text(self) -> Option<String> {
        Some(self.to_string())
    }
}

impl IntoOptionalText for &Arc<str> {
    fn into_optional_text(self) -> Option<String> {
        Some(self.to_string())
    }
}

impl IntoOptionalText for Option<&str> {
    fn into_optional_text(self) -> Option<String> {
        self.map(str::to_owned)
    }
}

impl IntoOptionalText for Option<String> {
    fn into_optional_text(self) -> Option<String> {
        self
    }
}

impl IntoOptionalText for Option<&String> {
    fn into_optional_text(self) -> Option<String> {
        self.cloned()
    }
}

impl IntoOptionalText for Option<Arc<str>> {
    fn into_optional_text(self) -> Option<String> {
        self.map(|s| s.to_string())
    }
}

impl IntoOptionalText for Option<&Arc<str>> {
    fn into_optional_text(self) -> Option<String> {
        self.map(|s| s.to_string())
    }
}

/// Active playback/view slot during non-destructive Musical Diff comparison.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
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

#[derive(Copy, Clone, Debug, Deserialize, JsonSchema)]
struct RawLoopRange {
    #[schemars(range(min = 1))]
    start_bar: u32,
    #[schemars(range(min = 2))]
    end_bar: u32,
    enabled: bool,
}

/// Inclusive-start / exclusive-end bar loop region (`start_bar >= 1`, `start_bar < end_bar`).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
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

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawSidechainRoute {
    source_track_id: TrackId,
    #[schemars(range(min = -60.0, max = 24.0))]
    amount_db: f32,
    #[schemars(range(min = 1.0, max = 5000.0))]
    release_ms: f32,
}

/// Mixer strip external sidechain ducking route.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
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

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawSendRoute {
    bus_track_id: TrackId,
    #[schemars(range(min = -96.0, max = 24.0))]
    level_db: f32,
    #[serde(default)]
    pre_fader: bool,
}

/// Mixer auxiliary/bus send route on a track strip.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawSendRoute")]
pub struct SendRoute {
    pub bus_track_id: TrackId,
    pub level_db: f32,
    pub pre_fader: bool,
}

impl SendRoute {
    pub fn new(bus_track_id: TrackId, level_db: f32, pre_fader: bool) -> Result<Self, FormatError> {
        validate_f32_range("send.level_db", level_db, MIN_GAIN_DB, MAX_GAIN_DB)?;
        Ok(Self {
            bus_track_id,
            level_db: round_db_f32(level_db),
            pre_fader,
        })
    }

    pub fn new_for_source(
        source_track_id: &TrackId,
        bus_track_id: TrackId,
        level_db: f32,
        pre_fader: bool,
    ) -> Result<Self, FormatError> {
        let route = Self::new(bus_track_id, level_db, pre_fader)?;
        route.validate_for_track(source_track_id)?;
        Ok(route)
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        let _ = Self::new(self.bus_track_id.clone(), self.level_db, self.pre_fader)?;
        Ok(())
    }

    pub fn validate_for_track(&self, source_track_id: &TrackId) -> Result<(), FormatError> {
        self.validate()?;
        if self.bus_track_id == *source_track_id {
            return Err(FormatError::SelfSend(source_track_id.to_string()));
        }
        Ok(())
    }
}

impl TryFrom<RawSendRoute> for SendRoute {
    type Error = FormatError;

    fn try_from(raw: RawSendRoute) -> Result<Self, Self::Error> {
        Self::new(raw.bus_track_id, raw.level_db, raw.pre_fader)
    }
}

/// Interpolation shape between consecutive mixer/parameter automation points.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AutomationCurveShape {
    Step,
    #[default]
    Linear,
    Smooth,
}

#[derive(Copy, Clone, Debug, Deserialize, JsonSchema)]
struct RawAutomationPointSpec {
    #[schemars(range(min = 1))]
    bar: u32,
    #[schemars(range(min = 1, max = 32))]
    beat: u8,
    #[serde(default)]
    tick: u32,
    value: f64,
    #[serde(default)]
    shape: AutomationCurveShape,
}

/// Validated 1-indexed musical automation breakpoint (`bar >= 1`, `beat >= 1`, finite `value`).
#[derive(Copy, Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawAutomationPointSpec")]
pub struct AutomationPointSpec {
    pub bar: u32,
    pub beat: u8,
    pub tick: u32,
    pub value: f64,
    pub shape: AutomationCurveShape,
}

impl AutomationPointSpec {
    pub fn new(
        bar: u32,
        beat: u8,
        tick: u32,
        value: f64,
        shape: AutomationCurveShape,
    ) -> Result<Self, FormatError> {
        if bar == 0 {
            return Err(FormatError::OutOfRange {
                field: "automation.point.bar",
                value: 0.0,
                min: 1.0,
                max: f64::from(u32::MAX),
            });
        }
        if beat == 0 || beat > 32 {
            return Err(FormatError::OutOfRange {
                field: "automation.point.beat",
                value: f64::from(beat),
                min: 1.0,
                max: 32.0,
            });
        }
        let max_tick = MAX_PPQ.saturating_mul(4);
        if tick >= max_tick {
            return Err(FormatError::OutOfRange {
                field: "automation.point.tick",
                value: f64::from(tick),
                min: 0.0,
                max: f64::from(max_tick.saturating_sub(1)),
            });
        }
        validate_f64_range(
            "automation.point.value",
            value,
            MIN_RACK_PARAM_VALUE,
            MAX_RACK_PARAM_VALUE,
        )?;
        Ok(Self {
            bar,
            beat,
            tick,
            value: round_norm_f64(value),
            shape,
        })
    }

    #[must_use]
    pub const fn position(&self) -> BarBeat {
        BarBeat::new(self.bar, self.beat, self.tick)
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        let _ = Self::new(self.bar, self.beat, self.tick, self.value, self.shape)?;
        Ok(())
    }
}

impl TryFrom<RawAutomationPointSpec> for AutomationPointSpec {
    type Error = FormatError;

    fn try_from(raw: RawAutomationPointSpec) -> Result<Self, Self::Error> {
        Self::new(raw.bar, raw.beat, raw.tick, raw.value, raw.shape)
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawAutomationLaneSnapshot {
    target_param: Arc<str>,
    points: Vec<AutomationPointSpec>,
}

/// Validated parameter automation lane attached to a track strip.
///
/// `target_param` (scalar) precedes `points` (array of tables) so TOML output never fails with `ValueAfterTable`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawAutomationLaneSnapshot")]
pub struct AutomationLaneSnapshot {
    pub target_param: Arc<str>,
    pub points: Arc<[AutomationPointSpec]>,
}

impl AutomationLaneSnapshot {
    pub fn new(
        target_param: impl Into<Arc<str>>,
        mut points: Vec<AutomationPointSpec>,
    ) -> Result<Self, FormatError> {
        let raw_param = target_param.into();
        let trimmed = raw_param.trim();
        if trimmed.is_empty() {
            return Err(FormatError::EmptyField {
                field: "automation.target_param",
            });
        }
        if points.is_empty() {
            return Err(FormatError::EmptyField {
                field: "automation.points",
            });
        }
        let mut seen_positions = BTreeSet::new();
        for pt in &points {
            pt.validate()?;
            let pos = pt.position();
            if !seen_positions.insert(pos) {
                return Err(FormatError::DuplicateId {
                    kind: "AutomationPointPosition",
                    id: pos.to_string(),
                });
            }
        }
        points.sort_by_key(AutomationPointSpec::position);
        let normalized_param = if trimmed.len() == raw_param.len() {
            raw_param
        } else {
            Arc::from(trimmed)
        };
        Ok(Self {
            target_param: normalized_param,
            points: Arc::from(points),
        })
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        let _ = Self::new(Arc::clone(&self.target_param), self.points.to_vec())?;
        Ok(())
    }
}

impl TryFrom<RawAutomationLaneSnapshot> for AutomationLaneSnapshot {
    type Error = FormatError;

    fn try_from(raw: RawAutomationLaneSnapshot) -> Result<Self, Self::Error> {
        Self::new(raw.target_param, raw.points)
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawSongSection {
    id: SectionId,
    name: Arc<str>,
    #[schemars(range(min = 1))]
    bar_start: u32,
    #[schemars(range(min = 1))]
    length_bars: u32,
    color: Arc<str>,
    #[serde(default)]
    energy_hint: Option<Arc<str>>,
}

/// Song-Block arrangement section (`Intro`, `Verse`, `Chorus`, etc.).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawSongSection")]
pub struct SongSection {
    pub id: SectionId,
    pub name: Arc<str>,
    pub bar_start: u32,
    pub length_bars: u32,
    pub color: Arc<str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub energy_hint: Option<Arc<str>>,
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
            energy_hint: None,
        })
    }

    pub fn with_energy_hint(
        mut self,
        energy_hint: impl IntoOptionalText,
    ) -> Result<Self, FormatError> {
        match energy_hint.into_optional_text() {
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return Err(FormatError::EmptyField {
                        field: "section.energy_hint",
                    });
                }
                self.energy_hint = Some(Arc::from(trimmed));
            }
            None => {
                self.energy_hint = None;
            }
        }
        Ok(self)
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        let mut checked = Self::new(
            self.id.clone(),
            Arc::clone(&self.name),
            self.bar_start,
            self.length_bars,
            Arc::clone(&self.color),
        )?;
        if let Some(ref hint) = self.energy_hint {
            checked = checked.with_energy_hint(Arc::clone(hint))?;
        }
        let _ = checked;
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
        let sec = Self::new(raw.id, raw.name, raw.bar_start, raw.length_bars, raw.color)?;
        sec.with_energy_hint(raw.energy_hint)
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawChordEvent {
    position: BarBeat,
    symbol: Arc<str>,
}

/// Global chord track event (`<bar>.<beat>: <ChordSymbol>`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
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
                let tick_parsed: u32 = tk.parse().map_err(|_| FormatError::InvalidChordEvent {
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
            format!(
                "{}.{}: {}",
                self.position.bar, self.position.beat, self.symbol
            )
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
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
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
    sends: Vec<SendRoute>,
    #[serde(default)]
    automation_lanes: Vec<AutomationLaneSnapshot>,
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
/// Scalar fields precede nested tables (`sidechain`, `sends`, `automation_lanes`, `rack`, `clips`,
/// `audio_clips`, `score_diagnostics`) so `toml::to_string_pretty` always serializes without `ValueAfterTable`.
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
    #[serde(default, skip_serializing_if = "is_empty_arc_slice")]
    pub sends: Arc<[SendRoute]>,
    #[serde(default, skip_serializing_if = "is_empty_arc_slice")]
    pub automation_lanes: Arc<[AutomationLaneSnapshot]>,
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
        let default_score =
            (kind == TrackKind::Midi).then(|| Arc::<str>::from(format!("scores/{id}.score")));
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
            sends: Arc::from([]),
            automation_lanes: Arc::from([]),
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
        let mut seen_send_buses = BTreeSet::new();
        for send in self.sends.iter() {
            send.validate_for_track(&self.id)?;
            if !seen_send_buses.insert(send.bus_track_id.clone()) {
                return Err(FormatError::DuplicateId {
                    kind: "SendRoute.bus_track_id",
                    id: send.bus_track_id.to_string(),
                });
            }
        }
        let mut seen_auto_params = BTreeSet::new();
        for lane in self.automation_lanes.iter() {
            lane.validate()?;
            if !seen_auto_params.insert(lane.target_param.to_string()) {
                return Err(FormatError::DuplicateId {
                    kind: "AutomationLane.target_param",
                    id: lane.target_param.to_string(),
                });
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
        raw.clips
            .sort_by(|a, b| a.bar_start.cmp(&b.bar_start).then_with(|| a.id.cmp(&b.id)));
        raw.audio_clips.sort_by(|a, b| {
            a.start_tick
                .cmp(&b.start_tick)
                .then_with(|| a.id.cmp(&b.id))
        });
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
            sends: Arc::from(raw.sends),
            automation_lanes: Arc::from(raw.automation_lanes),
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

fn dedup_track_ids(ids: Vec<TrackId>) -> Vec<TrackId> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        if seen.insert(id.clone()) {
            out.push(id);
        }
    }
    out
}

fn normalize_optional_summary(summary: Option<Arc<str>>) -> Option<Arc<str>> {
    summary.and_then(|raw| {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            None
        } else if trimmed.len() == raw.len() {
            Some(raw)
        } else {
            Some(Arc::from(trimmed))
        }
    })
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
struct RawPreviewAcousticUpdate {
    #[serde(default)]
    integrated_lufs: Option<f32>,
    #[serde(default)]
    true_peak_dbtp: Option<f32>,
    #[serde(default)]
    clipped_samples: u64,
    #[serde(default)]
    base_integrated_lufs: Option<f32>,
    #[serde(default)]
    base_true_peak_dbtp: Option<f32>,
    #[serde(default)]
    low_end_masking_count: u32,
    #[serde(default)]
    low_end_masking_summary: Option<Arc<str>>,
    #[serde(default)]
    clipping_tracks: Vec<TrackId>,
    #[serde(default)]
    masking_tracks: Vec<TrackId>,
}

/// Validated A/B acoustic comparison update applied atomically to a pending preview branch.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawPreviewAcousticUpdate")]
pub struct PreviewAcousticUpdate {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integrated_lufs: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub true_peak_dbtp: Option<f32>,
    #[serde(default)]
    pub clipped_samples: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_integrated_lufs: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_true_peak_dbtp: Option<f32>,
    #[serde(default)]
    pub low_end_masking_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub low_end_masking_summary: Option<Arc<str>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub clipping_tracks: Vec<TrackId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub masking_tracks: Vec<TrackId>,
}

impl PreviewAcousticUpdate {
    pub fn validate(&self) -> Result<(), FormatError> {
        if let Some(lufs) = self.integrated_lufs {
            validate_f32_range("diff.integrated_lufs", lufs, -200.0, 48.0)?;
        }
        if let Some(tp) = self.true_peak_dbtp {
            validate_f32_range("diff.true_peak_dbtp", tp, -200.0, 48.0)?;
        }
        if let Some(base_lufs) = self.base_integrated_lufs {
            validate_f32_range("diff.base_integrated_lufs", base_lufs, -200.0, 48.0)?;
        }
        if let Some(base_tp) = self.base_true_peak_dbtp {
            validate_f32_range("diff.base_true_peak_dbtp", base_tp, -200.0, 48.0)?;
        }
        Ok(())
    }

    /// Validates and canonicalizes all numeric fields, trimming optional summary text and
    /// deduplicating track ID lists in deterministic order.
    pub fn normalized(self) -> Result<Self, FormatError> {
        self.validate()?;
        Ok(Self {
            integrated_lufs: self.integrated_lufs.map(round_db_f32),
            true_peak_dbtp: self.true_peak_dbtp.map(round_db_f32),
            clipped_samples: self.clipped_samples,
            base_integrated_lufs: self.base_integrated_lufs.map(round_db_f32),
            base_true_peak_dbtp: self.base_true_peak_dbtp.map(round_db_f32),
            low_end_masking_count: self.low_end_masking_count,
            low_end_masking_summary: normalize_optional_summary(self.low_end_masking_summary),
            clipping_tracks: dedup_track_ids(self.clipping_tracks),
            masking_tracks: dedup_track_ids(self.masking_tracks),
        })
    }

    #[must_use]
    pub fn from_diff_summary(diff: &MusicalDiffSummary) -> Self {
        Self {
            integrated_lufs: diff.integrated_lufs,
            true_peak_dbtp: diff.true_peak_dbtp,
            clipped_samples: diff.clipped_samples,
            base_integrated_lufs: diff.base_integrated_lufs,
            base_true_peak_dbtp: diff.base_true_peak_dbtp,
            low_end_masking_count: diff.low_end_masking_count,
            low_end_masking_summary: diff.low_end_masking_summary.clone(),
            clipping_tracks: diff.clipping_tracks.clone(),
            masking_tracks: diff.masking_tracks.clone(),
        }
    }
}

impl TryFrom<RawPreviewAcousticUpdate> for PreviewAcousticUpdate {
    type Error = FormatError;

    fn try_from(raw: RawPreviewAcousticUpdate) -> Result<Self, Self::Error> {
        Self {
            integrated_lufs: raw.integrated_lufs,
            true_peak_dbtp: raw.true_peak_dbtp,
            clipped_samples: raw.clipped_samples,
            base_integrated_lufs: raw.base_integrated_lufs,
            base_true_peak_dbtp: raw.base_true_peak_dbtp,
            low_end_masking_count: raw.low_end_masking_count,
            low_end_masking_summary: raw.low_end_masking_summary,
            clipping_tracks: raw.clipping_tracks,
            masking_tracks: raw.masking_tracks,
        }
        .normalized()
    }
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
    #[serde(default)]
    clipped_samples: u64,
    #[serde(default)]
    base_integrated_lufs: Option<f32>,
    #[serde(default)]
    base_true_peak_dbtp: Option<f32>,
    #[serde(default)]
    low_end_masking_count: u32,
    #[serde(default)]
    low_end_masking_summary: Option<Arc<str>>,
    #[serde(default)]
    clipping_tracks: Vec<TrackId>,
    #[serde(default)]
    masking_tracks: Vec<TrackId>,
}

/// Acoustic & structural summary displayed on the Sticky Musical Diff A/B Bar and Mixer Console.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawMusicalDiffSummary")]
pub struct MusicalDiffSummary {
    pub base_revision: RevisionId,
    pub preview_revision: RevisionId,
    pub summary: Arc<str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integrated_lufs: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub true_peak_dbtp: Option<f32>,
    #[serde(default)]
    pub clipped_samples: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_integrated_lufs: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_true_peak_dbtp: Option<f32>,
    #[serde(default)]
    pub low_end_masking_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub low_end_masking_summary: Option<Arc<str>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub clipping_tracks: Vec<TrackId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub masking_tracks: Vec<TrackId>,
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
        if let Some(base_lufs) = self.base_integrated_lufs {
            validate_f32_range("diff.base_integrated_lufs", base_lufs, -200.0, 48.0)?;
        }
        if let Some(base_tp) = self.base_true_peak_dbtp {
            validate_f32_range("diff.base_true_peak_dbtp", base_tp, -200.0, 48.0)?;
        }
        Ok(())
    }

    /// Loudness change (`Preview B - Original A`) in Loudness Units (`LU`), rounded to `0.1`.
    #[must_use]
    pub fn lufs_delta(&self) -> Option<f32> {
        match (self.integrated_lufs, self.base_integrated_lufs) {
            (Some(preview), Some(base)) => Some(round_db_f32(preview - base)),
            _ => None,
        }
    }

    /// True-peak change (`Preview B - Original A`) in `dB`, rounded to `0.1`.
    #[must_use]
    pub fn true_peak_delta_dbtp(&self) -> Option<f32> {
        match (self.true_peak_dbtp, self.base_true_peak_dbtp) {
            (Some(preview), Some(base)) => Some(round_db_f32(preview - base)),
            _ => None,
        }
    }

    /// Returns `true` when master samples clipped, true peak exceeds `-0.3 dBTP`, or any track is flagged clipping.
    #[must_use]
    pub fn has_peak_warning(&self) -> bool {
        self.clipped_samples > 0
            || self
                .true_peak_dbtp
                .is_some_and(|tp| tp > TRUE_PEAK_WARNING_THRESHOLD_DBTP)
            || !self.clipping_tracks.is_empty()
    }

    /// Returns `true` when master bus samples clipped or master true peak exceeds `-0.3 dBTP`.
    #[must_use]
    pub fn has_master_peak_warning(&self) -> bool {
        self.clipped_samples > 0
            || self
                .true_peak_dbtp
                .is_some_and(|tp| tp > TRUE_PEAK_WARNING_THRESHOLD_DBTP)
    }

    /// Returns `true` when one or more low-end masking alerts (`40..=160 Hz`) are active.
    #[must_use]
    pub fn has_low_end_masking(&self) -> bool {
        self.low_end_masking_count > 0 || !self.masking_tracks.is_empty()
    }

    /// Returns `true` if `track_id` is flagged as clipping in the latest preview acoustic report.
    #[must_use]
    pub fn is_track_clipping(&self, track_id: &TrackId) -> bool {
        self.clipping_tracks.iter().any(|id| id == track_id)
    }

    /// Returns `true` if `track_id` participates in an active low-end masking alert (`40..=160 Hz`).
    #[must_use]
    pub fn is_track_masking(&self, track_id: &TrackId) -> bool {
        self.masking_tracks.iter().any(|id| id == track_id)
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
            base_integrated_lufs: raw.base_integrated_lufs.map(round_db_f32),
            base_true_peak_dbtp: raw.base_true_peak_dbtp.map(round_db_f32),
            low_end_masking_count: raw.low_end_masking_count,
            low_end_masking_summary: normalize_optional_summary(raw.low_end_masking_summary),
            clipping_tracks: dedup_track_ids(raw.clipping_tracks),
            masking_tracks: dedup_track_ids(raw.masking_tracks),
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
