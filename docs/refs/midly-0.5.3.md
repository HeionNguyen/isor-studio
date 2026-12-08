# Verified Crate Reference: `midly` v`0.5.3` (Rust 2024 Edition)

Authoritative, compiler-verified API surface for `midly = "0.5.3"`, verified in a Rust 2024 test suite parsing Standard MIDI Files (Format 0 and Format 1) and writing Format 1 round-trip files.

---

## 1. Dependency & Imports

```toml
midly = "0.5.3"
```

- Default features include `std` and `alloc`, providing `Smf`, `Smf::parse`, `Smf::write_std`, and `Smf::save`.
- Key imports:

```rust
use midly::num::{u4, u7, u15, u24, u28};
use midly::{
    Format, Header, MetaMessage, MidiMessage, PitchBend, Smf, Timing, TrackEvent, TrackEventKind,
};
```

---

## 2. Core Verified Types & Signatures

```rust
pub struct Smf<'a> {
    pub header: Header,
    pub tracks: Vec<Vec<TrackEvent<'a>>>,
}

impl<'a> Smf<'a> {
    pub fn new(header: Header) -> Smf<'a>;
    pub fn parse(raw: &[u8]) -> midly::Result<Smf<'_>>;
    pub fn write<W: midly::io::Write>(&self, out: &mut W) -> Result<(), W::Error>;
    pub fn write_std<W: std::io::Write>(&self, out: W) -> std::io::Result<()>;
    pub fn save<P: AsRef<std::path::Path>>(&self, path: P) -> std::io::Result<()>;
}

pub struct Header {
    pub format: Format,
    pub timing: Timing,
}

pub enum Format {
    SingleTrack, // SMF Format 0 (all events in 1 track)
    Parallel,    // SMF Format 1 (multi-track, played simultaneously; Track 0 = tempo/meter map)
    Sequential,  // SMF Format 2
}

pub enum Timing {
    Metrical(u15),       // Ticks per quarter note (PPQ), e.g. 480 or 960
    Timecode(Fps, u8),   // SMPTE timecode
}

pub struct TrackEvent<'a> {
    pub delta: u28, // Delta ticks since previous event in the same track
    pub kind: TrackEventKind<'a>,
}

pub enum TrackEventKind<'a> {
    Midi { channel: u4, message: MidiMessage },
    SysEx(&'a [u8]),
    Escape(&'a [u8]),
    Meta(MetaMessage<'a>),
}
```

### Key `MetaMessage` & `MidiMessage` Variants

- `MetaMessage::Tempo(u24)` — microseconds per quarter note (`us_per_beat = (60_000_000.0 / bpm).round() as u32`; default 120 BPM = `500_000`).
- `MetaMessage::TimeSignature(numerator: u8, denom_pow2: u8, clocks_per_click: u8, thirty_seconds_per_quarter: u8)` — denominator is `1u8 << denom_pow2` (so `4/4` is `(4, 2, 24, 8)`, `6/8` is `(6, 3, 24, 8)`).
- `MetaMessage::TrackName(&'a [u8])` — track name bytes (UTF-8 / ASCII).
- `MetaMessage::EndOfTrack` — required terminator at the end of every written track.
- `MidiMessage`: `NoteOn { key: u7, vel: u7 }`, `NoteOff { key: u7, vel: u7 }`, `Controller { controller: u7, value: u7 }`, `PitchBend { bend: PitchBend }` (`PitchBend::from_f32(-1.0..=1.0)`), `ProgramChange { program: u7 }`, `Aftertouch { key: u7, vel: u7 }`, `ChannelAftertouch { vel: u7 }`.

---

## 3. Parsing SMF Format 0 / Format 1 & Writing SMF Format 1

