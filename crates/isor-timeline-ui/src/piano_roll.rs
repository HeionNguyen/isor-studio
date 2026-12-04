use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use gpui::prelude::*;
use gpui::{
    App, Bounds, ClickEvent, CursorStyle, ElementId, Entity, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, Point, SharedString, Window, canvas, div, fill, point,
    px, size,
};
use isor_core::{
    ClipId, DEFAULT_PPQ, NoteId, Pitch, Scale, ScaleMode, Tick, TimeSignature, TrackId,
};
use isor_protocol::{
    CompiledMidiClip, CompiledMidiNote, DEFAULT_MIDI_VELOCITY, FormatError, GridResolution,
    HumanizeSpec, MAX_MIDI_VELOCITY, MIN_MIDI_VELOCITY, MidiNotePatch, MidiNoteSpec,
    ProjectCommand, ScoreClipMode, ScoreDiagnosticSeverity, TrackKind, TrackSnapshot,
    round_norm_f32,
};
use isor_ui_kit::{StudioButton, StudioButtonSize, StudioButtonVariant, StudioTheme};
use serde::{Deserialize, Serialize};

use crate::error::{TimelineUiError, validate_f32_metric};

/// Fixed left pitch-gutter width in logical pixels (shared with velocity lane label for 1:1 tick alignment).
pub const PITCH_GUTTER_WIDTH_PX: f32 = 52.0;
/// Default lowest visible MIDI note (`C4 = 60`).
pub const DEFAULT_LOWEST_VISIBLE_MIDI: u8 = 60;
/// Default percussion lowest visible MIDI note (`C2 = 36`, covering GM Kick/Rim/Snare/Clap/Hats/Toms).
pub const PERCUSSION_LOWEST_VISIBLE_MIDI: u8 = 36;
/// Default number of chromatic pitch rows visible at once (`12` = 1 octave).
pub const DEFAULT_VISIBLE_PITCH_ROWS: u8 = 12;
/// Minimum allowed visible pitch rows.
pub const MIN_VISIBLE_PITCH_ROWS: u8 = 8;
/// Maximum allowed visible pitch rows.
pub const MAX_VISIBLE_PITCH_ROWS: u8 = 36;
/// Default Piano Roll zoom scale in pixels per bar.
pub const DEFAULT_PIANO_ROLL_PX_PER_BAR: f32 = 120.0;

#[derive(Copy, Clone, Debug, Deserialize)]
struct RawPianoRollConfig {
    #[serde(default)]
    grid_resolution: GridResolution,
    #[serde(default = "default_lowest_midi")]
    lowest_visible_midi: u8,
    #[serde(default = "default_visible_rows")]
    visible_pitch_rows: u8,
    #[serde(default = "default_zoom_px_per_bar")]
    pixels_per_bar: f32,
}

const fn default_lowest_midi() -> u8 {
    DEFAULT_LOWEST_VISIBLE_MIDI
}

const fn default_visible_rows() -> u8 {
    DEFAULT_VISIBLE_PITCH_ROWS
}

const fn default_zoom_px_per_bar() -> f32 {
    DEFAULT_PIANO_ROLL_PX_PER_BAR
}

/// Validated configuration for the Zone 3 Scale-Locked Piano Roll (`AGENTS.md` §4.5 `#[serde(try_from)]`).
#[derive(Copy, Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawPianoRollConfig")]
pub struct PianoRollConfig {
    pub grid_resolution: GridResolution,
    pub lowest_visible_midi: u8,
    pub visible_pitch_rows: u8,
    pub pixels_per_bar: f32,
}

impl PianoRollConfig {
    pub fn new(
        grid_resolution: GridResolution,
        lowest_visible_midi: u8,
        visible_pitch_rows: u8,
        pixels_per_bar: f32,
    ) -> Result<Self, TimelineUiError> {
        if !(MIN_VISIBLE_PITCH_ROWS..=MAX_VISIBLE_PITCH_ROWS).contains(&visible_pitch_rows) {
            return Err(TimelineUiError::OutOfRange {
                field: "visible_pitch_rows",
                value: f64::from(visible_pitch_rows),
                min: f64::from(MIN_VISIBLE_PITCH_ROWS),
                max: f64::from(MAX_VISIBLE_PITCH_ROWS),
            });
        }
        let max_lowest = 128_u16.saturating_sub(u16::from(visible_pitch_rows)) as u8;
        if lowest_visible_midi > max_lowest {
            return Err(TimelineUiError::OutOfRange {
                field: "lowest_visible_midi",
                value: f64::from(lowest_visible_midi),
                min: 0.0,
                max: f64::from(max_lowest),
            });
        }
        let pixels_per_bar = validate_f32_metric("pixels_per_bar", pixels_per_bar, 24.0, 512.0)?;
        Ok(Self {
            grid_resolution,
            lowest_visible_midi,
            visible_pitch_rows,
            pixels_per_bar,
        })
    }

    #[must_use]
    pub const fn highest_visible_midi(&self) -> u8 {
        let top = (self.lowest_visible_midi as u16) + (self.visible_pitch_rows as u16) - 1;
        if top > 127 { 127 } else { top as u8 }
    }

    pub fn shift_octave(&mut self, delta_semitones: i16) {
        let max_lowest = i16::from(128_u8.saturating_sub(self.visible_pitch_rows));
        let next = (i16::from(self.lowest_visible_midi) + delta_semitones).clamp(0, max_lowest);
        self.lowest_visible_midi = next as u8;
    }
}

impl Default for PianoRollConfig {
    fn default() -> Self {
        Self {
            grid_resolution: GridResolution::Sixteenth,
            lowest_visible_midi: DEFAULT_LOWEST_VISIBLE_MIDI,
            visible_pitch_rows: DEFAULT_VISIBLE_PITCH_ROWS,
            pixels_per_bar: DEFAULT_PIANO_ROLL_PX_PER_BAR,
        }
    }
}

impl TryFrom<RawPianoRollConfig> for PianoRollConfig {
    type Error = TimelineUiError;

    fn try_from(raw: RawPianoRollConfig) -> Result<Self, Self::Error> {
        Self::new(
            raw.grid_resolution,
            raw.lowest_visible_midi,
            raw.visible_pitch_rows,
            raw.pixels_per_bar,
        )
    }
}

/// Applies Scale-Lock snapping on pitched tracks while exempting percussion tracks and `Grid` clips.
#[must_use]
pub fn resolve_note_draw_pitch(
    raw_pitch: Pitch,
    scale: Scale,
    is_percussion: bool,
    clip_mode: ScoreClipMode,
) -> Pitch {
    if scale.scale_lock && !is_percussion && clip_mode != ScoreClipMode::Grid {
        scale.snap_nearest(raw_pitch)
    } else {
        raw_pitch
    }
}

/// Returns `true` when a pitch gutter/grid row should receive tonal Scale-Highlight shading.
#[must_use]
pub fn is_pitch_row_in_scale(
    pitch: Pitch,
    scale: Scale,
    is_percussion: bool,
    clip_mode: ScoreClipMode,
) -> bool {
    if is_percussion || clip_mode == ScoreClipMode::Grid {
        false
    } else {
        scale.contains(pitch)
    }
}

/// Canonical GM / `IsorScore` drum-pad name for percussion / `Grid` rows.
#[must_use]
pub const fn drum_pad_label(pitch: Pitch) -> Option<&'static str> {
    match pitch.midi() {
        35 | 36 => Some("Kick"),
        37 => Some("Rim"),
        38 | 40 => Some("Snare"),
        39 => Some("Clap"),
        41 | 43 => Some("LoTom"),
        42 | 44 => Some("CHat"),
        45 | 47 => Some("MdTom"),
        46 => Some("OHat"),
        48 | 50 => Some("HiTom"),
        49 => Some("Crash"),
        51 => Some("Ride"),
        _ => None,
    }
}

/// Builds a non-overlapping empty 4-bar `Notes` clip at the next free bar on `track`.
pub fn build_next_empty_clip(
    track: &TrackSnapshot,
    ppq: u32,
    grid_resolution: GridResolution,
) -> Result<CompiledMidiClip, FormatError> {
    let next_bar_u64 = track
        .clips
        .iter()
        .map(|c| c.end_bar_exclusive())
        .max()
        .unwrap_or(1)
        .max(1);
    let max_start = u64::from(u32::MAX.saturating_sub(4));
    let bar_start = u32::try_from(next_bar_u64.min(max_start)).unwrap_or(1);

    let mut idx: usize = track.clips.len() + 1;
    let clip_id = loop {
        let candidate = format!("clip_{idx}");
        let exists = track.clips.iter().any(|c| c.id.as_str() == candidate);
        if !exists && let Ok(id) = ClipId::new(candidate) {
            break id;
        }
        idx = idx.saturating_add(1);
    };

    let safe_ppq = if ppq >= 8 && ppq.is_multiple_of(8) {
        ppq
    } else {
        DEFAULT_PPQ
    };
    CompiledMidiClip::new(
        clip_id,
        format!("Clip {idx}"),
        bar_start,
        4,
        None,
        ScoreClipMode::Notes,
        grid_resolution,
        None,
        safe_ppq,
        HumanizeSpec::default(),
        Vec::new(),
    )
}

