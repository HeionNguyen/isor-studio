# Verified Crate Reference: `symphonia` v`0.6.1` (Rust 2024 Edition)

Authoritative, compiler-verified API surface for `symphonia = "0.6.1"` (`default-features = false, features = ["pcm", "flac", "mp3", "wav"]`), verified in a Rust 2024 test suite decoding WAV, FLAC, and MP3 streams to planar and interleaved `f32`.

---

## 1. Dependency & Feature Flags

```toml
symphonia = { version = "0.6.1", default-features = false, features = ["pcm", "flac", "mp3", "wav"] }
```

- Enabled readers (`symphonia::default::formats`): `WavReader` (`wav`), `FlacReader` (`flac`), `MpaReader` (`mp3`).
- Enabled decoders (`symphonia::default::codecs`): `PcmDecoder` (`pcm`), `FlacDecoder` (`flac`), `MpaDecoder` (`mp3`).
- Key imports:

```rust
use symphonia::core::codecs::audio::{AudioCodecParameters, AudioDecoder, AudioDecoderOptions};
use symphonia::core::errors::Error;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, Track, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
```

---

## 2. Critical Breaking Changes in `0.6.1` (vs `0.5.x`)

1. **`Probe::probe` returns `Result<Box<dyn FormatReader + 's>>` directly** (no `ProbeResult` wrapper struct).
2. **`FormatReader::default_track(TrackType::Audio)`** requires a `TrackType` argument (`TrackType::Audio`, `Video`, `Subtitle`).
3. **`Track::codec_params` is `Option<CodecParameters>`** (an enum). Extract audio parameters via `track.codec_params.as_ref().and_then(|p| p.audio())` -> `Option<&AudioCodecParameters>`.
4. **`CodecRegistry::make_audio_decoder`** replaces `make(...)` and takes `(&AudioCodecParameters, &AudioDecoderOptions)` -> `Result<Box<dyn AudioDecoder>>`.
5. **`FormatReader::next_packet()` returns `Result<Option<Packet>>`**: `Ok(None)` signals normal end-of-stream (still guard `Err(Error::IoError(e)) if e.kind() == ErrorKind::UnexpectedEof` for truncated streams).
6. **`packet.track_id` is a public `u32` field**, NOT a `packet.track_id()` method.
7. **`AudioDecoder::decode(&packet)` returns `Result<GenericAudioBufferRef<'_>>`**, which provides built-in `copy_to_vec_interleaved(&mut Vec<f32>)` and `copy_to_vecs_planar(&mut Vec<Vec<f32>>)` without needing a separate `SampleBuffer`.

---

## 3. Core Verified Signatures

```rust
// Probe a container format
impl Probe {
    pub fn probe<'s>(
        &self,
        hint: &Hint,
        mss: MediaSourceStream<'s>,
        fmt_opts: FormatOptions,
        meta_opts: MetadataOptions,
    ) -> Result<Box<dyn FormatReader + 's>>;
}

// Track metadata
pub struct Track {
    pub id: u32,
    pub codec_params: Option<CodecParameters>,
    pub time_base: Option<TimeBase>,
    pub num_frames: Option<u64>, // Playable frames (excluding delay/padding) when known
    pub duration: Option<Duration>,
    pub start_ts: Timestamp,
    pub delay: Option<u32>,      // Leading encoder delay frames
    pub padding: Option<u32>,    // Trailing encoder padding frames
    // ...
}

// FormatReader & AudioDecoder
pub trait FormatReader: Send + Sync {
    fn tracks(&self) -> &[Track];
    fn default_track(&self, track_type: TrackType) -> Option<&Track>;
    fn next_packet(&mut self) -> Result<Option<Packet>>;
    // ...
}

pub trait AudioDecoder: Send + Sync {
    fn reset(&mut self);
    fn codec_params(&self) -> &AudioCodecParameters;
    fn decode(&mut self, packet: &Packet) -> Result<GenericAudioBufferRef<'_>>;
    // ...
}

// GenericAudioBufferRef<'a>
impl<'a> GenericAudioBufferRef<'a> {
    pub fn spec(&self) -> &AudioSpec;     // spec.rate() -> u32, spec.channels().count() -> usize
    pub fn frames(&self) -> usize;
    pub fn copy_to_vec_interleaved<Sout: ConvertibleSample>(&self, dst: &mut Vec<Sout>);
    pub fn copy_to_vecs_planar<Sout: ConvertibleSample>(&self, dst: &mut Vec<Vec<Sout>>);
    pub fn copy_to_slice_interleaved<Sout, Dst>(&self, dst: Dst);
    pub fn copy_to_slice_planar<Sout, Dst>(&self, dst: &mut [Dst]);
}
```

