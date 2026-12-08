use std::fmt;
use std::str::FromStr;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::CoreError;

/// Twelve-tone equal-temperament pitch class (`0..=11` semitones from `C`).
#[derive(
    Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
pub enum PitchClass {
    C = 0,
    Cs = 1,
    D = 2,
    Ds = 3,
    E = 4,
    F = 5,
    Fs = 6,
    G = 7,
    Gs = 8,
    A = 9,
    As = 10,
    B = 11,
}

impl PitchClass {
    pub const ALL: [Self; 12] = [
        Self::C,
        Self::Cs,
        Self::D,
        Self::Ds,
        Self::E,
        Self::F,
        Self::Fs,
        Self::G,
        Self::Gs,
        Self::A,
        Self::As,
        Self::B,
    ];

    #[must_use]
    pub const fn semitone(self) -> u8 {
        self as u8
    }

    #[must_use]
    pub const fn from_semitone(semitone: u8) -> Self {
        Self::ALL[(semitone % 12) as usize]
    }

    #[must_use]
    pub const fn transpose(self, semitones: i16) -> Self {
        let m = ((self as i32) + (semitones as i32)).rem_euclid(12) as u8;
        Self::from_semitone(m)
    }

    #[must_use]
    pub const fn sharp_name(self) -> &'static str {
        match self {
            Self::C => "C",
            Self::Cs => "C#",
            Self::D => "D",
            Self::Ds => "D#",
            Self::E => "E",
            Self::F => "F",
            Self::Fs => "F#",
            Self::G => "G",
            Self::Gs => "G#",
            Self::A => "A",
            Self::As => "A#",
            Self::B => "B",
        }
    }

    pub fn parse(input: &str) -> Result<Self, CoreError> {
        match input.trim() {
            "C" | "B#" => Ok(Self::C),
            "C#" | "Db" => Ok(Self::Cs),
            "D" => Ok(Self::D),
            "D#" | "Eb" => Ok(Self::Ds),
            "E" | "Fb" => Ok(Self::E),
            "F" | "E#" => Ok(Self::F),
            "F#" | "Gb" => Ok(Self::Fs),
            "G" => Ok(Self::G),
            "G#" | "Ab" => Ok(Self::Gs),
            "A" => Ok(Self::A),
            "A#" | "Bb" => Ok(Self::As),
            "B" | "Cb" => Ok(Self::B),
            other => Err(CoreError::InvalidPitchNotation(other.to_owned())),
        }
    }
}

impl fmt::Display for PitchClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.sharp_name())
    }
}

impl FromStr for PitchClass {
    type Err = CoreError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// 7-bit MIDI note pitch (`0..=127`, scientific pitch notation `C4 = 60`, `C1 = 24`, `A4 = 69`).
#[derive(
    Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(try_from = "u8", into = "u8")]
pub struct Pitch(u8);

impl Pitch {
    pub const MIN: Self = Self(0);
    pub const MAX: Self = Self(127);
    pub const MIDDLE_C: Self = Self(60);
    pub const CONCERT_A4: Self = Self(69);

    pub const fn from_midi(note: u8) -> Result<Self, CoreError> {
        if note > 127 {
            return Err(CoreError::InvalidMidiNote(note as i32));
        }
        Ok(Self(note))
    }

    pub fn from_parts(class: PitchClass, octave: i8) -> Result<Self, CoreError> {
        let midi = (i32::from(octave) + 1) * 12 + i32::from(class.semitone());
        if !(0..=127).contains(&midi) {
            return Err(CoreError::InvalidMidiNote(midi));
        }
        Ok(Self(midi as u8))
    }

    pub fn parse(notation: &str) -> Result<Self, CoreError> {
        let s = notation.trim();
        let bytes = s.as_bytes();
        if bytes.len() < 2 {
            return Err(CoreError::InvalidPitchNotation(notation.to_owned()));
        }

        let letter = match bytes[0] {
            b'C' | b'c' => 0_i64,
            b'D' | b'd' => 2_i64,
            b'E' | b'e' => 4_i64,
            b'F' | b'f' => 5_i64,
            b'G' | b'g' => 7_i64,
            b'A' | b'a' => 9_i64,
            b'B' | b'b' => 11_i64,
            _ => return Err(CoreError::InvalidPitchNotation(notation.to_owned())),
        };

        let (accidental, oct_start) = match bytes[1] {
            b'#' => (1_i64, 2),
            b'b' => (-1_i64, 2),
            _ => (0_i64, 1),
        };

        let oct_str = s
            .get(oct_start..)
            .ok_or_else(|| CoreError::InvalidPitchNotation(notation.to_owned()))?;
        if oct_str.is_empty() {
            return Err(CoreError::InvalidPitchNotation(notation.to_owned()));
        }
        let octave: i32 = oct_str
            .parse()
            .map_err(|_| CoreError::InvalidPitchNotation(notation.to_owned()))?;

        let midi_i64 = (i64::from(octave) + 1) * 12 + letter + accidental;
        if !(0..=127).contains(&midi_i64) {
            let clamped = midi_i64.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
            return Err(CoreError::InvalidMidiNote(clamped));
        }
        Ok(Self(midi_i64 as u8))
    }

    #[must_use]
    pub const fn midi(self) -> u8 {
        self.0
    }

    #[must_use]
    pub const fn pitch_class(self) -> PitchClass {
        PitchClass::from_semitone(self.0 % 12)
    }