/// Formats deterministic `debug_selector` for a clip pill in the Piano Roll toolbar.
#[must_use]
pub fn piano_roll_clip_pill_selector(clip_id: &ClipId) -> String {
    format!("piano-roll-clip-pill-{clip_id}")
}

/// Formats deterministic `debug_selector` for a pitch row in the Piano Roll gutter.
#[must_use]
pub fn piano_roll_pitch_row_selector(midi: u8) -> String {
    format!("piano-roll-pitch-row-{midi}")
}

fn pitch_at_grid_y(
    bounds: Bounds<Pixels>,
    y: Pixels,
    lowest_midi: u8,
    row_count: u8,
) -> Option<Pitch> {
    let h = f32::from(bounds.size.height);
    if h <= 0.0 || row_count == 0 {
        return None;
    }
    let rel_y = (f32::from(y) - f32::from(bounds.origin.y)).clamp(0.0, (h - 0.001).max(0.0));
    let row_h = (h / f32::from(row_count)).max(0.5);
    let row_idx = ((rel_y / row_h).floor() as u8).min(row_count.saturating_sub(1));
    let top_midi = lowest_midi
        .saturating_add(row_count.saturating_sub(1))
        .min(127);
    Pitch::from_midi(top_midi.saturating_sub(row_idx)).ok()
}

fn tick_at_grid_x(bounds: Bounds<Pixels>, x: Pixels, clip_duration_ticks: u64) -> u64 {
    let w = f32::from(bounds.size.width).max(1.0);
    let max_ticks = clip_duration_ticks.max(1);
    let frac = ((f32::from(x) - f32::from(bounds.origin.x)) / w).clamp(0.0, 0.999_999);
    ((f64::from(frac) * (max_ticks as f64)).floor() as u64).min(max_ticks.saturating_sub(1))
}

fn note_rect_in_bounds(
    bounds: Bounds<Pixels>,
    start_tick: u64,
    duration_ticks: u64,
    pitch: Pitch,
    clip_duration_ticks: u64,
    lowest_midi: u8,
    row_count: u8,
) -> Option<Bounds<Pixels>> {
    let w = f32::from(bounds.size.width);
    let h = f32::from(bounds.size.height);
    if w <= 0.0 || h <= 0.0 || row_count == 0 {
        return None;
    }
    let top_midi = lowest_midi
        .saturating_add(row_count.saturating_sub(1))
        .min(127);
    let midi = pitch.midi();
    if midi < lowest_midi || midi > top_midi {
        return None;
    }
    let row_idx = top_midi - midi;
    let row_h = h / f32::from(row_count);
    let ny = f32::from(bounds.origin.y) + f32::from(row_idx) * row_h + 1.0;
    let nh = (row_h - 2.0).max(2.0);

    let total_ticks = clip_duration_ticks.max(1) as f32;
    let ox = f32::from(bounds.origin.x);
    let nx = ox + (start_tick as f32 / total_ticks) * w;
    if nx >= ox + w {
        return None;
    }
    let nw = ((duration_ticks.max(1) as f32 / total_ticks) * w)
        .max(6.0)
        .min((ox + w - nx).max(2.0));

    Some(Bounds::new(point(px(nx), px(ny)), size(px(nw), px(nh))))
}

fn velocity_at_lane_y(bounds: Bounds<Pixels>, y: Pixels) -> u8 {
    let pad = 3.0_f32;
    let top = f32::from(bounds.origin.y) + pad;
    let usable_h = (f32::from(bounds.size.height) - pad * 2.0).max(1.0);
    let ratio = (1.0 - ((f32::from(y) - top) / usable_h)).clamp(0.0, 1.0);
    let raw = (ratio * 126.0).round() as i32 + 1;
    raw.clamp(i32::from(MIN_MIDI_VELOCITY), i32::from(MAX_MIDI_VELOCITY)) as u8
}

fn humanize_amount_at_x(bounds: Bounds<Pixels>, x: Pixels) -> f32 {
    let w = f32::from(bounds.size.width).max(1.0);
    let rel = ((f32::from(x) - f32::from(bounds.origin.x)) / w).clamp(0.0, 1.0);
    if rel <= 0.03 {
        0.0
    } else if rel >= 0.97 {
        1.0
    } else {
        round_norm_f32(rel)
    }
}

#[derive(Clone, Debug)]
enum PianoRollDrag {
    MoveNote {
        track_id: TrackId,
        clip_id: ClipId,
        note_id: NoteId,
        grab_offset_ticks: u64,
        duration_ticks: u64,
        orig_pitch: Pitch,
        orig_start_tick: Tick,
        preview_pitch: Pitch,
        preview_start_tick: Tick,
        step_ticks: u64,
        clip_ticks: u64,
        scale: Scale,
        is_percussion: bool,
        clip_mode: ScoreClipMode,
    },
    ResizeNote {
        track_id: TrackId,
        clip_id: ClipId,
        note_id: NoteId,
        start_tick: Tick,
        orig_duration_ticks: u64,
        preview_duration_ticks: u64,
        step_ticks: u64,
        clip_ticks: u64,
    },
    VelocityStalk {
        track_id: TrackId,
        clip_id: ClipId,
        note_id: NoteId,
        preview_velocity: u8,
    },
    HumanizeSlider {
        track_id: TrackId,
        clip_id: ClipId,
        groove: Option<String>,
        base_humanize: HumanizeSpec,
        preview_amount: f32,
    },
}

/// Stateful GPUI model driving the Zone 3 Scale-Locked Piano Roll (`Entity<PianoRollState>`).
pub struct PianoRollState {
    config: PianoRollConfig,
    selected_clip_id: Option<ClipId>,
    selected_note_id: Option<NoteId>,
    last_framed_target: Option<(TrackId, ClipId)>,
    drag: Option<PianoRollDrag>,
    grid_bounds: Rc<Cell<Bounds<Pixels>>>,
    velocity_bounds: Rc<Cell<Bounds<Pixels>>>,
    humanize_bounds: Rc<Cell<Bounds<Pixels>>>,
}

impl Default for PianoRollState {
    fn default() -> Self {
        Self::new(PianoRollConfig::default())
    }
}

impl PianoRollState {
    #[must_use]
    pub fn new(config: PianoRollConfig) -> Self {
        Self {
            config,
            selected_clip_id: None,
            selected_note_id: None,
            last_framed_target: None,
            drag: None,
            grid_bounds: Rc::new(Cell::new(Bounds::default())),
            velocity_bounds: Rc::new(Cell::new(Bounds::default())),
            humanize_bounds: Rc::new(Cell::new(Bounds::default())),
        }
    }

    #[must_use]
    pub const fn config(&self) -> &PianoRollConfig {
        &self.config
    }

    #[must_use]
    pub const fn grid_resolution(&self) -> GridResolution {
        self.config.grid_resolution
    }

    pub fn set_grid_resolution(&mut self, resolution: GridResolution) {
        self.config.grid_resolution = resolution;
    }

    #[must_use]
    pub const fn lowest_visible_midi(&self) -> u8 {
        self.config.lowest_visible_midi
    }

    pub fn set_lowest_visible_midi(&mut self, lowest_midi: u8) {
        let max_lowest = 128_u8.saturating_sub(self.config.visible_pitch_rows);
        self.config.lowest_visible_midi = lowest_midi.min(max_lowest);
    }

    #[must_use]
    pub const fn visible_pitch_rows(&self) -> u8 {
        self.config.visible_pitch_rows
    }

    #[must_use]
    pub fn selected_clip_id(&self) -> Option<&ClipId> {
        self.selected_clip_id.as_ref()
    }

    pub fn select_clip(&mut self, clip_id: Option<ClipId>) {
        if self.selected_clip_id != clip_id {
            self.selected_clip_id = clip_id;
            self.selected_note_id = None;
            self.drag = None;
        }
    }

    #[must_use]
    pub const fn selected_note_id(&self) -> Option<NoteId> {
        self.selected_note_id
    }

