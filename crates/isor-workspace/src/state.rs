use isor_core::{
    BarBeat, DEFAULT_PPQ, DEFAULT_SAMPLE_RATE, SamplePos, ScaleMode, TempoMap, TimeSignature,
};
use isor_protocol::{CrewChatRequest, CrewRole, SessionViewSnapshot, TurnId};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Zone 1 fixed height in logical pixels (`44px`).
pub const TOP_BAR_HEIGHT_PX: f32 = 44.0;
/// Zone 2 fixed left track header width in logical pixels (`200px`).
pub const TRACK_HEADER_WIDTH_PX: f32 = 200.0;
/// Zone 3 default collapsible bottom inspector drawer height in logical pixels (`280px`).
pub const BOTTOM_DRAWER_HEIGHT_PX: f32 = 280.0;
/// Zone 4 default collapsible right Studio Crew dock width in logical pixels (`360px`).
pub const CREW_DOCK_WIDTH_PX: f32 = 360.0;
/// Default horizontal zoom scale in pixels per bar.
pub const DEFAULT_PIXELS_PER_BAR: f32 = 48.0;
/// Minimum horizontal zoom scale in pixels per bar.
pub const MIN_PIXELS_PER_BAR: f32 = 12.0;
/// Maximum horizontal zoom scale in pixels per bar (supports high-zoom waveform inspection).
pub const MAX_PIXELS_PER_BAR: f32 = 1024.0;
/// Minimum rendered arrangement span in bars.
pub const MIN_TIMELINE_BARS: u64 = 16;

/// Typed errors for `isor-workspace` configuration and state invariants.
#[derive(Clone, Debug, PartialEq, Error)]
pub enum WorkspaceError {
    #[error("{field} must be finite, got {value}")]
    NonFinite { field: &'static str, value: f64 },

    #[error("{field} value {value} out of range [{min}..={max}]")]
    OutOfRange {
        field: &'static str,
        value: f64,
        min: f64,
        max: f64,
    },
}

/// Zone 3 Bottom Inspector Drawer tab selector.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InspectorTab {
    PianoRoll,
    #[default]
    MacroRackAndDevices,
    Mixer,
}

impl InspectorTab {
    pub const ALL: [Self; 3] = [Self::PianoRoll, Self::MacroRackAndDevices, Self::Mixer];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::PianoRoll => "Piano Roll",
            Self::MacroRackAndDevices => "8-Macro Rack & Devices",
            Self::Mixer => "Mixer",
        }
    }
}

/// Semantic 8-Knob Macro labels displayed in Zone 3 (`8-Macro Rack & Devices`).
pub const DEFAULT_MACRO_LABELS: [&str; 8] = [
    "Warmth",
    "Brightness",
    "Punch",
    "Space",
    "Drive",
    "Movement",
    "Width",
    "Air",
];

#[derive(Copy, Clone, Debug, Deserialize)]
struct RawWorkspaceLayoutConfig {
    bottom_drawer_open: bool,
    crew_dock_open: bool,
    bottom_drawer_height_px: f32,
    crew_dock_width_px: f32,
    pixels_per_bar: f32,
    active_inspector_tab: InspectorTab,
}

/// Validated layout state for the Single-Window 4-Zone Linear Shell.
#[derive(Copy, Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawWorkspaceLayoutConfig")]
pub struct WorkspaceLayoutConfig {
    pub bottom_drawer_open: bool,
    pub crew_dock_open: bool,
    pub bottom_drawer_height_px: f32,
    pub crew_dock_width_px: f32,
    pub pixels_per_bar: f32,
    pub active_inspector_tab: InspectorTab,
}