    #[must_use]
    pub const fn octave(self) -> i8 {
        ((self.0 / 12) as i8) - 1
    }

    pub const fn transpose(self, semitones: i16) -> Result<Self, CoreError> {
        let target = (self.0 as i32) + (semitones as i32);
        if target < 0 || target > 127 {
            return Err(CoreError::InvalidMidiNote(target));
        }
        Ok(Self(target as u8))
    }

    /// Equal-temperament fundamental frequency in Hz (`A4 = 440.0 Hz`).
    #[must_use]
    pub fn frequency_hz(self) -> f64 {
        440.0 * 2.0_f64.powf((f64::from(self.0) - 69.0) / 12.0)
    }
}

impl TryFrom<u8> for Pitch {
    type Error = CoreError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::from_midi(value)
    }
}

impl From<Pitch> for u8 {
    fn from(pitch: Pitch) -> Self {
        pitch.0
    }
}

impl fmt::Display for Pitch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{}", self.pitch_class(), self.octave())
    }
}

impl FromStr for Pitch {
    type Err = CoreError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// Canonical modal and tonal scale templates supported by Scale-Lock.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ScaleMode {
    Ionian,
    Dorian,
    Phrygian,
    Lydian,
    Mixolydian,
    Aeolian,
    Locrian,
    HarmonicMinor,
    MelodicMinor,
    MajorPentatonic,
    MinorPentatonic,
    Blues,
    Chromatic,
}

impl ScaleMode {
    #[must_use]
    pub const fn intervals(self) -> &'static [u8] {
        match self {
            Self::Ionian => &[0, 2, 4, 5, 7, 9, 11],
            Self::Dorian => &[0, 2, 3, 5, 7, 9, 10],
            Self::Phrygian => &[0, 1, 3, 5, 7, 8, 10],
            Self::Lydian => &[0, 2, 4, 6, 7, 9, 11],
            Self::Mixolydian => &[0, 2, 4, 5, 7, 9, 10],
            Self::Aeolian => &[0, 2, 3, 5, 7, 8, 10],
            Self::Locrian => &[0, 1, 3, 5, 6, 8, 10],
            Self::HarmonicMinor => &[0, 2, 3, 5, 7, 8, 11],
            Self::MelodicMinor => &[0, 2, 3, 5, 7, 9, 11],
            Self::MajorPentatonic => &[0, 2, 4, 7, 9],
            Self::MinorPentatonic => &[0, 3, 5, 7, 10],
            Self::Blues => &[0, 3, 5, 6, 7, 10],
            Self::Chromatic => &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11],
        }
    }

    pub fn from_name(name: &str) -> Result<Self, CoreError> {
        match name.trim().to_ascii_lowercase().as_str() {
            "ionian" | "major" => Ok(Self::Ionian),
            "dorian" => Ok(Self::Dorian),
            "phrygian" => Ok(Self::Phrygian),
            "lydian" => Ok(Self::Lydian),
            "mixolydian" => Ok(Self::Mixolydian),
            "aeolian" | "minor" | "natural_minor" => Ok(Self::Aeolian),
            "locrian" => Ok(Self::Locrian),
            "harmonic_minor" => Ok(Self::HarmonicMinor),
            "melodic_minor" => Ok(Self::MelodicMinor),
            "major_pentatonic" => Ok(Self::MajorPentatonic),
            "minor_pentatonic" => Ok(Self::MinorPentatonic),
            "blues" => Ok(Self::Blues),
            "chromatic" => Ok(Self::Chromatic),
            other => Err(CoreError::InvalidScaleMode(other.to_owned())),
        }
    }
}

/// Musical key + mode + Scale-Lock configuration.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
pub struct Scale {
    pub root: PitchClass,
    pub mode: ScaleMode,
    pub scale_lock: bool,
}

impl Scale {
    #[must_use]
    pub const fn new(root: PitchClass, mode: ScaleMode, scale_lock: bool) -> Self {
        Self {
            root,
            mode,
            scale_lock,
        }
    }

    #[must_use]
    pub fn contains_class(&self, class: PitchClass) -> bool {
        let rel = (12 + class.semitone() - self.root.semitone()) % 12;
        self.mode.intervals().contains(&rel)
    }

    #[must_use]
    pub fn contains(&self, pitch: Pitch) -> bool {
        self.contains_class(pitch.pitch_class())
    }

    #[must_use]
    pub fn pitch_classes(&self) -> Vec<PitchClass> {
        self.mode
            .intervals()
            .iter()
            .map(|&iv| self.root.transpose(i16::from(iv)))
            .collect()
    }

    /// Returns `pitch` unchanged if already in scale, or snaps to the closest in-scale MIDI pitch.
    #[must_use]
    pub fn snap_nearest(&self, pitch: Pitch) -> Pitch {
        if self.contains(pitch) {
            return pitch;
        }
        for delta in 1_i16..=6_i16 {
            if let Ok(lower) = pitch.transpose(-delta)
                && self.contains(lower)
            {
                return lower;
            }
            if let Ok(upper) = pitch.transpose(delta)
                && self.contains(upper)
            {
                return upper;
            }
        }
        pitch
    }
}

impl Default for Scale {
    fn default() -> Self {
        Self {
            root: PitchClass::C,
            mode: ScaleMode::Ionian,
            scale_lock: true,
        }
    }
}
