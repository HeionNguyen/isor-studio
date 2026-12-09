use std::collections::BTreeSet;
use std::fmt;
use std::sync::Arc;

use isor_core::{ClipId, CoreError, DEFAULT_PPQ, MAX_PPQ, NoteId, Pitch, Tick, TimeSignature};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::format::{FormatError, round_db_f32, round_norm_f32, validate_f32_range};

/// Minimum valid Note-On MIDI velocity (`0` is reserved for MIDI Note-Off).
pub const MIN_MIDI_VELOCITY: u8 = 1;
/// Maximum 7-bit MIDI velocity (`127`).
pub const MAX_MIDI_VELOCITY: u8 = 127;
/// Default authored Piano Roll note velocity (`96`).
pub const DEFAULT_MIDI_VELOCITY: u8 = 96;

/// Upper bound on humanize timing jitter in milliseconds (`0.0..=100.0 ms`).
pub const MAX_TIMING_JITTER_MS: f32 = 100.0;
/// Upper bound on humanize velocity jitter in percent (`0.0..=100.0 %`).
pub const MAX_VELOCITY_JITTER_PCT: f32 = 100.0;
/// Upper bound on chord strum roll offset per note in milliseconds (`0.0..=250.0 ms`).
pub const MAX_STRUM_MS: f32 = 250.0;

/// Canonical `IsorScore v1` file header directive (`docs/04-ISOR-FORMAT-AND-SCORE-DSL.md` §3.2).
pub const ISOR_SCORE_V1_HEADER: &str = "@isor-score v1";

pub(crate) fn validate_midi_velocity(velocity: u8) -> Result<u8, FormatError> {
    if !(MIN_MIDI_VELOCITY..=MAX_MIDI_VELOCITY).contains(&velocity) {
        return Err(FormatError::InvalidMidiVelocity(velocity));
    }
    Ok(velocity)
}

/// Severity level of an `IsorScore` compiler or Scale-Lock diagnostic.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScoreDiagnosticSeverity {
    Warning,
    Error,
}

/// Machine-readable diagnostic category for UI badges and `@composer` closed-loop repair.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScoreDiagnosticKind {
    Syntax,
    UnsupportedHeader,
    InvalidSpan,
    InvalidPitch,
    InvalidVelocity,
    InvalidGrooveOrHumanize,
    ScaleLockOutOfKey,
}

fn default_span_length() -> u32 {
    1
}

#[derive(Copy, Clone, Debug, Deserialize)]
struct RawScoreSpan {
    line: u32,
    column: u32,
    #[serde(default = "default_span_length")]
    length: u32,
}

/// Validated 1-indexed line/column span inside a `.score` source document (`line >= 1`, `column >= 1`, `length >= 1`).
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "RawScoreSpan")]
pub struct ScoreSpan {
    pub line: u32,
    pub column: u32,
    pub length: u32,
}

impl ScoreSpan {
    pub const fn new(line: u32, column: u32, length: u32) -> Result<Self, FormatError> {
        if line == 0 || column == 0 || length == 0 {
            return Err(FormatError::InvalidScoreSpan {
                line,
                column,
                length,
            });
        }
        Ok(Self {
            line,
            column,
            length,
        })
    }

    pub const fn point(line: u32, column: u32) -> Result<Self, FormatError> {
        Self::new(line, column, 1)
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        let _ = Self::new(self.line, self.column, self.length)?;
        Ok(())
    }

    #[must_use]
    pub const fn end_column_exclusive(self) -> u64 {
        (self.column as u64).saturating_add(self.length as u64)
    }
}

impl fmt::Display for ScoreSpan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.line, self.column)
    }
}

impl TryFrom<RawScoreSpan> for ScoreSpan {
    type Error = FormatError;

    fn try_from(raw: RawScoreSpan) -> Result<Self, Self::Error> {
        Self::new(raw.line, raw.column, raw.length)
    }
}

#[derive(Clone, Debug, Deserialize)]
struct RawScoreDiagnostic {
    severity: ScoreDiagnosticSeverity,
    kind: ScoreDiagnosticKind,
    #[serde(default)]
    clip_id: Option<ClipId>,
    message: Arc<str>,
    #[serde(default)]
    suggested_pitch: Option<Pitch>,
    span: ScoreSpan,
}