```rust
use midly::num::{u4, u7, u15, u24, u28};
use midly::{Format, Header, MetaMessage, MidiMessage, Smf, Timing, TrackEvent, TrackEventKind};

pub fn export_smf_format1(
    ppq: u16,
    bpm: f64,
    time_sig_num: u8,
    time_sig_denom: u8,
    track_name: &[u8],
    notes: &[(u32, u32, u8, u8, u8)], // (start_tick, duration_ticks, channel, key, vel)
) -> std::io::Result<Vec<u8>> {
    let mut smf = Smf::new(Header::new(
        Format::Parallel,
        Timing::Metrical(u15::new(ppq.min(u15::max_value().as_int()))),
    ));

    let us_per_beat = (60_000_000.0 / bpm.max(1.0)).round() as u32;
    let denom_pow2 = time_sig_denom.max(1).trailing_zeros() as u8;

    // Track 0: tempo & time signature map
    smf.tracks.push(vec![
        TrackEvent {
            delta: u28::new(0),
            kind: TrackEventKind::Meta(MetaMessage::TrackName(b"TempoMap")),
        },
        TrackEvent {
            delta: u28::new(0),
            kind: TrackEventKind::Meta(MetaMessage::Tempo(u24::new(us_per_beat))),
        },
        TrackEvent {
            delta: u28::new(0),
            kind: TrackEventKind::Meta(MetaMessage::TimeSignature(time_sig_num, denom_pow2, 24, 8)),
        },
        TrackEvent {
            delta: u28::new(0),
            kind: TrackEventKind::Meta(MetaMessage::EndOfTrack),
        },
    ]);

    // Track 1: musical events (sort absolute ticks -> delta ticks)
    let mut abs_events: Vec<(u32, u8, TrackEventKind<'_>)> = Vec::new();
    for &(start, dur, ch, key, vel) in notes {
        let ch4 = u4::new(ch & 0x0F);
        abs_events.push((
            start,
            1, // NoteOn after NoteOff at identical tick
            TrackEventKind::Midi {
                channel: ch4,
                message: MidiMessage::NoteOn {
                    key: u7::new(key & 0x7F),
                    vel: u7::new(vel & 0x7F),
                },
            },
        ));
        abs_events.push((
            start.saturating_add(dur),
            0, // NoteOff first at identical tick
            TrackEventKind::Midi {
                channel: ch4,
                message: MidiMessage::NoteOff {
                    key: u7::new(key & 0x7F),
                    vel: u7::new(0),
                },
            },
        ));
    }
    abs_events.sort_by_key(|&(tick, order, _)| (tick, order));

    let mut track1 = vec![TrackEvent {
        delta: u28::new(0),
        kind: TrackEventKind::Meta(MetaMessage::TrackName(track_name)),
    }];
    let mut prev_tick = 0u32;
    for (tick, _, kind) in abs_events {
        let delta = tick.saturating_sub(prev_tick);
        prev_tick = tick;
        track1.push(TrackEvent {
            delta: u28::new(delta.min(u28::max_value().as_int())),
            kind,
        });
    }
    track1.push(TrackEvent {
        delta: u28::new(0),
        kind: TrackEventKind::Meta(MetaMessage::EndOfTrack),
    });
    smf.tracks.push(track1);

    let mut out = Vec::new();
    smf.write_std(&mut out)?;
    Ok(out)
}
```

---

## 4. Compiler-Verified `Send` / `Sync` & Discovered Quirks

| Type | `Send` | `Sync` | Notes |
| --- | :---: | :---: | --- |
| `Smf<'static>` | Yes | Yes | Lifetime `'a` borrows from the input `&'a [u8]` slice. |

1. **`NoteOn { vel: 0 }` means `NoteOff`:** Many SMF files encode note endings as `MidiMessage::NoteOn { key, vel: u7::new(0) }`. Always handle `NoteOn` with `vel.as_int() == 0` identically to `NoteOff`.
2. **`to_static()` erases byte slices:** Calling `TrackEvent::to_static()` replaces all borrowed `&'a [u8]` payloads (`TrackName`, `Text`, `Lyric`, `SysEx`) with empty `b""` slices! Always copy `TrackName` into an owned `String` (e.g. `String::from_utf8_lossy(bytes).into_owned()`) while the parsed `Smf<'_>` is alive.
3. **Restricted integer types (`u4`, `u7`, `u15`, `u24`, `u28`):** Use `.as_int()` to read as standard Rust integers (`u8`, `u16`, `u32`), and `u7::try_from(v)` or bit-masking (`v & 0x7F`) before calling `::new(...)` to avoid debug-mode panics on out-of-range values.
4. **Always terminate tracks with `MetaMessage::EndOfTrack`:** `midly` writes tracks verbatim; omitting `EndOfTrack` produces non-compliant `.mid` files.
5. **Format 0 vs Format 1 import:** In `Format::SingleTrack`, tempo, time signature, and all channels live in `tracks[0]` (optionally split by MIDI channel on import). In `Format::Parallel`, read global tempo/time signature events from `tracks[0]` (and any track if present) and musical tracks from `tracks[1..]` (or all tracks containing MIDI notes).