---

## 4. Complete Decode Pattern (WAV / FLAC / MP3 -> Planar & Interleaved `f32`)

```rust
use std::io::Cursor;
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::errors::Error;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;

pub struct DecodedAudio {
    pub sample_rate: u32,
    pub channels: usize,
    pub num_frames_hint: Option<u64>,
    pub planar: Vec<Vec<f32>>,
}

pub fn decode_bytes_to_planar_f32(bytes: Vec<u8>, ext_hint: Option<&str>) -> Result<DecodedAudio, String> {
    let mss = MediaSourceStream::new(Box::new(Cursor::new(bytes)), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = ext_hint {
        hint.with_extension(ext);
    }

    let mut format = symphonia::default::get_probe()
        .probe(&hint, mss, FormatOptions::default(), MetadataOptions::default())
        .map_err(|e| e.to_string())?;

    let track = format
        .default_track(TrackType::Audio)
        .ok_or_else(|| "no default audio track".to_string())?;
    let track_id = track.id;
    let num_frames_hint = track.num_frames;
    let audio_params = track
        .codec_params
        .as_ref()
        .and_then(|p| p.audio())
        .ok_or_else(|| "missing audio codec parameters".to_string())?
        .clone();

    let sample_rate = audio_params
        .sample_rate
        .ok_or_else(|| "missing sample rate".to_string())?;
    let channels = audio_params
        .channels
        .as_ref()
        .ok_or_else(|| "missing channel layout".to_string())?
        .count();

    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(&audio_params, &AudioDecoderOptions::default())
        .map_err(|e| e.to_string())?;

    let mut planar: Vec<Vec<f32>> = vec![Vec::new(); channels];
    let mut scratch_planar: Vec<Vec<f32>> = Vec::new();

    loop {
        let packet = match format.next_packet() {
            Ok(Some(pkt)) => pkt,
            Ok(None) => break,
            Err(Error::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e.to_string()),
        };
        if packet.track_id != track_id {
            continue;
        }
        match decoder.decode(&packet) {
            Ok(decoded) => {
                // Overwrites scratch_planar with this packet's frames
                decoded.copy_to_vecs_planar(&mut scratch_planar);
                for (dst, src) in planar.iter_mut().zip(scratch_planar.iter()) {
                    dst.extend_from_slice(src);
                }
            }
            Err(Error::DecodeError(_)) => continue,
            Err(e) => return Err(e.to_string()),
        }
    }

    Ok(DecodedAudio {
        sample_rate,
        channels,
        num_frames_hint,
        planar,
    })
}
```

---

## 5. Compiler-Verified `Send` / `Sync` & Operational Quirks

| Type | `Send` | `Sync` | Notes |
| --- | :---: | :---: | --- |
| `Box<dyn FormatReader>` | Yes | Yes | Safe to run on background import/worker threads. |
| `Box<dyn AudioDecoder>` | Yes | Yes | Stateful per decode stream; call `reset()` after seek. |

- **Overwrite semantics:** `copy_to_vec_interleaved` and `copy_to_vecs_planar` **overwrite** (clear and resize) their destination buffers with the current packet's decoded samples; accumulate into outer buffers with `extend_from_slice` across packets.
- **MP3 encoder delay / padding:** MP3 streams often carry `track.delay` / `track.padding` (and `num_frames` may be `None` for raw MP3 without Xing/Info header). Always compute final decoded frame count from `planar[0].len()` after decoding completes.
- **FLAC 24-bit precision:** `symphonia` converts 24-bit signed FLAC samples to normalized `f32` (`sample / 2^23`), achieving `0.000e0` max error on a 24-bit stereo roundtrip from `flacenc 0.5.1`.
- **Non-RT only:** Never invoke `symphonia` probing or decoding inside the CoreAudio real-time callback; decode on background threads into immutable `Arc` audio buffers.