/// Structured compiler error or Scale-Lock warning with 1-indexed source coordinates and repair hint.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawScoreDiagnostic")]
pub struct ScoreDiagnostic {
    pub severity: ScoreDiagnosticSeverity,
    pub kind: ScoreDiagnosticKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clip_id: Option<ClipId>,
    pub message: Arc<str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested_pitch: Option<Pitch>,
    pub span: ScoreSpan,
}

impl ScoreDiagnostic {
    pub fn new(
        severity: ScoreDiagnosticSeverity,
        kind: ScoreDiagnosticKind,
        span: ScoreSpan,
        clip_id: Option<ClipId>,
        message: impl Into<Arc<str>>,
        suggested_pitch: Option<Pitch>,
    ) -> Result<Self, FormatError> {
        span.validate()?;
        let raw_msg = message.into();
        let trimmed = raw_msg.trim();
        if trimmed.is_empty() {
            return Err(FormatError::EmptyField {
                field: "score_diagnostic.message",
            });
        }
        let normalized_msg: Arc<str> = if trimmed.len() == raw_msg.len() {
            raw_msg
        } else {
            Arc::from(trimmed)
        };
        Ok(Self {
            severity,
            kind,
            clip_id,
            message: normalized_msg,
            suggested_pitch,
            span,
        })
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        let _ = Self::new(
            self.severity,
            self.kind,
            self.span,
            self.clip_id.clone(),
            Arc::clone(&self.message),
            self.suggested_pitch,
        )?;
        Ok(())
    }
}

impl fmt::Display for ScoreDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{:?} @ {}] {}", self.severity, self.span, self.message)
    }
}

impl TryFrom<RawScoreDiagnostic> for ScoreDiagnostic {
    type Error = FormatError;

    fn try_from(raw: RawScoreDiagnostic) -> Result<Self, Self::Error> {
        Self::new(
            raw.severity,
            raw.kind,
            raw.span,
            raw.clip_id,
            raw.message,
            raw.suggested_pitch,
        )
    }
}

/// Authoring paradigm of an `IsorScore v1` clip (`docs/04-ISOR-FORMAT-AND-SCORE-DSL.md` §3.1).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScoreClipMode {
    Grid,
    Voicing,
    #[default]
    Notes,
}

/// Step-grid resolution for `grid` percussion clips and Piano Roll snap quantization.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GridResolution {
    Eighth,
    #[default]
    Sixteenth,
    ThirtySecond,
}

impl GridResolution {
    #[must_use]
    pub const fn denominator(self) -> u8 {
        match self {
            Self::Eighth => 8,
            Self::Sixteenth => 16,
            Self::ThirtySecond => 32,
        }
    }

    #[must_use]
    pub const fn as_ratio_str(self) -> &'static str {
        match self {
            Self::Eighth => "1/8",
            Self::Sixteenth => "1/16",
            Self::ThirtySecond => "1/32",
        }
    }

    pub fn parse_ratio(raw: &str) -> Result<Self, FormatError> {
        match raw.trim() {
            "1/8" => Ok(Self::Eighth),
            "1/16" => Ok(Self::Sixteenth),
            "1/32" => Ok(Self::ThirtySecond),
            _ => Err(FormatError::OutOfRange {
                field: "grid_resolution",
                value: 0.0,
                min: 8.0,
                max: 32.0,
            }),
        }
    }

    /// Exact ticks per grid step at `ppq` ticks per quarter note (`960 PPQ` -> `1/16 = 240` ticks).
    #[must_use]
    pub const fn step_ticks(self, ppq: u32) -> u64 {
        ((ppq as u64).saturating_mul(4)) / (self.denominator() as u64)
    }
}

fn default_humanize_amount() -> f32 {
    1.0
}

#[derive(Copy, Clone, Debug, Deserialize, JsonSchema)]
struct RawHumanizeSpec {
    #[serde(default)]
    #[schemars(range(min = 0.0, max = 100.0))]
    timing_ms: f32,
    #[serde(default)]
    #[schemars(range(min = 0.0, max = 100.0))]
    velocity_pct: f32,
    #[serde(default)]
    #[schemars(range(min = 0.0, max = 250.0))]
    strum_ms: f32,
    #[serde(default = "default_humanize_amount")]
    #[schemars(range(min = 0.0, max = 1.0))]
    amount: f32,
    #[serde(default)]
    seed: u64,
}

