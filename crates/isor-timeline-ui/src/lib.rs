//! Song-Block ruler, Global Chord Track, MIDI clip arrangement lanes, and Scale-Locked Piano Roll.

pub mod chord_track;
pub mod clip_lane;
pub mod error;
pub mod piano_roll;
pub mod ruler;
pub mod transport_clock;
pub mod waveform;

pub use chord_track::{ChordTrackStrip, chord_horizontal_offset_px, chord_pill_selector};
pub use clip_lane::{
    MidiClipLane, TimelinePlayheadOverlay, clip_horizontal_bounds_px, midi_clip_selector,
};
pub use error::TimelineUiError;
pub use piano_roll::{
    DEFAULT_LOWEST_VISIBLE_MIDI, DEFAULT_PIANO_ROLL_PX_PER_BAR, DEFAULT_VISIBLE_PITCH_ROWS,
    MAX_VISIBLE_PITCH_ROWS, MIN_VISIBLE_PITCH_ROWS, PERCUSSION_LOWEST_VISIBLE_MIDI,
    PITCH_GUTTER_WIDTH_PX, PianoRoll, PianoRollConfig, PianoRollState, build_next_empty_clip,
    drum_pad_label, is_pitch_row_in_scale, piano_roll_clip_pill_selector,
    piano_roll_pitch_row_selector, resolve_note_draw_pitch,
};
pub use ruler::{
    SongBlockRuler, loop_horizontal_bounds_px, section_block_selector,
    section_horizontal_bounds_px, toggle_or_init_loop_range, toggle_section_loop_range,
};
pub use transport_clock::{
    PlayheadPaintProbe, PlayheadProjection, bar_beat_to_bars_from_start, build_transport_tempo_map,
    format_bar_beat_tick, format_dual_playhead_clock, format_wall_clock_ms, playhead_x_px,
    project_playhead, sample_to_session_tick, samples_to_elapsed_ms, sanitize_ppq,
    sanitize_sample_rate,
};
pub use waveform::{
    AudioClipLane, TimelineDropEvent, WaveformMipmapElement, WaveformPaintProbe,
    audio_clip_horizontal_bounds_px, audio_clip_selector, filter_supported_media_paths,
    waveform_element_selector,
};
