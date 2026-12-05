use std::fmt;

use isor_core::{CoreError, Pitch, TrackId};
use serde::{Deserialize, Serialize};

use crate::format::FormatError;
use crate::score::{MAX_MIDI_VELOCITY, MIN_MIDI_VELOCITY};

/// Minimum 14-bit signed MIDI 1.0 Pitch Bend value (`-8192`).
pub const MIN_PITCH_BEND: i16 = -8_192;

/// Maximum 14-bit signed MIDI 1.0 Pitch Bend value (`+8191`, `0` = center).
pub const MAX_PITCH_BEND: i16 = 8_191;

/// 4-bit MIDI 1.0 channel index (`0..=15`, where `CH1 = 0` corresponds to human Channel 1).
#[derive(
    Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Default, Serialize, Deserialize,
)]
#[serde(try_from = "u8", into = "u8")]
pub struct MidiChannel(u8);

impl MidiChannel {
    /// Default MIDI Channel 1 (`0`).
    pub const CH1: Self = Self(0);

    /// Maximum valid 0-indexed MIDI channel (`15`, human Channel 16).
    pub const MAX: u8 = 15;

    /// Constructs a validated [`MidiChannel`] within `0..=15`.
    pub const fn new(channel: u8) -> Result<Self, FormatError> {
        if channel > Self::MAX {
            return Err(FormatError::OutOfRange {
                field: "midi.channel",
                value: channel as f64,
                min: 0.0,
                max: Self::MAX as f64,
            });
        }
        Ok(Self(channel))
    }

    /// Zero-based MIDI channel index (`0..=15`).
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self.0
    }
}

impl TryFrom<u8> for MidiChannel {
    type Error = FormatError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<MidiChannel> for u8 {
    fn from(channel: MidiChannel) -> Self {
        channel.0
    }
}

impl fmt::Display for MidiChannel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ch{}", self.0.saturating_add(1))
    }
}

/// Origin of a real-time or control-plane live MIDI message.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveMidiSource {
    /// Mac QWERTY musical typing (`Cmd+K` in GPUI).
    #[default]
    ComputerKeyboard,
    /// External CoreMIDI hardware controller (`midir`).
    HardwarePort,
}

#[derive(Copy, Clone, Debug, Deserialize)]
enum RawLiveMidiMessage {
    NoteOn {
        channel: MidiChannel,
        pitch: Pitch,
        velocity: u8,
    },
    NoteOff {
        channel: MidiChannel,
        pitch: Pitch,
        release_velocity: u8,
    },
    ControlChange {
        channel: MidiChannel,
        controller: u8,
        value: u8,
    },
    PitchBend {
        channel: MidiChannel,
        value: i16,
    },
    AllNotesOff {
        #[serde(default)]
        channel: Option<MidiChannel>,
    },
}

/// Validated zero-allocation live MIDI channel voice message.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawLiveMidiMessage")]
pub enum LiveMidiMessage {
    /// Note-On with strictly positive 7-bit velocity (`1..=127`).
    NoteOn {
        channel: MidiChannel,
        pitch: Pitch,
        velocity: u8,
    },
    /// Note-Off with 7-bit release velocity (`0..=127`).
    NoteOff {
        channel: MidiChannel,
        pitch: Pitch,
        release_velocity: u8,
    },
    /// 7-bit Continuous Controller (`controller: 0..=127`, `value: 0..=127`).
    ControlChange {
        channel: MidiChannel,
        controller: u8,
        value: u8,
    },
    /// 14-bit signed Pitch Bend (`-8192..=8191`, `0` = center).
    PitchBend {
        channel: MidiChannel,
        value: i16,
    },
    /// Panic / focus-yield / octave-shift note release across one or all channels.
    AllNotesOff {
        channel: Option<MidiChannel>,
    },
}