impl WorkspaceLayoutConfig {
    pub fn new(
        bottom_drawer_open: bool,
        crew_dock_open: bool,
        bottom_drawer_height_px: f32,
        crew_dock_width_px: f32,
        pixels_per_bar: f32,
        active_inspector_tab: InspectorTab,
    ) -> Result<Self, WorkspaceError> {
        validate_metric(
            "bottom_drawer_height_px",
            bottom_drawer_height_px,
            180.0,
            480.0,
        )?;
        validate_metric("crew_dock_width_px", crew_dock_width_px, 260.0, 560.0)?;
        validate_metric(
            "pixels_per_bar",
            pixels_per_bar,
            MIN_PIXELS_PER_BAR,
            MAX_PIXELS_PER_BAR,
        )?;
        Ok(Self {
            bottom_drawer_open,
            crew_dock_open,
            bottom_drawer_height_px,
            crew_dock_width_px,
            pixels_per_bar,
            active_inspector_tab,
        })
    }
}

impl Default for WorkspaceLayoutConfig {
    fn default() -> Self {
        Self {
            bottom_drawer_open: true,
            crew_dock_open: true,
            bottom_drawer_height_px: BOTTOM_DRAWER_HEIGHT_PX,
            crew_dock_width_px: CREW_DOCK_WIDTH_PX,
            pixels_per_bar: DEFAULT_PIXELS_PER_BAR,
            active_inspector_tab: InspectorTab::MacroRackAndDevices,
        }
    }
}

impl TryFrom<RawWorkspaceLayoutConfig> for WorkspaceLayoutConfig {
    type Error = WorkspaceError;

    fn try_from(raw: RawWorkspaceLayoutConfig) -> Result<Self, Self::Error> {
        Self::new(
            raw.bottom_drawer_open,
            raw.crew_dock_open,
            raw.bottom_drawer_height_px,
            raw.crew_dock_width_px,
            raw.pixels_per_bar,
            raw.active_inspector_tab,
        )
    }
}

fn validate_metric(
    field: &'static str,
    value: f32,
    min: f32,
    max: f32,
) -> Result<(), WorkspaceError> {
    if !value.is_finite() {
        return Err(WorkspaceError::NonFinite {
            field,
            value: f64::from(value),
        });
    }
    if !(min..=max).contains(&value) {
        return Err(WorkspaceError::OutOfRange {
            field,
            value: f64::from(value),
            min: f64::from(min),
            max: f64::from(max),
        });
    }
    Ok(())
}

/// Entry rendered in the Zone 4 Studio Crew conversation feed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChatEntry {
    UserPrompt {
        prompt: String,
        target: Option<CrewRole>,
    },
    CrewTurn {
        turn_id: TurnId,
        role: CrewRole,
        completed: bool,
    },
    Diagnostic {
        message: String,
    },
}

/// Parses optional leading `@producer` / `@composer` / `@sound` / `@mixer` role tag from user input.
#[must_use]
pub fn parse_crew_chat_request(
    raw_input: &str,
    fallback_target: Option<CrewRole>,
) -> Option<CrewChatRequest> {
    let trimmed = raw_input.trim();
    if trimmed.is_empty() {
        return None;
    }

    let prefixes = [
        ("@producer", CrewRole::Producer),
        ("@composer", CrewRole::Composer),
        ("@sound", CrewRole::Sound),
        ("@mixer", CrewRole::Mixer),
    ];

    for (tag, role) in prefixes {
        if let Some(rest) = trimmed.strip_prefix(tag)
            && (rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            let body = rest.trim();
            let prompt = if body.is_empty() {
                trimmed.to_owned()
            } else {
                body.to_owned()
            };
            return Some(CrewChatRequest {
                prompt,
                explicit_target: Some(role),
            });
        }
    }

    Some(CrewChatRequest {
        prompt: trimmed.to_owned(),
        explicit_target: fallback_target,
    })
}