/// Deterministic `ChaCha8Rng` humanization & chord-strum configuration (`docs/04` §3.3).
///
/// `amount` (`0.0..=1.0`) scales Groove pocket, Strum roll, and ChaCha8 timing/velocity jitter
/// directly from the Piano Roll `Groove / Humanize %` slider without mutating authored note ticks.
#[derive(Copy, Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawHumanizeSpec")]
pub struct HumanizeSpec {
    pub timing_ms: f32,
    pub velocity_pct: f32,
    pub strum_ms: f32,
    pub amount: f32,
    pub seed: u64,
}

impl HumanizeSpec {
    pub fn new(
        timing_ms: f32,
        velocity_pct: f32,
        strum_ms: f32,
        amount: f32,
        seed: u64,
    ) -> Result<Self, FormatError> {
        validate_f32_range("humanize.timing_ms", timing_ms, 0.0, MAX_TIMING_JITTER_MS)?;
        validate_f32_range(
            "humanize.velocity_pct",
            velocity_pct,
            0.0,
            MAX_VELOCITY_JITTER_PCT,
        )?;
        validate_f32_range("humanize.strum_ms", strum_ms, 0.0, MAX_STRUM_MS)?;
        validate_f32_range("humanize.amount", amount, 0.0, 1.0)?;
        Ok(Self {
            timing_ms: round_db_f32(timing_ms),
            velocity_pct: round_db_f32(velocity_pct),
            strum_ms: round_db_f32(strum_ms),
            amount: round_norm_f32(amount),
            seed,
        })
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        let _ = Self::new(
            self.timing_ms,
            self.velocity_pct,
            self.strum_ms,
            self.amount,
            self.seed,
        )?;
        Ok(())
    }
}

impl Default for HumanizeSpec {
    fn default() -> Self {
        Self {
            timing_ms: 0.0,
            velocity_pct: 0.0,
            strum_ms: 0.0,
            amount: 1.0,
            seed: 0,
        }
    }
}

impl TryFrom<RawHumanizeSpec> for HumanizeSpec {
    type Error = FormatError;

    fn try_from(raw: RawHumanizeSpec) -> Result<Self, Self::Error> {
        Self::new(
            raw.timing_ms,
            raw.velocity_pct,
            raw.strum_ms,
            raw.amount,
            raw.seed,
        )
    }
}

#[derive(Copy, Clone, Debug, Deserialize)]
struct RawCompiledMidiNote {
    id: NoteId,
    pitch: Pitch,
    start_tick: Tick,
    duration_ticks: u64,
    velocity: u8,
    #[serde(default)]
    authored_start_tick: Option<Tick>,
    #[serde(default)]
    authored_velocity: Option<u8>,
}

/// Validated compiled MIDI note inside a [`CompiledMidiClip`] (`960 PPQ` clip-relative ticks).
///
/// Preserves both compiled playback values (`start_tick`, `velocity`) and un-humanized symbolic
/// coordinates (`authored_start_tick`, `authored_velocity`) so Piano Roll editing and `Groove / Humanize %`
/// slider adjustments never accumulate rounding or jitter drift.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "RawCompiledMidiNote")]
pub struct CompiledMidiNote {
    pub id: NoteId,
    pub pitch: Pitch,
    pub start_tick: Tick,
    pub duration_ticks: u64,
    pub velocity: u8,
    pub authored_start_tick: Tick,
    pub authored_velocity: u8,
}

impl CompiledMidiNote {
    pub fn new_authored(
        id: NoteId,
        pitch: Pitch,
        start_tick: Tick,
        duration_ticks: u64,
        velocity: u8,
    ) -> Result<Self, FormatError> {
        Self::new_compiled(
            id,
            pitch,
            start_tick,
            duration_ticks,
            velocity,
            start_tick,
            velocity,
        )
    }

    pub fn new_compiled(
        id: NoteId,
        pitch: Pitch,
        start_tick: Tick,
        duration_ticks: u64,
        velocity: u8,
        authored_start_tick: Tick,
        authored_velocity: u8,
    ) -> Result<Self, FormatError> {
        if duration_ticks == 0 {
            return Err(FormatError::ZeroNoteDuration(id));
        }
        let velocity = validate_midi_velocity(velocity)?;
        let authored_velocity = validate_midi_velocity(authored_velocity)?;
        Ok(Self {
            id,
            pitch,
            start_tick,
            duration_ticks,
            velocity,
            authored_start_tick,
            authored_velocity,
        })
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        let _ = Self::new_compiled(
            self.id,
            self.pitch,
            self.start_tick,
            self.duration_ticks,
            self.velocity,
            self.authored_start_tick,
            self.authored_velocity,
        )?;
        Ok(())
    }