impl LiveMidiMessage {
    /// Validates all MIDI 1.0 channel, pitch, velocity, controller, and pitch-bend bounds.
    pub const fn validate(&self) -> Result<(), FormatError> {
        match *self {
            Self::NoteOn {
                channel,
                pitch,
                velocity,
            } => {
                if channel.as_u8() > MidiChannel::MAX {
                    return Err(FormatError::OutOfRange {
                        field: "midi.channel",
                        value: channel.as_u8() as f64,
                        min: 0.0,
                        max: MidiChannel::MAX as f64,
                    });
                }
                if pitch.midi() > 127 {
                    return Err(FormatError::Core(CoreError::InvalidMidiNote(
                        pitch.midi() as i32,
                    )));
                }
                if velocity < MIN_MIDI_VELOCITY || velocity > MAX_MIDI_VELOCITY {
                    return Err(FormatError::InvalidMidiVelocity(velocity));
                }
                Ok(())
            }
            Self::NoteOff {
                channel,
                pitch,
                release_velocity,
            } => {
                if channel.as_u8() > MidiChannel::MAX {
                    return Err(FormatError::OutOfRange {
                        field: "midi.channel",
                        value: channel.as_u8() as f64,
                        min: 0.0,
                        max: MidiChannel::MAX as f64,
                    });
                }
                if pitch.midi() > 127 {
                    return Err(FormatError::Core(CoreError::InvalidMidiNote(
                        pitch.midi() as i32,
                    )));
                }
                if release_velocity > MAX_MIDI_VELOCITY {
                    return Err(FormatError::OutOfRange {
                        field: "midi.release_velocity",
                        value: release_velocity as f64,
                        min: 0.0,
                        max: MAX_MIDI_VELOCITY as f64,
                    });
                }
                Ok(())
            }
            Self::ControlChange {
                channel,
                controller,
                value,
            } => {
                if channel.as_u8() > MidiChannel::MAX {
                    return Err(FormatError::OutOfRange {
                        field: "midi.channel",
                        value: channel.as_u8() as f64,
                        min: 0.0,
                        max: MidiChannel::MAX as f64,
                    });
                }
                if controller > 127 {
                    return Err(FormatError::OutOfRange {
                        field: "midi.controller",
                        value: controller as f64,
                        min: 0.0,
                        max: 127.0,
                    });
                }
                if value > 127 {
                    return Err(FormatError::OutOfRange {
                        field: "midi.cc_value",
                        value: value as f64,
                        min: 0.0,
                        max: 127.0,
                    });
                }
                Ok(())
            }
            Self::PitchBend { channel, value } => {
                if channel.as_u8() > MidiChannel::MAX {
                    return Err(FormatError::OutOfRange {
                        field: "midi.channel",
                        value: channel.as_u8() as f64,
                        min: 0.0,
                        max: MidiChannel::MAX as f64,
                    });
                }
                if value < MIN_PITCH_BEND || value > MAX_PITCH_BEND {
                    return Err(FormatError::OutOfRange {
                        field: "midi.pitch_bend",
                        value: value as f64,
                        min: MIN_PITCH_BEND as f64,
                        max: MAX_PITCH_BEND as f64,
                    });
                }
                Ok(())
            }
            Self::AllNotesOff { channel } => {
                if let Some(ch) = channel
                    && ch.as_u8() > MidiChannel::MAX
                {
                    return Err(FormatError::OutOfRange {
                        field: "midi.channel",
                        value: ch.as_u8() as f64,
                        min: 0.0,
                        max: MidiChannel::MAX as f64,
                    });
                }
                Ok(())
            }
        }
    }

    /// Constructs a validated [`LiveMidiMessage::NoteOn`] (`velocity` in `1..=127`).
    pub fn note_on(channel: MidiChannel, pitch: Pitch, velocity: u8) -> Result<Self, FormatError> {
        let msg = Self::NoteOn {
            channel,
            pitch,
            velocity,
        };
        msg.validate()?;
        Ok(msg)
    }

    /// Constructs a validated [`LiveMidiMessage::NoteOff`] (`release_velocity` in `0..=127`).
    pub fn note_off(
        channel: MidiChannel,
        pitch: Pitch,
        release_velocity: u8,
    ) -> Result<Self, FormatError> {
        let msg = Self::NoteOff {
            channel,
            pitch,
            release_velocity,
        };
        msg.validate()?;
        Ok(msg)
    }

    /// Constructs a validated [`LiveMidiMessage::ControlChange`] (`controller` & `value` in `0..=127`).
    pub fn control_change(
        channel: MidiChannel,
        controller: u8,
        value: u8,
    ) -> Result<Self, FormatError> {
        let msg = Self::ControlChange {
            channel,
            controller,
            value,
        };
        msg.validate()?;
        Ok(msg)
    }

    /// Constructs a validated [`LiveMidiMessage::PitchBend`] (`value` in `-8192..=8191`).
    pub fn pitch_bend(channel: MidiChannel, value: i16) -> Result<Self, FormatError> {
        let msg = Self::PitchBend { channel, value };
        msg.validate()?;
        Ok(msg)
    }