/// Computes total visible arrangement bars using widened `u64`/`i64` arithmetic (never overflows `u32`).
#[must_use]
pub fn compute_timeline_bar_span(snapshot: &SessionViewSnapshot) -> u64 {
    let mut max_bar_exclusive = MIN_TIMELINE_BARS + 1;

    for section in snapshot.sections.iter() {
        let end_excl = section.end_bar_exclusive();
        if end_excl > max_bar_exclusive {
            max_bar_exclusive = end_excl;
        }
    }

    for chord in snapshot.chords.iter() {
        let chord_end = u64::from(chord.position.bar).saturating_add(1);
        if chord_end > max_bar_exclusive {
            max_bar_exclusive = chord_end;
        }
    }

    let tempo_map = TempoMap::new(
        snapshot.transport.bpm,
        snapshot.transport.time_signature,
        snapshot.transport.ppq,
        DEFAULT_SAMPLE_RATE,
    )
    .unwrap_or_default();

    for track in snapshot.tracks.iter() {
        for clip in track.clips.iter() {
            let clip_end = clip.end_bar_exclusive();
            if clip_end > max_bar_exclusive {
                max_bar_exclusive = clip_end;
            }
        }
        for audio_clip in track.audio_clips.iter() {
            let end_tick = audio_clip.end_tick(&tempo_map);
            let end_bb = tempo_map.tick_to_bar_beat(end_tick);
            let clip_end = if end_bb.beat == 1 && end_bb.tick == 0 {
                u64::from(end_bb.bar)
            } else {
                u64::from(end_bb.bar).saturating_add(1)
            };
            if clip_end > max_bar_exclusive {
                max_bar_exclusive = clip_end;
            }
        }
    }

    if let Some(loop_range) = snapshot.transport.loop_range {
        let loop_end = u64::from(loop_range.end_bar);
        if loop_end > max_bar_exclusive {
            max_bar_exclusive = loop_end;
        }
    }

    let span = i64::try_from(max_bar_exclusive)
        .unwrap_or(i64::MAX)
        .saturating_sub(1)
        .max(i64::try_from(MIN_TIMELINE_BARS).unwrap_or(16));
    u64::try_from(span).unwrap_or(MIN_TIMELINE_BARS)
}

/// Converts a raw sample counter into `(BarBeat, "BBB.B.TT", "MM:SS.d")` without panicking.
#[must_use]
pub fn format_playhead_clocks(
    playhead_samples: u64,
    sample_rate: u32,
    bpm: f64,
    time_signature: TimeSignature,
    ppq: u32,
) -> (BarBeat, String, String) {
    let safe_sr = sample_rate.max(1);
    let safe_ppq = if ppq >= 8 && ppq.is_multiple_of(8) {
        ppq
    } else {
        DEFAULT_PPQ
    };
    let map = TempoMap::new(bpm, time_signature, safe_ppq, safe_sr).unwrap_or_default();
    let bar_beat = map.sample_to_bar_beat(SamplePos(playhead_samples));
    let ticks_per_beat = time_signature.ticks_per_beat(safe_ppq);
    let bbt_text = bar_beat.format_transport(ticks_per_beat);

    let total_tenths = (u128::from(playhead_samples) * 10) / u128::from(safe_sr);
    let tenths = total_tenths % 10;
    let total_secs = total_tenths / 10;
    let secs = total_secs % 60;
    let mins = total_secs / 60;
    let wall_text = format!("{mins:02}:{secs:02}.{tenths}");

    (bar_beat, bbt_text, wall_text)
}

/// Formats CrewRole tag for UI pills.
#[must_use]
pub const fn crew_role_tag(role: CrewRole) -> &'static str {
    match role {
        CrewRole::Producer => "@producer",
        CrewRole::Composer => "@composer",
        CrewRole::Sound => "@sound",
        CrewRole::Mixer => "@mixer",
    }
}

/// Formats [`ScaleMode`] display label for Zone 1 Key/Scale-Lock badge.
#[must_use]
pub const fn scale_mode_label(mode: ScaleMode) -> &'static str {
    match mode {
        ScaleMode::Ionian => "Maj",
        ScaleMode::Dorian => "Dor",
        ScaleMode::Phrygian => "Phr",
        ScaleMode::Lydian => "Lyd",
        ScaleMode::Mixolydian => "Mix",
        ScaleMode::Aeolian => "Min",
        ScaleMode::Locrian => "Loc",
        ScaleMode::HarmonicMinor => "Harm Min",
        ScaleMode::MelodicMinor => "Mel Min",
        ScaleMode::MajorPentatonic => "Maj Pent",
        ScaleMode::MinorPentatonic => "Min Pent",
        ScaleMode::Blues => "Blues",
        ScaleMode::Chromatic => "Chrom",
    }
}
