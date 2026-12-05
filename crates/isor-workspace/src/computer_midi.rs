use std::collections::BTreeMap;

use isor_core::Pitch;
use isor_protocol::{LiveMidiMessage, MAX_MIDI_VELOCITY, MIN_MIDI_VELOCITY, MidiChannel};

/// Default `Cmd+K` computer keyboard base MIDI note (`C4 = 60`).
pub const DEFAULT_BASE_MIDI: u8 = 60;
/// Lowest base octave anchor (`C-1 = 0`).
pub const MIN_BASE_MIDI: u8 = 0;
/// Highest base octave anchor (`C8 = 108`, keeping `+17` semitones at `F9 = 125 <= 127`).
pub const MAX_BASE_MIDI: u8 = 108;
/// Default `Cmd+K` Note-On velocity (`100`).
pub const DEFAULT_COMPUTER_MIDI_VELOCITY: u8 = 100;
/// Velocity step size for `C` / `V` adjustments (`16`, clamped to `1..=127`).
pub const VELOCITY_STEP: u8 = 16;

/// Canonical 18-key DAW chromatic QWERTY mapping (`+0..=+17` semitones from base C).
pub const QWERTY_CHROMATIC_KEYS: [(&str, u8); 18] = [
    ("a", 0),
    ("w", 1),
    ("s", 2),
    ("e", 3),
    ("d", 4),
    ("f", 5),
    ("t", 6),
    ("g", 7),
    ("y", 8),
    ("h", 9),
    ("u", 10),
    ("j", 11),
    ("k", 12),
    ("o", 13),
    ("l", 14),
    ("p", 15),
    (";", 16),
    ("'", 17),
];

/// Deterministic result of processing a `KeyDownEvent` in [`ComputerMidiController`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ComputerMidiKeyOutcome {
    /// Key is not part of the `Cmd+K` musical typing keymap or controller is disarmed.
    Unhandled,
    /// Key was consumed (e.g. suppressed macOS key-repeat) with no state or MIDI side-effect.
    ConsumedNoMidi,
    /// Controller state (base octave or velocity) changed, with optional `AllNotesOff` flush.
    StateChanged { midi: Option<LiveMidiMessage> },
    /// Trigger a live MIDI channel voice message.
    EmitMidi(LiveMidiMessage),
}

/// Resolves a GPUI key string to its canonical `QWERTY_CHROMATIC_KEYS` entry.
#[must_use]
pub fn lookup_chromatic_key(raw_key: &str) -> Option<(&'static str, u8)> {
    for (canonical, offset) in QWERTY_CHROMATIC_KEYS {
        if raw_key.eq_ignore_ascii_case(canonical) {
            return Some((canonical, offset));
        }
    }
    None
}

/// Stateful macOS `Cmd+K` computer MIDI typing controller with key-repeat deduplication
/// and stuck-note protection on octave shift, disarm, and `ChatInput` focus yield.
#[derive(Clone, Debug)]
pub struct ComputerMidiController {
    armed: bool,
    base_midi: u8,
    velocity: u8,
    pressed_keys: BTreeMap<&'static str, Pitch>,
}

impl Default for ComputerMidiController {
    fn default() -> Self {
        Self::new()
    }
}

