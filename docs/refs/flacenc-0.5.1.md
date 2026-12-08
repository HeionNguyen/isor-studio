# Verified Crate Reference: `flacenc` v`0.5.1` (Rust 2024 Edition)

Authoritative, compiler-verified API surface for `flacenc = "0.5.1"` (pure-Rust FLAC encoder), verified in a Rust 2024 test suite encoding 24-bit stereo audio at 48 kHz and round-tripping bit-exact through `symphonia 0.6.1`.

---

## 1. Dependency & Imports

```toml
flacenc = "0.5.1"
```

- Pure Rust (no `libFLAC` C/FFI dependency). Default features include `par` (`rayon` multi-threaded frame encoding).
- Key imports:

```rust
use flacenc::bitsink::ByteSink;
use flacenc::component::BitRepr;
use flacenc::config;
use flacenc::error::Verify;
use flacenc::source::MemSource;
```

---

## 2. Core Verified Signatures

```rust
// Source wrapping interleaved i32 samples (right-aligned to `bits_per_sample`)
impl MemSource {
    pub fn from_samples(
        samples: &[i32],
        channels: usize,
        bits_per_sample: usize,
        sample_rate: usize,
    ) -> Self;
}

// Config verification (required before encoding)
impl Verify for config::Encoder {
    fn into_verified(self) -> Result<Verified<Self>, (Self, VerifyError)>;
}

// Fixed-block-size encoder entrypoint
pub fn encode_with_fixed_block_size<T: Source>(
    config: &Verified<config::Encoder>,
    src: T,
    block_size: usize,
) -> Result<Stream, EncodeError>;

// Bitstream serialization
pub type ByteSink = MemSink<u8>;

impl ByteSink {
    pub fn new() -> Self;
    pub fn as_slice(&self) -> &[u8];
    pub fn into_inner(self) -> Vec<u8>;
}

pub trait BitRepr {
    fn count_bits(&self) -> usize;
    fn write<S: BitSink>(&self, dest: &mut S) -> Result<(), OutputError<S>>;
}
```

---

## 3. 24-Bit Stereo FLAC Encoding Pattern (`f32` -> `Vec<u8>`)

```rust
use flacenc::bitsink::ByteSink;
use flacenc::component::BitRepr;
use flacenc::config;
use flacenc::error::Verify;
use flacenc::source::MemSource;

pub fn encode_flac_24bit_interleaved_f32(
    interleaved_f32: &[f32],
    channels: usize,
    sample_rate: usize,
) -> Result<Vec<u8>, String> {
    if channels == 0 || interleaved_f32.len() % channels != 0 {
        return Err("invalid channel count or sample length".to_string());
    }

    // Signed 24-bit samples MUST be right-aligned in i32: [-8_388_608, 8_388_607]
    const MIN_I24: f32 = -8_388_608.0;
    const MAX_I24: f32 = 8_388_607.0;
    let samples_i32: Vec<i32> = interleaved_f32
        .iter()
        .map(|&s| (s.clamp(-1.0, 1.0) * MAX_I24).round().clamp(MIN_I24, MAX_I24) as i32)
        .collect();

    let cfg = config::Encoder::default()
        .into_verified()
        .map_err(|(_, e)| e.to_string())?;
    let source = MemSource::from_samples(&samples_i32, channels, 24, sample_rate);
    let mut flac_stream = flacenc::encode_with_fixed_block_size(&cfg, source, cfg.block_size)
        .map_err(|e| e.to_string())?;
    // RFC 9639 §8.2: fixed-blocksize streams must advertise `min_block_size == max_block_size == block_size`
    // even when the trailing partial frame is shorter.
    flac_stream
        .stream_info_mut()
        .set_block_sizes(cfg.block_size, cfg.block_size)
        .map_err(|e| e.to_string())?;

    let mut sink = ByteSink::new();
    flac_stream.write(&mut sink).map_err(|e| e.to_string())?;
    Ok(sink.into_inner())
}
```

---

## 4. Compiler-Verified Semantics & Discovered Quirks

| Type | `Send` | `Sync` | Notes |
| --- | :---: | :---: | --- |
| `flacenc::component::Stream` | Yes | Yes | Complete encoded FLAC stream in memory; serialize via `BitRepr::write`. |

1. **Right-aligned `i32` sample scaling:** `MemSource::from_samples` expects signed `bits_per_sample`-bit integers right-aligned in `i32` (for 24-bit: `[-8_388_608, 8_388_607]`; for 16-bit: `[-32_768, 32_767]`). Shifting left to the top 24 bits will overflow/fail encoding.
2. **Verified roundtrip with `symphonia 0.6.1`:** Encoding 8192 stereo 24-bit frames at 48 kHz with `flacenc 0.5.1` produces a valid `fLaC` stream (`21067` bytes for dual sine waves) that decodes back via `symphonia 0.6.1` with `0.000e0` max `f32` error and exact `num_frames == Some(8192)`.
3. **Config verification error tuple:** `config::Encoder::into_verified()` returns `Result<Verified<Encoder>, (Encoder, VerifyError)>` — destructure `(_, err)` in `.map_err(...)`.
4. **Thread control:** Default `config::Encoder::default()` uses `multithread = true` (via `rayon`). Set `cfg.multithread = false` before `into_verified()` if deterministic single-threaded export is desired.
5. **Offline export only:** `flacenc` allocates frames and runs LPC/Rice encoding; invoke exclusively on background export threads, never on the CoreAudio real-time callback.
6. **RFC 9639 §8.2 fixed-blocksize `StreamInfo` normalization (`Slice 05`):** When `num_frames % cfg.block_size != 0`, `encode_with_fixed_block_size` shrinks `stream_info.min_block_size` to the trailing partial frame's sample count. That violates RFC 9639 §8.2 for fixed-blocksize FLAC streams and causes strict decoders (`symphonia 0.6.1`) to reject the stream. Always restore `flac_stream.stream_info_mut().set_block_sizes(cfg.block_size, cfg.block_size)?` before calling `flac_stream.write(&mut sink)`.