    pub fn select_note(&mut self, note_id: Option<NoteId>) {
        self.selected_note_id = note_id;
    }

    /// Synchronizes clip/note selection and initial octave framing against the active `TrackSnapshot`.
    pub fn sync_with_track(&mut self, track: Option<&TrackSnapshot>) {
        let Some(trk) = track else {
            self.selected_clip_id = None;
            self.selected_note_id = None;
            self.last_framed_target = None;
            self.drag = None;
            return;
        };
        if trk.kind != TrackKind::Midi || trk.clips.is_empty() {
            self.selected_clip_id = None;
            self.selected_note_id = None;
            self.last_framed_target = None;
            self.drag = None;
            if trk.is_percussion() {
                self.set_lowest_visible_midi(PERCUSSION_LOWEST_VISIBLE_MIDI);
            }
            return;
        }

        let valid_selected = self
            .selected_clip_id
            .as_ref()
            .is_some_and(|cid| trk.clips.iter().any(|c| &c.id == cid));
        if !valid_selected {
            self.selected_clip_id = trk.clips.first().map(|c| c.id.clone());
            self.selected_note_id = None;
        }

        if let Some(ref cid) = self.selected_clip_id
            && let Some(clip) = trk.clips.iter().find(|c| &c.id == cid)
        {
            if let Some(sel_note) = self.selected_note_id
                && !clip.notes.iter().any(|n| n.id == sel_note)
            {
                self.selected_note_id = None;
            }

            let target = (trk.id.clone(), cid.clone());
            if self.last_framed_target.as_ref() != Some(&target) {
                self.auto_frame_for_clip(trk, clip);
                self.last_framed_target = Some(target);
            }
        }
    }

    fn auto_frame_for_clip(&mut self, track: &TrackSnapshot, clip: &CompiledMidiClip) {
        let rows = self.config.visible_pitch_rows;
        let max_lowest = 128_u8.saturating_sub(rows);
        if let Some((min_p, max_p)) = clip.pitch_range() {
            let cur_low = self.config.lowest_visible_midi;
            let cur_high = self.config.highest_visible_midi();
            if min_p.midi() < cur_low || max_p.midi() > cur_high {
                let octave_base = (min_p.midi() / 12) * 12;
                let fitted = if octave_base.saturating_add(rows.saturating_sub(1)) >= max_p.midi() {
                    octave_base
                } else {
                    min_p.midi().saturating_sub(1)
                };
                self.config.lowest_visible_midi = fitted.min(max_lowest);
            }
        } else if track.is_percussion() || clip.mode == ScoreClipMode::Grid {
            self.config.lowest_visible_midi = PERCUSSION_LOWEST_VISIBLE_MIDI.min(max_lowest);
        } else if track
            .register_hint
            .as_deref()
            .is_some_and(|h| h.eq_ignore_ascii_case("bass"))
        {
            self.config.lowest_visible_midi = 36_u8.min(max_lowest);
        } else {
            self.config.lowest_visible_midi = DEFAULT_LOWEST_VISIBLE_MIDI.min(max_lowest);
        }
    }

    /// Last laid-out screen bounds of the interactive Piano Roll Note Grid (`piano-roll-note-grid`).
    #[must_use]
    pub fn note_grid_bounds(&self) -> Bounds<Pixels> {
        self.grid_bounds.get()
    }

    /// Last laid-out screen bounds of the Velocity Lane (`piano-roll-velocity-lane`).
    #[must_use]
    pub fn velocity_lane_bounds(&self) -> Bounds<Pixels> {
        self.velocity_bounds.get()
    }

    /// Computes exact screen-space center point for `(pitch, start_tick)` inside the Note Grid.
    #[must_use]
    pub fn grid_cell_point(
        &self,
        pitch: Pitch,
        start_tick: Tick,
        step_ticks: u64,
        clip_duration_ticks: u64,
    ) -> Option<Point<Pixels>> {
        let rect = note_rect_in_bounds(
            self.grid_bounds.get(),
            start_tick.as_u64(),
            step_ticks.max(1),
            pitch,
            clip_duration_ticks,
            self.config.lowest_visible_midi,
            self.config.visible_pitch_rows,
        )?;
        Some(rect.center())
    }

    /// Computes exact screen-space bounds of an existing [`CompiledMidiNote`] inside the Note Grid.
    #[must_use]
    pub fn rendered_note_bounds(
        &self,
        note: &CompiledMidiNote,
        clip_duration_ticks: u64,
    ) -> Option<Bounds<Pixels>> {
        note_rect_in_bounds(
            self.grid_bounds.get(),
            note.authored_start_tick.as_u64(),
            note.duration_ticks,
            note.pitch,
            clip_duration_ticks,
            self.config.lowest_visible_midi,
            self.config.visible_pitch_rows,
        )
    }

    /// Computes screen-space point near the right resize handle of `note`.
    #[must_use]
    pub fn rendered_note_resize_point(
        &self,
        note: &CompiledMidiNote,
        clip_duration_ticks: u64,
    ) -> Option<Point<Pixels>> {
        let rect = self.rendered_note_bounds(note, clip_duration_ticks)?;
        let right_x = f32::from(rect.origin.x) + f32::from(rect.size.width) - 2.0;
        let center_y = f32::from(rect.center().y);
        Some(point(px(right_x), px(center_y)))
    }

    /// Computes screen-space point in the Velocity Lane aligned to `note.authored_start_tick` for `target_velocity`.
    #[must_use]
    pub fn velocity_stalk_point(
        &self,
        note: &CompiledMidiNote,
        target_velocity: u8,
        clip_duration_ticks: u64,
    ) -> Option<Point<Pixels>> {
        let vb = self.velocity_bounds.get();
        let w = f32::from(vb.size.width);
        let h = f32::from(vb.size.height);
        if w <= 0.0 || h <= 0.0 {
            return None;
        }
        let total = clip_duration_ticks.max(1) as f32;
        let sx = f32::from(vb.origin.x) + (note.authored_start_tick.as_u64() as f32 / total) * w + 2.0;
        let pad = 3.0_f32;
        let usable_h = (h - pad * 2.0).max(1.0);
        let clamped_vel = target_velocity.clamp(MIN_MIDI_VELOCITY, MAX_MIDI_VELOCITY);
        let ratio = f32::from(clamped_vel - 1) / 126.0;
        let sy = f32::from(vb.origin.y) + pad + (1.0 - ratio) * usable_h;
        Some(point(px(sx), px(sy)))
    }

    fn update_drag_move(&mut self, pos: Point<Pixels>) -> bool {
        let grid_bounds = self.grid_bounds.get();
        let vel_bounds = self.velocity_bounds.get();
        let hum_bounds = self.humanize_bounds.get();
        let low_midi = self.config.lowest_visible_midi;
        let rows = self.config.visible_pitch_rows;

        match self.drag {
            Some(PianoRollDrag::MoveNote {
                grab_offset_ticks,
                step_ticks,
                clip_ticks,
                scale,
                is_percussion,
                clip_mode,
                ref mut preview_pitch,
                ref mut preview_start_tick,
                ..
            }) => {
                let raw_tick = tick_at_grid_x(grid_bounds, pos.x, clip_ticks);
                let unquantized = raw_tick.saturating_sub(grab_offset_ticks);
                let step = step_ticks.max(1);
                let quantized = ((unquantized + step / 2) / step)
                    .saturating_mul(step)
                    .min(clip_ticks.saturating_sub(1));
                let next_pitch = pitch_at_grid_y(grid_bounds, pos.y, low_midi, rows)
                    .map(|p| resolve_note_draw_pitch(p, scale, is_percussion, clip_mode))
                    .unwrap_or(*preview_pitch);
                let changed =
                    *preview_pitch != next_pitch || preview_start_tick.as_u64() != quantized;
                *preview_pitch = next_pitch;
                *preview_start_tick = Tick(quantized);
                changed
            }
            Some(PianoRollDrag::ResizeNote {
                start_tick,
                step_ticks,
                clip_ticks,
                ref mut preview_duration_ticks,
                ..
            }) => {
                let w = f32::from(grid_bounds.size.width).max(1.0);
                let frac =
                    ((f32::from(pos.x) - f32::from(grid_bounds.origin.x)) / w).clamp(0.0, 1.0);
                let end_tick_raw = (f64::from(frac) * (clip_ticks.max(1) as f64)).round() as u64;
                let step = step_ticks.max(1);
                let snapped_end = ((end_tick_raw + step / 2) / step)
                    .saturating_mul(step)
                    .min(clip_ticks);
                let max_dur = clip_ticks.saturating_sub(start_tick.as_u64()).max(1);
                let min_dur = step.min(max_dur).max(1);
                let next_dur = snapped_end
                    .saturating_sub(start_tick.as_u64())
                    .max(min_dur)
                    .min(max_dur);
                let changed = *preview_duration_ticks != next_dur;
                *preview_duration_ticks = next_dur;
                changed
            }
            Some(PianoRollDrag::VelocityStalk {
                ref mut preview_velocity,
                ..
            }) => {
                let next_vel = velocity_at_lane_y(vel_bounds, pos.y);
                let changed = *preview_velocity != next_vel;
                *preview_velocity = next_vel;
                changed
            }
            Some(PianoRollDrag::HumanizeSlider {
                ref mut preview_amount,
                ..
            }) => {
                let next_amt = humanize_amount_at_x(hum_bounds, pos.x);
                let changed = (*preview_amount - next_amt).abs() > 1e-4;
                *preview_amount = next_amt;
                changed
            }
            None => false,
        }
    }