    /// Zero-allocation MIDI 1.0 3-byte channel voice message parser.
    ///
    /// - `0x80..=0x8F`: [`Self::NoteOff`]
    /// - `0x90..=0x9F`: [`Self::NoteOn`] (or [`Self::NoteOff`] with `release_velocity = 0` when `vel == 0`)
    /// - `0xB0..=0xBF`: [`Self::AllNotesOff`] when `cc == 120 || cc == 123`, otherwise [`Self::ControlChange`]
    /// - `0xE0..=0xEF`: 14-bit [`Self::PitchBend`] (`(((msb & 0x7F) << 7) | (lsb & 0x7F)) - 8192`)
    #[must_use]
    pub fn from_midi1_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < 3 || (bytes[1] & 0x80) != 0 || (bytes[2] & 0x80) != 0 {
            return None;
        }
        let status = bytes[0];
        let channel = MidiChannel::new(status & 0x0F).ok()?;
        match status & 0xF0 {
            0x80 => {
                let pitch = Pitch::from_midi(bytes[1]).ok()?;
                Some(Self::NoteOff {
                    channel,
                    pitch,
                    release_velocity: bytes[2],
                })
            }
            0x90 => {
                let pitch = Pitch::from_midi(bytes[1]).ok()?;
                let vel = bytes[2];
                if vel == 0 {
                    Some(Self::NoteOff {
                        channel,
                        pitch,
                        release_velocity: 0,
                    })
                } else {
                    Some(Self::NoteOn {
                        channel,
                        pitch,
                        velocity: vel,
                    })
                }
            }
            0xB0 => {
                let cc = bytes[1];
                let val = bytes[2];
                if cc == 120 || cc == 123 {
                    Some(Self::AllNotesOff {
                        channel: Some(channel),
                    })
                } else {
                    Some(Self::ControlChange {
                        channel,
                        controller: cc,
                        value: val,
                    })
                }
            }
            0xE0 => {
                let bend =
                    (((i16::from(bytes[2] & 0x7F)) << 7) | i16::from(bytes[1] & 0x7F)) - 8_192;
                Some(Self::PitchBend {
                    channel,
                    value: bend,
                })
            }
            _ => None,
        }
    }

    /// Encodes this message as a canonical 3-byte MIDI 1.0 channel voice frame.
    #[must_use]
    pub const fn to_midi1_bytes(self) -> [u8; 3] {
        match self {
            Self::NoteOn {
                channel,
                pitch,
                velocity,
            } => [
                0x90 | (channel.as_u8() & 0x0F),
                pitch.midi() & 0x7F,
                velocity & 0x7F,
            ],
            Self::NoteOff {
                channel,
                pitch,
                release_velocity,
            } => [
                0x80 | (channel.as_u8() & 0x0F),
                pitch.midi() & 0x7F,
                release_velocity & 0x7F,
            ],
            Self::ControlChange {
                channel,
                controller,
                value,
            } => [
                0xB0 | (channel.as_u8() & 0x0F),
                controller & 0x7F,
                value & 0x7F,
            ],
            Self::PitchBend { channel, value } => {
                let clamped = if value < MIN_PITCH_BEND {
                    MIN_PITCH_BEND
                } else if value > MAX_PITCH_BEND {
                    MAX_PITCH_BEND
                } else {
                    value
                };
                let raw14 = (clamped + 8_192) as u16;
                let lsb = (raw14 & 0x7F) as u8;
                let msb = ((raw14 >> 7) & 0x7F) as u8;
                [0xE0 | (channel.as_u8() & 0x0F), lsb, msb]
            }
            Self::AllNotesOff { channel } => {
                let ch = match channel {
                    Some(c) => c.as_u8() & 0x0F,
                    None => MidiChannel::CH1.as_u8(),
                };
                [0xB0 | ch, 123, 0]
            }
        }
    }
}

impl TryFrom<RawLiveMidiMessage> for LiveMidiMessage {
    type Error = FormatError;

    fn try_from(raw: RawLiveMidiMessage) -> Result<Self, Self::Error> {
        let candidate = match raw {
            RawLiveMidiMessage::NoteOn {
                channel,
                pitch,
                velocity,
            } => Self::NoteOn {
                channel,
                pitch,
                velocity,
            },
            RawLiveMidiMessage::NoteOff {
                channel,
                pitch,
                release_velocity,
            } => Self::NoteOff {
                channel,
                pitch,
                release_velocity,
            },
            RawLiveMidiMessage::ControlChange {
                channel,
                controller,
                value,
            } => Self::ControlChange {
                channel,
                controller,
                value,
            },
            RawLiveMidiMessage::PitchBend { channel, value } => Self::PitchBend { channel, value },
            RawLiveMidiMessage::AllNotesOff { channel } => Self::AllNotesOff { channel },
        };
        candidate.validate()?;
        Ok(candidate)
    }
}

/// Zero-drop SPSC ring-buffer MIDI event frame (`!std::mem::needs_drop::<RtMidiEvent>()`).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct RtMidiEvent {
    pub message: LiveMidiMessage,
    pub target_track_index: Option<u16>,
    pub source: LiveMidiSource,
    pub sample_offset: u32,
}

const _: () = assert!(!std::mem::needs_drop::<RtMidiEvent>());

/// Control-plane live MIDI audit record captured by [`crate::MockStudioBackend`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveMidiRecord {
    pub target_track_id: Option<TrackId>,
    pub message: LiveMidiMessage,
    pub source: LiveMidiSource,
}