    #[must_use]
    pub const fn end_tick(&self) -> Tick {
        self.start_tick.saturating_add(self.duration_ticks)
    }

    #[must_use]
    pub const fn authored_end_tick(&self) -> Tick {
        self.authored_start_tick.saturating_add(self.duration_ticks)
    }
}

impl TryFrom<RawCompiledMidiNote> for CompiledMidiNote {
    type Error = FormatError;

    fn try_from(raw: RawCompiledMidiNote) -> Result<Self, Self::Error> {
        Self::new_compiled(
            raw.id,
            raw.pitch,
            raw.start_tick,
            raw.duration_ticks,
            raw.velocity,
            raw.authored_start_tick.unwrap_or(raw.start_tick),
            raw.authored_velocity.unwrap_or(raw.velocity),
        )
    }
}

fn default_clip_ppq() -> u32 {
    DEFAULT_PPQ
}

#[derive(Clone, Debug, Deserialize)]
struct RawCompiledMidiClip {
    id: ClipId,
    #[serde(default)]
    name: Option<Arc<str>>,
    bar_start: u32,
    length_bars: u32,
    #[serde(default)]
    loop_bars: Option<u32>,
    #[serde(default)]
    mode: ScoreClipMode,
    #[serde(default)]
    grid_resolution: GridResolution,
    #[serde(default)]
    groove: Option<Arc<str>>,
    #[serde(default = "default_clip_ppq")]
    ppq: u32,
    #[serde(default)]
    humanize: HumanizeSpec,
    #[serde(default)]
    notes: Vec<CompiledMidiNote>,
}

/// Immutable, `Arc`-shared intermediate compiled MIDI clip produced by `isor-score` and rendered
/// across `isor-timeline-ui` Arrangement Lanes & Scale-Locked Piano Roll.
///
/// Scalar fields precede `[humanize]` and `[[notes]]` for deterministic `0`-byte-drift TOML/Serde output.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawCompiledMidiClip")]
pub struct CompiledMidiClip {
    pub id: ClipId,
    pub name: Arc<str>,
    pub bar_start: u32,
    pub length_bars: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loop_bars: Option<u32>,
    pub mode: ScoreClipMode,
    pub grid_resolution: GridResolution,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub groove: Option<Arc<str>>,
    pub ppq: u32,
    pub humanize: HumanizeSpec,
    #[serde(default, skip_serializing_if = "is_empty_notes")]
    pub notes: Arc<[CompiledMidiNote]>,
}

fn is_empty_notes(notes: &Arc<[CompiledMidiNote]>) -> bool {
    notes.is_empty()
}