impl ComputerMidiController {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            armed: false,
            base_midi: DEFAULT_BASE_MIDI,
            velocity: DEFAULT_COMPUTER_MIDI_VELOCITY,
            pressed_keys: BTreeMap::new(),
        }
    }

    #[must_use]
    pub const fn is_armed(&self) -> bool {
        self.armed
    }

    #[must_use]
    pub const fn base_midi(&self) -> u8 {
        self.base_midi
    }

    #[must_use]
    pub const fn velocity(&self) -> u8 {
        self.velocity
    }

    #[must_use]
    pub fn active_note_count(&self) -> usize {
        self.pressed_keys.len()
    }

    #[must_use]
    pub fn has_held_notes(&self) -> bool {
        !self.pressed_keys.is_empty()
    }

    /// Formats the active base octave root pitch (e.g. `"C4"`).
    #[must_use]
    pub fn base_octave_label(&self) -> String {
        match Pitch::from_midi(self.base_midi) {
            Ok(pitch) => pitch.to_string(),
            Err(_) => "C4".to_owned(),
        }
    }

    /// Formats the Zone 1 `[Cmd+K]` toggle button badge text.
    #[must_use]
    pub fn status_badge_label(&self) -> String {
        if self.armed {
            format!("Keys {}·V{}", self.base_octave_label(), self.velocity)
        } else {
            format!("Cmd+K {}", self.base_octave_label())
        }
    }

    /// Toggles `Cmd+K` musical typing; if disarming while keys are held, flushes with `AllNotesOff`.
    pub fn toggle_armed(&mut self) -> Option<LiveMidiMessage> {
        let next = !self.armed;
        self.set_armed(next)
    }

    /// Explicitly sets armed state; if disarming while keys are held, flushes with `AllNotesOff`.
    pub fn set_armed(&mut self, armed: bool) -> Option<LiveMidiMessage> {
        self.armed = armed;
        if !armed {
            self.release_all_held_notes()
        } else {
            None
        }
    }

    /// Clears all held keys and returns `AllNotesOff` if at least one key was held.
    pub fn release_all_held_notes(&mut self) -> Option<LiveMidiMessage> {
        if self.pressed_keys.is_empty() {
            return None;
        }
        self.pressed_keys.clear();
        Some(LiveMidiMessage::AllNotesOff { channel: None })
    }

    /// Shifts base octave by `delta_octaves * 12` semitones (clamped to `0..=108`), flushing held notes.
    pub fn shift_octave(&mut self, delta_octaves: i8) -> ComputerMidiKeyOutcome {
        let release = self.release_all_held_notes();
        let shifted = (i16::from(self.base_midi) + i16::from(delta_octaves) * 12)
            .clamp(i16::from(MIN_BASE_MIDI), i16::from(MAX_BASE_MIDI));
        self.base_midi = u8::try_from(shifted).unwrap_or(DEFAULT_BASE_MIDI);
        ComputerMidiKeyOutcome::StateChanged { midi: release }
    }

    /// Steps Note-On velocity by `delta`, clamping strictly to `1..=127`.
    pub fn step_velocity(&mut self, delta: i16) -> ComputerMidiKeyOutcome {
        let clamped = (i16::from(self.velocity) + delta).clamp(
            i16::from(MIN_MIDI_VELOCITY),
            i16::from(MAX_MIDI_VELOCITY),
        );
        self.velocity = u8::try_from(clamped).unwrap_or(DEFAULT_COMPUTER_MIDI_VELOCITY);
        ComputerMidiKeyOutcome::StateChanged { midi: None }
    }

    /// Processes a physical key-down event when `ChatInput` is unfocused.
    pub fn handle_key_down(
        &mut self,
        raw_key: &str,
        is_held: bool,
        has_command_modifiers: bool,
    ) -> ComputerMidiKeyOutcome {
        if !self.armed || has_command_modifiers {
            return ComputerMidiKeyOutcome::Unhandled;
        }

        if raw_key.eq_ignore_ascii_case("z") {
            return if is_held {
                ComputerMidiKeyOutcome::ConsumedNoMidi
            } else {
                self.shift_octave(-1)
            };
        }
        if raw_key.eq_ignore_ascii_case("x") {
            return if is_held {
                ComputerMidiKeyOutcome::ConsumedNoMidi
            } else {
                self.shift_octave(1)
            };
        }
        if raw_key.eq_ignore_ascii_case("c") {
            return if is_held {
                ComputerMidiKeyOutcome::ConsumedNoMidi
            } else {
                self.step_velocity(-i16::from(VELOCITY_STEP))
            };
        }
        if raw_key.eq_ignore_ascii_case("v") {
            return if is_held {
                ComputerMidiKeyOutcome::ConsumedNoMidi
            } else {
                self.step_velocity(i16::from(VELOCITY_STEP))
            };
        }

        let Some((canonical, semitone_offset)) = lookup_chromatic_key(raw_key) else {
            return ComputerMidiKeyOutcome::Unhandled;
        };

        if is_held || self.pressed_keys.contains_key(canonical) {
            return ComputerMidiKeyOutcome::ConsumedNoMidi;
        }

        let raw_midi = u16::from(self.base_midi) + u16::from(semitone_offset);
        let Ok(midi_u8) = u8::try_from(raw_midi) else {
            return ComputerMidiKeyOutcome::ConsumedNoMidi;
        };
        let Ok(pitch) = Pitch::from_midi(midi_u8) else {
            return ComputerMidiKeyOutcome::ConsumedNoMidi;
        };
        let Ok(msg) = LiveMidiMessage::note_on(MidiChannel::CH1, pitch, self.velocity) else {
            return ComputerMidiKeyOutcome::ConsumedNoMidi;
        };

        self.pressed_keys.insert(canonical, pitch);
        ComputerMidiKeyOutcome::EmitMidi(msg)
    }

    /// Processes a physical key-up event, releasing the exact `Pitch` stored at `NoteOn` time.
    pub fn handle_key_up(&mut self, raw_key: &str) -> Option<LiveMidiMessage> {
        let (canonical, _) = lookup_chromatic_key(raw_key)?;
        let pitch = self.pressed_keys.remove(canonical)?;
        LiveMidiMessage::note_off(MidiChannel::CH1, pitch, 0).ok()
    }
}