    fn finish_drag(&mut self, pos: Option<Point<Pixels>>) -> Option<ProjectCommand> {
        if let Some(pt) = pos {
            let _ = self.update_drag_move(pt);
        }
        let finished = self.drag.take()?;
        match finished {
            PianoRollDrag::MoveNote {
                track_id,
                clip_id,
                note_id,
                orig_pitch,
                orig_start_tick,
                preview_pitch,
                preview_start_tick,
                ..
            } => {
                if preview_pitch == orig_pitch && preview_start_tick == orig_start_tick {
                    None
                } else {
                    Some(ProjectCommand::UpdateMidiNote {
                        track_id,
                        clip_id,
                        note_id,
                        patch: MidiNotePatch::move_to(preview_pitch, preview_start_tick),
                    })
                }
            }
            PianoRollDrag::ResizeNote {
                track_id,
                clip_id,
                note_id,
                orig_duration_ticks,
                preview_duration_ticks,
                ..
            } => {
                if preview_duration_ticks == orig_duration_ticks {
                    None
                } else {
                    let patch = MidiNotePatch::resize(preview_duration_ticks).ok()?;
                    Some(ProjectCommand::UpdateMidiNote {
                        track_id,
                        clip_id,
                        note_id,
                        patch,
                    })
                }
            }
            PianoRollDrag::VelocityStalk {
                track_id,
                clip_id,
                note_id,
                preview_velocity,
            } => {
                let patch = MidiNotePatch::with_velocity(preview_velocity).ok()?;
                Some(ProjectCommand::UpdateMidiNote {
                    track_id,
                    clip_id,
                    note_id,
                    patch,
                })
            }
            PianoRollDrag::HumanizeSlider {
                track_id,
                clip_id,
                groove,
                base_humanize,
                preview_amount,
            } => {
                let updated = HumanizeSpec::new(
                    base_humanize.timing_ms,
                    base_humanize.velocity_pct,
                    base_humanize.strum_ms,
                    preview_amount,
                    base_humanize.seed,
                )
                .ok()?;
                Some(ProjectCommand::SetClipGrooveHumanize {
                    track_id,
                    clip_id,
                    groove,
                    humanize: updated,
                })
            }
        }
    }
}

type CommandCallback = Box<dyn Fn(ProjectCommand, &mut Window, &mut App) + 'static>;
type ClipSelectionCallback = Box<dyn Fn(ClipId, &mut Window, &mut App) + 'static>;

const fn short_scale_mode(mode: ScaleMode) -> &'static str {
    match mode {
        ScaleMode::Ionian => "Maj",
        ScaleMode::Dorian => "Dor",
        ScaleMode::Phrygian => "Phr",
        ScaleMode::Lydian => "Lyd",
        ScaleMode::Mixolydian => "Mix",
        ScaleMode::Aeolian => "Min",
        ScaleMode::Locrian => "Loc",
        ScaleMode::HarmonicMinor => "HMin",
        ScaleMode::MelodicMinor => "MMin",
        ScaleMode::MajorPentatonic => "MajP",
        ScaleMode::MinorPentatonic => "MinP",
        ScaleMode::Blues => "Blu",
        ScaleMode::Chromatic => "Chr",
    }
}

/// Zone 3 Tab 1 — Scale-Locked Piano Roll (`RenderOnce` component backed by [`Entity<PianoRollState>`]).
#[derive(IntoElement)]
pub struct PianoRoll {
    id: ElementId,
    state: Entity<PianoRollState>,
    track: Option<Arc<TrackSnapshot>>,
    scale: Scale,
    time_signature: TimeSignature,
    ppq: u32,
    on_command: Option<CommandCallback>,
    on_select_clip: Option<ClipSelectionCallback>,
}

impl PianoRoll {
    #[must_use]
    pub fn new(
        id: impl Into<ElementId>,
        state: Entity<PianoRollState>,
        track: Option<Arc<TrackSnapshot>>,
        scale: Scale,
        time_signature: TimeSignature,
        ppq: u32,
    ) -> Self {
        Self {
            id: id.into(),
            state,
            track,
            scale,
            time_signature,
            ppq: ppq.max(8),
            on_command: None,
            on_select_clip: None,
        }
    }