impl CompiledMidiClip {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: ClipId,
        name: impl Into<Arc<str>>,
        bar_start: u32,
        length_bars: u32,
        loop_bars: Option<u32>,
        mode: ScoreClipMode,
        grid_resolution: GridResolution,
        groove: Option<Arc<str>>,
        ppq: u32,
        humanize: HumanizeSpec,
        mut notes: Vec<CompiledMidiNote>,
    ) -> Result<Self, FormatError> {
        let raw_name = name.into();
        let trimmed_name = raw_name.trim();
        if trimmed_name.is_empty() {
            return Err(FormatError::EmptyField { field: "clip.name" });
        }
        let normalized_name: Arc<str> = if trimmed_name.len() == raw_name.len() {
            raw_name
        } else {
            Arc::from(trimmed_name)
        };

        if bar_start == 0
            || length_bars == 0
            || u64::from(bar_start).saturating_add(u64::from(length_bars)) - 1 > u64::from(u32::MAX)
        {
            return Err(FormatError::InvalidClipSpan {
                id: id.to_string(),
                bar_start,
                length_bars,
                loop_bars,
            });
        }
        if let Some(lb) = loop_bars
            && (lb == 0 || lb > length_bars)
        {
            return Err(FormatError::InvalidClipSpan {
                id: id.to_string(),
                bar_start,
                length_bars,
                loop_bars,
            });
        }

        let normalized_groove = match groove {
            Some(g) => {
                let tg = g.trim();
                if tg.is_empty() {
                    return Err(FormatError::EmptyField {
                        field: "clip.groove",
                    });
                }
                Some(if tg.len() == g.len() {
                    g
                } else {
                    Arc::from(tg)
                })
            }
            None => None,
        };

        if ppq == 0 || ppq > MAX_PPQ || !ppq.is_multiple_of(8) {
            return Err(FormatError::Core(CoreError::InvalidPpq(ppq)));
        }
        humanize.validate()?;

        let mut seen_note_ids = BTreeSet::new();
        for note in &notes {
            note.validate()?;
            if !seen_note_ids.insert(note.id) {
                return Err(FormatError::DuplicateId {
                    kind: "NoteId",
                    id: note.id.to_string(),
                });
            }
        }
        notes.sort_by_key(|n| (n.start_tick, n.pitch, n.id));

        Ok(Self {
            id,
            name: normalized_name,
            bar_start,
            length_bars,
            loop_bars,
            mode,
            grid_resolution,
            groove: normalized_groove,
            ppq,
            humanize,
            notes: Arc::from(notes),
        })
    }

    /// Convenience constructor for an empty `Notes`-mode MIDI clip spanning `[bar_start .. bar_start + length_bars)`.
    pub fn empty_notes_clip(
        id: ClipId,
        name: impl Into<Arc<str>>,
        bar_start: u32,
        length_bars: u32,
    ) -> Result<Self, FormatError> {
        Self::new(
            id,
            name,
            bar_start,
            length_bars,
            None,
            ScoreClipMode::Notes,
            GridResolution::Sixteenth,
            None,
            DEFAULT_PPQ,
            HumanizeSpec::default(),
            Vec::new(),
        )
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        let _ = Self::new(
            self.id.clone(),
            Arc::clone(&self.name),
            self.bar_start,
            self.length_bars,
            self.loop_bars,
            self.mode,
            self.grid_resolution,
            self.groove.clone(),
            self.ppq,
            self.humanize,
            self.notes.to_vec(),
        )?;
        Ok(())
    }

    #[must_use]
    pub fn end_bar_exclusive(&self) -> u64 {
        u64::from(self.bar_start) + u64::from(self.length_bars)
    }

    #[must_use]
    pub const fn clip_duration_ticks(&self, time_signature: TimeSignature) -> u64 {
        time_signature
            .ticks_per_bar(self.ppq)
            .saturating_mul(self.length_bars as u64)
    }

    #[must_use]
    pub const fn clip_start_session_tick(&self, time_signature: TimeSignature) -> Tick {
        Tick(
            (self.bar_start.saturating_sub(1) as u64)
                .saturating_mul(time_signature.ticks_per_bar(self.ppq)),
        )
    }

    /// Returns `(lowest_pitch, highest_pitch)` across all compiled notes in this clip, or `None` if empty.
    #[must_use]
    pub fn pitch_range(&self) -> Option<(Pitch, Pitch)> {
        let first = self.notes.first()?.pitch;
        let mut min_p = first;
        let mut max_p = first;
        for note in self.notes.iter().skip(1) {
            if note.pitch < min_p {
                min_p = note.pitch;
            }
            if note.pitch > max_p {
                max_p = note.pitch;
            }
        }
        Some((min_p, max_p))
    }

    /// Next monotonic [`NoteId`] (`max_existing + 1`, or [`NoteId::FIRST`] when empty).
    #[must_use]
    pub fn next_note_id(&self) -> NoteId {
        self.notes
            .iter()
            .map(|n| n.id)
            .max()
            .map_or(NoteId::FIRST, NoteId::next)
    }
}

impl TryFrom<RawCompiledMidiClip> for CompiledMidiClip {
    type Error = FormatError;

    fn try_from(raw: RawCompiledMidiClip) -> Result<Self, Self::Error> {
        let name: Arc<str> = match raw.name {
            Some(n) => n,
            None => Arc::from(raw.id.as_str()),
        };
        Self::new(
            raw.id,
            name,
            raw.bar_start,
            raw.length_bars,
            raw.loop_bars,
            raw.mode,
            raw.grid_resolution,
            raw.groove,
            raw.ppq,
            raw.humanize,
            raw.notes,
        )
    }
}

#[derive(Copy, Clone, Debug, Deserialize)]
struct RawMidiNoteSpec {
    #[serde(default)]
    id: Option<NoteId>,
    pitch: Pitch,
    start_tick: Tick,
    duration_ticks: u64,
    velocity: u8,
}

/// Validated note creation payload for [`crate::ProjectCommand::AddMidiNote`] (Piano Roll draw action).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "RawMidiNoteSpec")]
pub struct MidiNoteSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<NoteId>,
    pub pitch: Pitch,
    pub start_tick: Tick,
    pub duration_ticks: u64,
    pub velocity: u8,
}

impl MidiNoteSpec {
    pub fn new(
        id: Option<NoteId>,
        pitch: Pitch,
        start_tick: Tick,
        duration_ticks: u64,
        velocity: u8,
    ) -> Result<Self, FormatError> {
        if duration_ticks == 0 {
            return Err(FormatError::ZeroNoteDuration(id.unwrap_or(NoteId::FIRST)));
        }
        let velocity = validate_midi_velocity(velocity)?;
        Ok(Self {
            id,
            pitch,
            start_tick,
            duration_ticks,
            velocity,
        })
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        let _ = Self::new(
            self.id,
            self.pitch,
            self.start_tick,
            self.duration_ticks,
            self.velocity,
        )?;
        Ok(())
    }
}

impl TryFrom<RawMidiNoteSpec> for MidiNoteSpec {
    type Error = FormatError;

    fn try_from(raw: RawMidiNoteSpec) -> Result<Self, Self::Error> {
        Self::new(
            raw.id,
            raw.pitch,
            raw.start_tick,
            raw.duration_ticks,
            raw.velocity,
        )
    }
}

#[derive(Copy, Clone, Debug, Default, Deserialize)]
struct RawMidiNotePatch {
    #[serde(default)]
    pitch: Option<Pitch>,
    #[serde(default)]
    start_tick: Option<Tick>,
    #[serde(default)]
    duration_ticks: Option<u64>,
    #[serde(default)]
    velocity: Option<u8>,
}

/// Validated partial mutation payload for [`crate::ProjectCommand::UpdateMidiNote`]
/// (Piano Roll note move, right-edge duration drag, or velocity-stalk drag).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "RawMidiNotePatch")]
pub struct MidiNotePatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pitch: Option<Pitch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_tick: Option<Tick>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ticks: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub velocity: Option<u8>,
}

impl MidiNotePatch {
    pub fn new(
        pitch: Option<Pitch>,
        start_tick: Option<Tick>,
        duration_ticks: Option<u64>,
        velocity: Option<u8>,
    ) -> Result<Self, FormatError> {
        if pitch.is_none() && start_tick.is_none() && duration_ticks.is_none() && velocity.is_none()
        {
            return Err(FormatError::EmptyField {
                field: "midi_note_patch",
            });
        }
        if let Some(dur) = duration_ticks
            && dur == 0
        {
            return Err(FormatError::ZeroNoteDuration(NoteId::FIRST));
        }
        if let Some(vel) = velocity {
            let _ = validate_midi_velocity(vel)?;
        }
        Ok(Self {
            pitch,
            start_tick,
            duration_ticks,
            velocity,
        })
    }

    #[must_use]
    pub const fn move_to(pitch: Pitch, start_tick: Tick) -> Self {
        Self {
            pitch: Some(pitch),
            start_tick: Some(start_tick),
            duration_ticks: None,
            velocity: None,
        }
    }

    pub fn resize(duration_ticks: u64) -> Result<Self, FormatError> {
        Self::new(None, None, Some(duration_ticks), None)
    }

    pub fn with_velocity(velocity: u8) -> Result<Self, FormatError> {
        Self::new(None, None, None, Some(velocity))
    }

    pub fn validate(&self) -> Result<(), FormatError> {
        let _ = Self::new(
            self.pitch,
            self.start_tick,
            self.duration_ticks,
            self.velocity,
        )?;
        Ok(())
    }
}

impl TryFrom<RawMidiNotePatch> for MidiNotePatch {
    type Error = FormatError;

    fn try_from(raw: RawMidiNotePatch) -> Result<Self, Self::Error> {
        Self::new(raw.pitch, raw.start_tick, raw.duration_ticks, raw.velocity)
    }
}