    #[must_use]
    pub fn on_command(
        mut self,
        handler: impl Fn(ProjectCommand, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_command = Some(Box::new(handler));
        self
    }

    #[must_use]
    pub fn on_select_clip(
        mut self,
        handler: impl Fn(ClipId, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_select_clip = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for PianoRoll {
    #[allow(clippy::too_many_lines)]
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = StudioTheme::global_or_default(cx);
        let state_entity = self.state;
        let track = self.track;
        let scale = self.scale;
        let ts = self.time_signature;
        let session_ppq = self.ppq;
        let shared_cmd: Option<Arc<CommandCallback>> = self.on_command.map(Arc::new);
        let shared_sel_clip: Option<Arc<ClipSelectionCallback>> =
            self.on_select_clip.map(Arc::new);

        state_entity.update(cx, |st, _| {
            st.sync_with_track(track.as_deref());
        });

        let (
            grid_res,
            low_midi,
            row_count,
            selected_clip_id,
            selected_note_id,
            active_drag,
            grid_bounds_cell,
            vel_bounds_cell,
            hum_bounds_cell,
        ) = {
            let st = state_entity.read(cx);
            (
                st.config.grid_resolution,
                st.config.lowest_visible_midi,
                st.config.visible_pitch_rows,
                st.selected_clip_id.clone(),
                st.selected_note_id,
                st.drag.clone(),
                Rc::clone(&st.grid_bounds),
                Rc::clone(&st.velocity_bounds),
                Rc::clone(&st.humanize_bounds),
            )
        };

        let Some(midi_track) = track.filter(|t| t.kind == TrackKind::Midi) else {
            return div()
                .id(self.id)
                .debug_selector(|| "piano-roll-empty-state".to_owned())
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(12.0))
                .text_color(theme.text_muted)
                .child("Scale-Locked Piano Roll — Select a MIDI track to edit clips and notes.")
                .into_any_element();
        };

        let active_clip: Option<Arc<CompiledMidiClip>> = selected_clip_id
            .as_ref()
            .and_then(|cid| midi_track.clips.iter().find(|c| &c.id == cid).cloned())
            .or_else(|| midi_track.clips.first().cloned());

        // --- 1. Toolbar ---
        let clip_pills: Vec<_> = midi_track
            .clips
            .iter()
            .map(|clip| {
                let cid = clip.id.clone();
                let is_active = active_clip.as_ref().is_some_and(|ac| ac.id == cid);
                let pill_sel = piano_roll_clip_pill_selector(&cid);
                let label = format!(
                    "{} ({}..{})",
                    clip.name,
                    clip.bar_start,
                    clip.end_bar_exclusive()
                );
                let st_handle = state_entity.clone();
                let on_sel_cb = shared_sel_clip.clone();

                div()
                    .id(SharedString::from(format!("wrap-{pill_sel}")))
                    .debug_selector(move || pill_sel.clone())
                    .child(
                        StudioButton::new(SharedString::from(format!("btn-clip-{cid}")), label)
                            .size(StudioButtonSize::Compact)
                            .active(is_active)
                            .on_click(move |_: &ClickEvent, window, cx| {
                                st_handle.update(cx, |st, cx| {
                                    st.select_clip(Some(cid.clone()));
                                    cx.notify();
                                });
                                if let Some(ref cb) = on_sel_cb {
                                    cb(cid.clone(), window, cx);
                                }
                            }),
                    )
                    .into_any_element()
            })
            .collect();

        let add_clip_btn = {
            let trk_for_add = Arc::clone(&midi_track);
            let st_for_add = state_entity.clone();
            let cmd_cb = shared_cmd.clone();
            let sel_cb = shared_sel_clip.clone();
            StudioButton::new("piano-roll-add-clip-btn", "+ Clip")
                .size(StudioButtonSize::Compact)
                .variant(StudioButtonVariant::Primary)
                .debug_selector("piano-roll-add-clip-btn")
                .on_click(move |_: &ClickEvent, window, cx| {
                    let res = st_for_add.read(cx).grid_resolution();
                    if let Ok(new_clip) = build_next_empty_clip(&trk_for_add, session_ppq, res) {
                        let new_id = new_clip.id.clone();
                        st_for_add.update(cx, |st, cx| {
                            st.select_clip(Some(new_id.clone()));
                            cx.notify();
                        });
                        if let Some(ref scb) = sel_cb {
                            scb(new_id, window, cx);
                        }
                        if let Some(ref cb) = cmd_cb {
                            cb(
                                ProjectCommand::UpsertMidiClip {
                                    track_id: trk_for_add.id.clone(),
                                    clip: new_clip,
                                },
                                window,
                                cx,
                            );
                        }
                    }
                })
        };

        let grid_buttons: Vec<_> = [
            (GridResolution::Eighth, "piano-roll-grid-1-8"),
            (GridResolution::Sixteenth, "piano-roll-grid-1-16"),
            (GridResolution::ThirtySecond, "piano-roll-grid-1-32"),
        ]
        .into_iter()
        .map(|(res, selector)| {
            let st_res = state_entity.clone();
            StudioButton::new(selector, res.as_ratio_str())
                .size(StudioButtonSize::Compact)
                .active(grid_res == res)
                .debug_selector(selector)
                .on_click(move |_: &ClickEvent, _, cx| {
                    st_res.update(cx, |st, cx| {
                        st.set_grid_resolution(res);
                        cx.notify();
                    });
                })
                .into_any_element()
        })
        .collect();

        let oct_down_btn = {
            let st_oct = state_entity.clone();
            StudioButton::new("piano-roll-oct-down", "Oct-")
                .size(StudioButtonSize::Compact)
                .variant(StudioButtonVariant::Ghost)
                .debug_selector("piano-roll-oct-down")
                .on_click(move |_: &ClickEvent, _, cx| {
                    st_oct.update(cx, |st, cx| {
                        st.config.shift_octave(-12);
                        cx.notify();
                    });
                })
        };
        let oct_up_btn = {
            let st_oct = state_entity.clone();
            StudioButton::new("piano-roll-oct-up", "Oct+")
                .size(StudioButtonSize::Compact)
                .variant(StudioButtonVariant::Ghost)
                .debug_selector("piano-roll-oct-up")
                .on_click(move |_: &ClickEvent, _, cx| {
                    st_oct.update(cx, |st, cx| {
                        st.config.shift_octave(12);
                        cx.notify();
                    });
                })
        };

        let is_perc = midi_track.is_percussion();
        let clip_mode = active_clip
            .as_ref()
            .map_or(ScoreClipMode::Notes, |c| c.mode);
        let scale_badge_text = if is_perc || clip_mode == ScoreClipMode::Grid {
            "Drum Grid (No Snap)".to_owned()
        } else if scale.scale_lock {
            format!("Scale Lock: {} {}", scale.root, short_scale_mode(scale.mode))
        } else {
            format!("Chromatic ({} {})", scale.root, short_scale_mode(scale.mode))
        };

        let diag_count = midi_track.score_diagnostics.len();
        let has_error_diag = midi_track
            .score_diagnostics
            .iter()
            .any(|d| d.severity == ScoreDiagnosticSeverity::Error);

        // Groove / Humanize % control
        let displayed_humanize_amt = match (&active_drag, &active_clip) {
            (Some(PianoRollDrag::HumanizeSlider { preview_amount, .. }), _) => *preview_amount,
            (_, Some(clip)) => clip.humanize.amount,
            (_, None) => 1.0,
        };
        let humanize_pct_text = format!("Humanize {:.0}%", (displayed_humanize_amt * 100.0).round());

        let hum_dec_btn = {
            let clip_opt = active_clip.clone();
            let trk_id = midi_track.id.clone();
            let cmd_cb = shared_cmd.clone();
            StudioButton::new("piano-roll-humanize-dec", "-")
                .size(StudioButtonSize::Compact)
                .disabled(active_clip.is_none())
                .debug_selector("piano-roll-humanize-dec")
                .on_click(move |_: &ClickEvent, window, cx| {
                    if let (Some(clip), Some(cb)) = (&clip_opt, &cmd_cb) {
                        let next_amt = (clip.humanize.amount - 0.1).clamp(0.0, 1.0);
                        if let Ok(spec) = HumanizeSpec::new(
                            clip.humanize.timing_ms,
                            clip.humanize.velocity_pct,
                            clip.humanize.strum_ms,
                            next_amt,
                            clip.humanize.seed,
                        ) {
                            cb(
                                ProjectCommand::SetClipGrooveHumanize {
                                    track_id: trk_id.clone(),
                                    clip_id: clip.id.clone(),
                                    groove: clip.groove.as_ref().map(ToString::to_string),
                                    humanize: spec,
                                },
                                window,
                                cx,
                            );
                        }
                    }
                })
        };

        let hum_inc_btn = {
            let clip_opt = active_clip.clone();
            let trk_id = midi_track.id.clone();
            let cmd_cb = shared_cmd.clone();
            StudioButton::new("piano-roll-humanize-inc", "+")
                .size(StudioButtonSize::Compact)
                .disabled(active_clip.is_none())
                .debug_selector("piano-roll-humanize-inc")
                .on_click(move |_: &ClickEvent, window, cx| {
                    if let (Some(clip), Some(cb)) = (&clip_opt, &cmd_cb) {
                        let next_amt = (clip.humanize.amount + 0.1).clamp(0.0, 1.0);
                        if let Ok(spec) = HumanizeSpec::new(
                            clip.humanize.timing_ms,
                            clip.humanize.velocity_pct,
                            clip.humanize.strum_ms,
                            next_amt,
                            clip.humanize.seed,
                        ) {
                            cb(
                                ProjectCommand::SetClipGrooveHumanize {
                                    track_id: trk_id.clone(),
                                    clip_id: clip.id.clone(),
                                    groove: clip.groove.as_ref().map(ToString::to_string),
                                    humanize: spec,
                                },
                                window,
                                cx,
                            );
                        }
                    }
                })
        };

        let hum_bounds_for_prepaint = Rc::clone(&hum_bounds_cell);
        let hum_slider_canvas = canvas(
            move |bounds, _, _| {
                hum_bounds_for_prepaint.set(bounds);
                bounds
            },
            move |bounds, _, window, cx| {
                let theme = StudioTheme::global_or_default(cx);
                let ox = f32::from(bounds.origin.x);
                let oy = f32::from(bounds.origin.y);
                let w = f32::from(bounds.size.width).max(1.0);
                let h = f32::from(bounds.size.height).max(1.0);
                let track_h = 6.0_f32.min(h);
                let ty = oy + (h - track_h) * 0.5;
                window.paint_quad(fill(
                    Bounds::new(point(px(ox), px(ty)), size(px(w), px(track_h))),
                    theme.meter_trough,
                ));
                let fill_w = displayed_humanize_amt.clamp(0.0, 1.0) * w;
                window.paint_quad(fill(
                    Bounds::new(point(px(ox), px(ty)), size(px(fill_w), px(track_h))),
                    theme.accent_loop,
                ));
            },
        )
        .size_full();

        let mut hum_slider = div()
            .id("piano-roll-humanize-slider")
            .debug_selector(|| "piano-roll-humanize-slider".to_owned())
            .w(px(64.0))
            .h(px(18.0))
            .cursor(if active_clip.is_some() {
                CursorStyle::PointingHand
            } else {
                CursorStyle::Arrow
            })
            .child(hum_slider_canvas);

        if let Some(ref clip_for_hum) = active_clip {
            let clip_for_hum = Arc::clone(clip_for_hum);
            let trk_id = midi_track.id.clone();
            let st_hum = state_entity.clone();
            let bounds_ref = Rc::clone(&hum_bounds_cell);
            hum_slider = hum_slider.on_mouse_down(
                MouseButton::Left,
                move |evt: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    let amt = humanize_amount_at_x(bounds_ref.get(), evt.position.x);
                    st_hum.update(cx, |st, cx| {
                        st.drag = Some(PianoRollDrag::HumanizeSlider {
                            track_id: trk_id.clone(),
                            clip_id: clip_for_hum.id.clone(),
                            groove: clip_for_hum.groove.as_ref().map(ToString::to_string),
                            base_humanize: clip_for_hum.humanize,
                            preview_amount: amt,
                        });
                        cx.notify();
                    });
                },
            );
        }

        let delete_note_btn = {
            let clip_opt = active_clip.clone();
            let trk_id = midi_track.id.clone();
            let st_del = state_entity.clone();
            let cmd_cb = shared_cmd.clone();
            StudioButton::new("piano-roll-delete-note-btn", "Del")
                .size(StudioButtonSize::Compact)
                .variant(StudioButtonVariant::Danger)
                .disabled(selected_note_id.is_none() || active_clip.is_none())
                .debug_selector("piano-roll-delete-note-btn")
                .on_click(move |_: &ClickEvent, window, cx| {
                    if let (Some(clip), Some(note_id), Some(cb)) =
                        (&clip_opt, selected_note_id, &cmd_cb)
                    {
                        st_del.update(cx, |st, cx| {
                            st.select_note(None);
                            cx.notify();
                        });
                        cb(
                            ProjectCommand::DeleteMidiNote {
                                track_id: trk_id.clone(),
                                clip_id: clip.id.clone(),
                                note_id,
                            },
                            window,
                            cx,
                        );
                    }
                })
        };

        let mut right_toolbar = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(2.0))
                    .children(grid_buttons),
            )
            .child(oct_down_btn)
            .child(oct_up_btn)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(3.0))
                    .child(
                        div()
                            .id("piano-roll-humanize-label")
                            .debug_selector(|| "piano-roll-humanize-label".to_owned())
                            .text_size(px(10.0))
                            .text_color(theme.text_secondary)
                            .child(SharedString::from(humanize_pct_text)),
                    )
                    .child(hum_dec_btn)
                    .child(hum_slider)
                    .child(hum_inc_btn),
            )
            .child(delete_note_btn)
            .child(
                div()
                    .id("piano-roll-scale-badge")
                    .debug_selector(|| "piano-roll-scale-badge".to_owned())
                    .px(px(6.0))
                    .py(px(2.0))
                    .rounded(px(3.0))
                    .bg(if scale.scale_lock && !is_perc && clip_mode != ScoreClipMode::Grid {
                        theme.panel_active
                    } else {
                        theme.surface_input
                    })
                    .border_1()
                    .border_color(if scale.scale_lock && !is_perc && clip_mode != ScoreClipMode::Grid
                    {
                        theme.accent_primary
                    } else {
                        theme.border_subtle
                    })
                    .text_size(px(10.0))
                    .text_color(theme.text_primary)
                    .child(SharedString::from(scale_badge_text)),
            );

        if diag_count > 0 {
            let first_msg = midi_track
                .score_diagnostics
                .first()
                .map_or_else(String::new, |d| {
                    if let Some(suggested) = d.suggested_pitch {
                        format!("{} (-> {suggested})", d.message)
                    } else {
                        d.message.to_string()
                    }
                });
            let badge_color = if has_error_diag {
                theme.accent_danger
            } else {
                theme.accent_solo
            };
            right_toolbar = right_toolbar.child(
                div()
                    .id("piano-roll-diagnostics-badge")
                    .debug_selector(|| "piano-roll-diagnostics-badge".to_owned())
                    .px(px(6.0))
                    .py(px(2.0))
                    .rounded(px(3.0))
                    .bg(theme.surface_input)
                    .border_1()
                    .border_color(badge_color)
                    .text_size(px(10.0))
                    .text_color(badge_color)
                    .child(SharedString::from(format!("! {diag_count}: {first_msg}"))),
            );
        }

        let toolbar = div()
            .id("piano-roll-toolbar")
            .debug_selector(|| "piano-roll-toolbar".to_owned())
            .h(px(26.0))
            .w_full()
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(6.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.0))
                    .overflow_hidden()
                    .children(clip_pills)
                    .child(add_clip_btn),
            )
            .child(right_toolbar);

        // If MIDI track currently has 0 clips, show a focused empty-clips callout beneath the toolbar.
        let Some(clip) = active_clip else {
            return div()
                .id(self.id)
                .debug_selector(|| "piano-roll-root".to_owned())
                .size_full()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(toolbar)
                .child(
                    div()
                        .id("piano-roll-no-clips")
                        .debug_selector(|| "piano-roll-no-clips".to_owned())
                        .flex_1()
                        .rounded(px(4.0))
                        .bg(theme.surface_canvas)
                        .border_1()
                        .border_color(theme.border_subtle)
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(11.0))
                        .text_color(theme.text_muted)
                        .child(SharedString::from(format!(
                            "Track '{}' has 0 MIDI clips — Click [+ Clip] above to create a 4-bar Notes clip.",
                            midi_track.name
                        ))),
                )
                .into_any_element();
        };

        // --- 2. Pitch Gutter & Note Grid ---
        let top_midi = low_midi
            .saturating_add(row_count.saturating_sub(1))
            .min(127);
        let pitch_rows: Vec<_> = (0..row_count)
            .map(|row_idx| {
                let midi = top_midi.saturating_sub(row_idx);
                let pitch = Pitch::from_midi(midi).unwrap_or(Pitch::MIDDLE_C);
                let in_scale = is_pitch_row_in_scale(pitch, scale, is_perc, clip.mode);
                let is_root = !is_perc
                    && clip.mode != ScoreClipMode::Grid
                    && pitch.pitch_class() == scale.root;
                let row_label = if is_perc || clip.mode == ScoreClipMode::Grid {
                    match drum_pad_label(pitch) {
                        Some(pad) => format!("{pad} {pitch}"),
                        None => pitch.to_string(),
                    }
                } else {
                    pitch.to_string()
                };
                let row_sel = piano_roll_pitch_row_selector(midi);

                div()
                    .id(SharedString::from(row_sel.clone()))
                    .debug_selector(move || row_sel.clone())
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .px(px(4.0))
                    .bg(if is_root {
                        theme.panel_active
                    } else if in_scale {
                        theme.panel_secondary
                    } else {
                        theme.surface_chrome
                    })
                    .border_b_1()
                    .border_color(theme.border_subtle)
                    .flex()
                    .items_center()
                    .justify_end()
                    .overflow_hidden()
                    .text_size(px(9.0))
                    .text_color(if is_root {
                        theme.accent_primary
                    } else if in_scale || is_perc || clip.mode == ScoreClipMode::Grid {
                        theme.text_primary
                    } else {
                        theme.text_muted
                    })
                    .child(SharedString::from(row_label))
                    .into_any_element()
            })
            .collect();

        let clip_ticks = clip.clip_duration_ticks(ts).max(1);
        let step_ticks = grid_res.step_ticks(clip.ppq).max(1);
        let ticks_per_beat = u64::from(ts.ticks_per_beat(clip.ppq).max(1));
        let ticks_per_bar = ts.ticks_per_bar(clip.ppq).max(1);

        let grid_bounds_prepaint = Rc::clone(&grid_bounds_cell);
        let clip_for_grid_paint = Arc::clone(&clip);
        let drag_for_grid_paint = active_drag.clone();
        let grid_canvas = canvas(
            move |bounds, _, _| {
                grid_bounds_prepaint.set(bounds);
                bounds
            },
            move |bounds, _, window, cx| {
                let theme = StudioTheme::global_or_default(cx);
                let ox = f32::from(bounds.origin.x);
                let oy = f32::from(bounds.origin.y);
                let gw = f32::from(bounds.size.width);
                let gh = f32::from(bounds.size.height);
                if gw <= 1.0 || gh <= 1.0 || row_count == 0 {
                    return;
                }

                let row_h = gh / f32::from(row_count);
                // 2a. Horizontal pitch row bands (Scale-Lock highlighted on pitched tracks).
                for r in 0..row_count {
                    let midi = top_midi.saturating_sub(r);
                    let pitch = Pitch::from_midi(midi).unwrap_or(Pitch::MIDDLE_C);
                    let in_scale =
                        is_pitch_row_in_scale(pitch, scale, is_perc, clip_for_grid_paint.mode);
                    let is_root = !is_perc
                        && clip_for_grid_paint.mode != ScoreClipMode::Grid
                        && pitch.pitch_class() == scale.root;
                    let ry = oy + f32::from(r) * row_h;
                    let bg = if is_root {
                        theme.panel_active
                    } else if in_scale {
                        theme.panel_secondary
                    } else if (is_perc || clip_for_grid_paint.mode == ScoreClipMode::Grid)
                        && r % 2 == 0
                    {
                        theme.panel_primary
                    } else {
                        theme.surface_canvas
                    };
                    window.paint_quad(fill(
                        Bounds::new(point(px(ox), px(ry)), size(px(gw), px(row_h))),
                        bg,
                    ));
                    window.paint_quad(fill(
                        Bounds::new(
                            point(px(ox), px(ry + row_h - 0.5)),
                            size(px(gw), px(0.5)),
                        ),
                        theme.border_subtle,
                    ));
                }

                // 2b. Vertical step / beat / bar grid lines.
                let total_f = clip_ticks as f32;
                let max_steps = (clip_ticks / step_ticks).min(1_024);
                for s in 0..=max_steps {
                    let tick_pos = s.saturating_mul(step_ticks);
                    if tick_pos > clip_ticks {
                        break;
                    }
                    let lx = ox + (tick_pos as f32 / total_f) * gw;
                    let is_bar = tick_pos.is_multiple_of(ticks_per_bar);
                    let is_beat = tick_pos.is_multiple_of(ticks_per_beat);
                    let line_color = if is_bar {
                        theme.border_strong
                    } else if is_beat {
                        theme.panel_hover
                    } else {
                        theme.border_subtle
                    };
                    window.paint_quad(fill(
                        Bounds::new(
                            point(px(lx), px(oy)),
                            size(px(if is_bar { 1.5 } else { 0.75 }), px(gh)),
                        ),
                        line_color,
                    ));
                }

                // 2c. Compiled / previewed MIDI note rectangles + right resize handles.
                for note in clip_for_grid_paint.notes.iter() {
                    let (draw_pitch, draw_tick, draw_dur) = match &drag_for_grid_paint {
                        Some(PianoRollDrag::MoveNote {
                            note_id,
                            preview_pitch,
                            preview_start_tick,
                            duration_ticks,
                            ..
                        }) if *note_id == note.id => {
                            (*preview_pitch, preview_start_tick.as_u64(), *duration_ticks)
                        }
                        Some(PianoRollDrag::ResizeNote {
                            note_id,
                            start_tick,
                            preview_duration_ticks,
                            ..
                        }) if *note_id == note.id => {
                            (note.pitch, start_tick.as_u64(), *preview_duration_ticks)
                        }
                        _ => (note.pitch, note.authored_start_tick.as_u64(), note.duration_ticks),
                    };

                    if let Some(nr) = note_rect_in_bounds(
                        bounds,
                        draw_tick,
                        draw_dur,
                        draw_pitch,
                        clip_ticks,
                        low_midi,
                        row_count,
                    ) {
                        let is_sel = selected_note_id == Some(note.id);
                        let fill_color = if is_sel {
                            theme.accent_play
                        } else {
                            theme.accent_primary
                        };
                        window.paint_quad(fill(nr, fill_color));

                        // Right resize handle grip
                        let nw = f32::from(nr.size.width);
                        let handle_w = (nw * 0.25).clamp(3.0, 6.0).min(nw);
                        let hx = f32::from(nr.origin.x) + nw - handle_w;
                        window.paint_quad(fill(
                            Bounds::new(
                                point(px(hx), nr.origin.y),
                                size(px(handle_w), nr.size.height),
                            ),
                            theme.text_on_accent,
                        ));
                    }
                }
            },
        )
        .size_full();

        let grid_note_down = {
            let clip_down = Arc::clone(&clip);
            let trk_id = midi_track.id.clone();
            let st_down = state_entity.clone();
            let cmd_cb = shared_cmd.clone();
            let gb_ref = Rc::clone(&grid_bounds_cell);
            move |evt: &MouseDownEvent, window: &mut Window, cx: &mut App| {
                cx.stop_propagation();
                let bounds = gb_ref.get();
                let mx = f32::from(evt.position.x);
                let my = f32::from(evt.position.y);

                // Hit-test existing notes (reverse order = topmost first).
                for note in clip_down.notes.iter().rev() {
                    if let Some(nr) = note_rect_in_bounds(
                        bounds,
                        note.authored_start_tick.as_u64(),
                        note.duration_ticks,
                        note.pitch,
                        clip_ticks,
                        low_midi,
                        row_count,
                    ) {
                        let left_x = f32::from(nr.origin.x);
                        let right_x = left_x + f32::from(nr.size.width);
                        let top_y = f32::from(nr.origin.y) - 1.0;
                        let bot_y = top_y + f32::from(nr.size.height) + 2.0;
                        if mx >= left_x && mx <= right_x + 2.0 && my >= top_y && my <= bot_y {
                            let resize_w = (f32::from(nr.size.width) * 0.35).clamp(4.0, 8.0);
                            if mx >= right_x - resize_w {
                                st_down.update(cx, |st, cx| {
                                    st.selected_note_id = Some(note.id);
                                    st.drag = Some(PianoRollDrag::ResizeNote {
                                        track_id: trk_id.clone(),
                                        clip_id: clip_down.id.clone(),
                                        note_id: note.id,
                                        start_tick: note.authored_start_tick,
                                        orig_duration_ticks: note.duration_ticks,
                                        preview_duration_ticks: note.duration_ticks,
                                        step_ticks,
                                        clip_ticks,
                                    });
                                    cx.notify();
                                });
                            } else {
                                let click_tick = tick_at_grid_x(bounds, evt.position.x, clip_ticks);
                                let grab_offset =
                                    click_tick.saturating_sub(note.authored_start_tick.as_u64());
                                st_down.update(cx, |st, cx| {
                                    st.selected_note_id = Some(note.id);
                                    st.drag = Some(PianoRollDrag::MoveNote {
                                        track_id: trk_id.clone(),
                                        clip_id: clip_down.id.clone(),
                                        note_id: note.id,
                                        grab_offset_ticks: grab_offset,
                                        duration_ticks: note.duration_ticks,
                                        orig_pitch: note.pitch,
                                        orig_start_tick: note.authored_start_tick,
                                        preview_pitch: note.pitch,
                                        preview_start_tick: note.authored_start_tick,
                                        step_ticks,
                                        clip_ticks,
                                        scale,
                                        is_percussion: is_perc,
                                        clip_mode: clip_down.mode,
                                    });
                                    cx.notify();
                                });
                            }
                            return;
                        }
                    }
                }

                // Empty grid cell -> Draw quantized (and Scale-Lock snapped) MIDI note!
                let Some(raw_pitch) = pitch_at_grid_y(bounds, evt.position.y, low_midi, row_count)
                else {
                    return;
                };
                let snapped_pitch =
                    resolve_note_draw_pitch(raw_pitch, scale, is_perc, clip_down.mode);
                let raw_tick = tick_at_grid_x(bounds, evt.position.x, clip_ticks);
                let start_tick = (raw_tick / step_ticks)
                    .saturating_mul(step_ticks)
                    .min(clip_ticks.saturating_sub(1));
                let dur = step_ticks
                    .min(clip_ticks.saturating_sub(start_tick))
                    .max(1);
                if let (Ok(spec), Some(cb)) = (
                    MidiNoteSpec::new(
                        None,
                        snapped_pitch,
                        Tick(start_tick),
                        dur,
                        DEFAULT_MIDI_VELOCITY,
                    ),
                    &cmd_cb,
                ) {
                    let expected_id = clip_down.next_note_id();
                    st_down.update(cx, |st, cx| {
                        st.selected_note_id = Some(expected_id);
                        st.drag = None;
                        cx.notify();
                    });
                    cb(
                        ProjectCommand::AddMidiNote {
                            track_id: trk_id.clone(),
                            clip_id: clip_down.id.clone(),
                            note: spec,
                        },
                        window,
                        cx,
                    );
                }
            }
        };

        let grid_right_down = {
            let clip_r = Arc::clone(&clip);
            let trk_id = midi_track.id.clone();
            let st_r = state_entity.clone();
            let cmd_cb = shared_cmd.clone();
            let gb_ref = Rc::clone(&grid_bounds_cell);
            move |evt: &MouseDownEvent, window: &mut Window, cx: &mut App| {
                cx.stop_propagation();
                let bounds = gb_ref.get();
                let mx = f32::from(evt.position.x);
                let my = f32::from(evt.position.y);
                for note in clip_r.notes.iter().rev() {
                    if let Some(nr) = note_rect_in_bounds(
                        bounds,
                        note.authored_start_tick.as_u64(),
                        note.duration_ticks,
                        note.pitch,
                        clip_ticks,
                        low_midi,
                        row_count,
                    ) {
                        let left_x = f32::from(nr.origin.x);
                        let right_x = left_x + f32::from(nr.size.width);
                        let top_y = f32::from(nr.origin.y) - 1.0;
                        let bot_y = top_y + f32::from(nr.size.height) + 2.0;
                        if mx >= left_x && mx <= right_x + 2.0 && my >= top_y && my <= bot_y {
                            st_r.update(cx, |st, cx| {
                                if st.selected_note_id == Some(note.id) {
                                    st.selected_note_id = None;
                                }
                                st.drag = None;
                                cx.notify();
                            });
                            if let Some(ref cb) = cmd_cb {
                                cb(
                                    ProjectCommand::DeleteMidiNote {
                                        track_id: trk_id.clone(),
                                        clip_id: clip_r.id.clone(),
                                        note_id: note.id,
                                    },
                                    window,
                                    cx,
                                );
                            }
                            return;
                        }
                    }
                }
            }
        };

        let note_grid_row = div()
            .flex_1()
            .min_h(px(72.0))
            .w_full()
            .rounded(px(4.0))
            .border_1()
            .border_color(theme.border_strong)
            .flex()
            .flex_row()
            .overflow_hidden()
            .child(
                div()
                    .id("piano-roll-pitch-gutter")
                    .debug_selector(|| "piano-roll-pitch-gutter".to_owned())
                    .w(px(PITCH_GUTTER_WIDTH_PX))
                    .h_full()
                    .flex_shrink_0()
                    .border_r_1()
                    .border_color(theme.border_strong)
                    .flex()
                    .flex_col()
                    .children(pitch_rows),
            )
            .child(
                div()
                    .id("piano-roll-note-grid")
                    .debug_selector(|| "piano-roll-note-grid".to_owned())
                    .flex_1()
                    .h_full()
                    .relative()
                    .cursor(CursorStyle::Crosshair)
                    .on_mouse_down(MouseButton::Left, grid_note_down)
                    .on_mouse_down(MouseButton::Right, grid_right_down)
                    .child(grid_canvas),
            );

        // --- 3. Velocity Lane ---
        let vel_bounds_prepaint = Rc::clone(&vel_bounds_cell);
        let clip_for_vel_paint = Arc::clone(&clip);
        let drag_for_vel_paint = active_drag;
        let vel_canvas = canvas(
            move |bounds, _, _| {
                vel_bounds_prepaint.set(bounds);
                bounds
            },
            move |bounds, _, window, cx| {
                let theme = StudioTheme::global_or_default(cx);
                let ox = f32::from(bounds.origin.x);
                let oy = f32::from(bounds.origin.y);
                let vw = f32::from(bounds.size.width);
                let vh = f32::from(bounds.size.height);
                if vw <= 1.0 || vh <= 1.0 {
                    return;
                }

                // Mid-velocity reference guide (`64`).
                window.paint_quad(fill(
                    Bounds::new(point(px(ox), px(oy + vh * 0.5)), size(px(vw), px(0.5))),
                    theme.border_subtle,
                ));

                let total_f = clip_ticks as f32;
                let pad = 3.0_f32;
                let usable_h = (vh - pad * 2.0).max(2.0);

                for note in clip_for_vel_paint.notes.iter() {
                    let vel = match &drag_for_vel_paint {
                        Some(PianoRollDrag::VelocityStalk {
                            note_id,
                            preview_velocity,
                            ..
                        }) if *note_id == note.id => *preview_velocity,
                        _ => note.authored_velocity,
                    };
                    let sx = ox + (note.authored_start_tick.as_u64() as f32 / total_f) * vw;
                    if sx >= ox + vw {
                        continue;
                    }
                    let ratio =
                        f32::from(vel.clamp(MIN_MIDI_VELOCITY, MAX_MIDI_VELOCITY) - 1) / 126.0;
                    let stalk_h = (ratio * usable_h).max(2.0);
                    let top_y = oy + vh - pad - stalk_h;
                    let is_sel = selected_note_id == Some(note.id);
                    let stalk_color = if is_sel {
                        theme.accent_play
                    } else {
                        theme.accent_primary
                    };
                    window.paint_quad(fill(
                        Bounds::new(point(px(sx), px(top_y)), size(px(3.5), px(stalk_h))),
                        stalk_color,
                    ));
                    window.paint_quad(fill(
                        Bounds::new(
                            point(px((sx - 1.25).max(ox)), px((top_y - 1.5).max(oy))),
                            size(px(6.0), px(4.0)),
                        ),
                        stalk_color,
                    ));
                }
            },
        )
        .size_full();

        let vel_mouse_down = {
            let clip_vel = Arc::clone(&clip);
            let trk_id = midi_track.id.clone();
            let st_vel = state_entity.clone();
            let vb_ref = Rc::clone(&vel_bounds_cell);
            move |evt: &MouseDownEvent, _: &mut Window, cx: &mut App| {
                cx.stop_propagation();
                let vb = vb_ref.get();
                let vw = f32::from(vb.size.width).max(1.0);
                let ox = f32::from(vb.origin.x);
                let mx = f32::from(evt.position.x);
                let total_f = clip_ticks as f32;

                // Pick closest velocity stalk within 14px horizontal hit tolerance.
                let mut best: Option<(NoteId, f32)> = None;
                for note in clip_vel.notes.iter() {
                    let sx = ox + (note.authored_start_tick.as_u64() as f32 / total_f) * vw + 2.0;
                    let dist = (mx - sx).abs();
                    if dist <= 14.0
                        && best.is_none_or(|(_, best_d)| dist < best_d)
                    {
                        best = Some((note.id, dist));
                    }
                }
                if let Some((hit_note_id, _)) = best {
                    let target_vel = velocity_at_lane_y(vb, evt.position.y);
                    st_vel.update(cx, |st, cx| {
                        st.selected_note_id = Some(hit_note_id);
                        st.drag = Some(PianoRollDrag::VelocityStalk {
                            track_id: trk_id.clone(),
                            clip_id: clip_vel.id.clone(),
                            note_id: hit_note_id,
                            preview_velocity: target_vel,
                        });
                        cx.notify();
                    });
                }
            }
        };

        let velocity_row = div()
            .h(px(42.0))
            .w_full()
            .flex_shrink_0()
            .rounded(px(4.0))
            .bg(theme.surface_canvas)
            .border_1()
            .border_color(theme.border_subtle)
            .flex()
            .flex_row()
            .overflow_hidden()
            .child(
                div()
                    .w(px(PITCH_GUTTER_WIDTH_PX))
                    .h_full()
                    .flex_shrink_0()
                    .px(px(4.0))
                    .bg(theme.surface_chrome)
                    .border_r_1()
                    .border_color(theme.border_strong)
                    .flex()
                    .items_center()
                    .justify_end()
                    .text_size(px(9.0))
                    .text_color(theme.text_secondary)
                    .child("VEL"),
            )
            .child(
                div()
                    .id("piano-roll-velocity-lane")
                    .debug_selector(|| "piano-roll-velocity-lane".to_owned())
                    .flex_1()
                    .h_full()
                    .relative()
                    .cursor(CursorStyle::PointingHand)
                    .on_mouse_down(MouseButton::Left, vel_mouse_down)
                    .child(vel_canvas),
            );

        // --- Root Container (captures drag move & mouse-up inside and outside child sub-lanes) ---
        let st_move = state_entity.clone();
        let st_up = state_entity.clone();
        let cmd_up = shared_cmd.clone();
        let st_up_out = state_entity;
        let cmd_up_out = shared_cmd;

        div()
            .id(self.id)
            .debug_selector(|| "piano-roll-root".to_owned())
            .size_full()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .on_mouse_move(move |evt: &MouseMoveEvent, _, cx| {
                st_move.update(cx, |st, cx| {
                    if st.update_drag_move(evt.position) {
                        cx.notify();
                    }
                });
            })
            .on_mouse_up(
                MouseButton::Left,
                move |evt: &MouseUpEvent, window, cx| {
                    let pending_cmd = st_up.update(cx, |st, cx| {
                        let res = st.finish_drag(Some(evt.position));
                        cx.notify();
                        res
                    });
                    if let (Some(cmd), Some(cb)) = (pending_cmd, &cmd_up) {
                        cb(cmd, window, cx);
                    }
                },
            )
            .on_mouse_up_out(
                MouseButton::Left,
                move |evt: &MouseUpEvent, window, cx| {
                    let pending_cmd = st_up_out.update(cx, |st, cx| {
                        let res = st.finish_drag(Some(evt.position));
                        cx.notify();
                        res
                    });
                    if let (Some(cmd), Some(cb)) = (pending_cmd, &cmd_up_out) {
                        cb(cmd, window, cx);
                    }
                },
            )
            .child(toolbar)
            .child(note_grid_row)
            .child(velocity_row)
            .into_any_element()
    }
}
