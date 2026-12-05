# Verified Crate Reference: `cpal` v`0.16.0` (macOS CoreAudio, Rust 2024 Edition)

Authoritative, compiler-verified API surface extracted from workspace-locked `cpal = "0.16.0"` (`Cargo.lock: 0.16.0`). Read this sheet instead of scanning `~/.cargo/registry`.

---

## 1. Dependency & Imports

- `Cargo.toml`: `cpal = { workspace = true }` (`cpal = "0.16.0"`, default features; macOS backend is CoreAudio).
- Required prelude traits:

```rust
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{
    BufferSize, ChannelCount, Device, FrameCount, Host, OutputCallbackInfo,
    OutputStreamTimestamp, Sample, SampleFormat, SampleRate, SizedSample, Stream,
    StreamConfig, StreamError, StreamInstant, SupportedBufferSize, SupportedStreamConfig,
};
```

---

## 2. Host, Device & Config Selection

```rust
// HostTrait
let host: cpal::Host = cpal::default_host();
let device: Option<cpal::Device> = host.default_output_device();

// DeviceTrait
// Returns Result<SupportedStreamConfig, DefaultStreamConfigError>
let supported: SupportedStreamConfig = device.default_output_config()?;
let channels: ChannelCount = supported.channels();        // u16
let sample_rate: SampleRate = supported.sample_rate();    // SampleRate(pub u32)
let sample_format: SampleFormat = supported.sample_format();
let buf_range: &SupportedBufferSize = supported.buffer_size();
```

`SupportedStreamConfig::config(&self) -> StreamConfig` (and `From<SupportedStreamConfig> for StreamConfig`) produces `BufferSize::Default`. To request a low-latency fixed buffer size (clamped to `SupportedBufferSize::Range { min, max }` when available):

```rust
let config = StreamConfig {
    channels: supported.channels(),
    sample_rate: supported.sample_rate(),
    buffer_size: match *supported.buffer_size() {
        SupportedBufferSize::Range { min, max } => {
            BufferSize::Fixed(256u32.clamp(min, max))
        }
        SupportedBufferSize::Unknown => BufferSize::Default,
    },
};
```

---

## 3. Building & Running an Output Stream (`SampleFormat` Dispatch)

Exact `DeviceTrait::build_output_stream` signature:

```rust
fn build_output_stream<T, D, E>(
    &self,
    config: &StreamConfig,
    data_callback: D,
    error_callback: E,
    timeout: Option<std::time::Duration>,
) -> Result<Self::Stream, cpal::BuildStreamError>
where
    T: SizedSample, // implemented for f32, f64, i8, i16, I24, i32, i64, u8, u16, u32, u64
    D: FnMut(&mut [T], &OutputCallbackInfo) + Send + 'static,
    E: FnMut(StreamError) + Send + 'static;
```

- `data: &mut [T]` is **interleaved** (`frames * config.channels as usize` samples).
- `info.timestamp()` returns `OutputStreamTimestamp { callback: StreamInstant, playback: StreamInstant }` (`mach_absolute_time` on CoreAudio).
- `timeout`: pass `None` on CoreAudio.
- `Sample::EQUILIBRIUM` is silence (`0.0f32`, `0i16`, `u16::MAX / 2 + 1` i.e. `32768u16`). Use `T::from_sample(f32_sample)` via `cpal::FromSample` when converting `f32` DSP output to `i16` / `u16`.
- Always call `stream.play()?` after creation (`#[must_use = "If the stream is not stored it will not play."]`).

```rust
use cpal::FromSample;

fn build_stream<T>(
    device: &Device,
    config: &StreamConfig,
    mut render_interleaved_f32: impl FnMut(&mut [f32], usize) + Send + 'static,
    err_fn: impl FnMut(StreamError) + Send + 'static,
) -> Result<Stream, cpal::BuildStreamError>
where
    T: SizedSample + FromSample<f32>,
{
    let channels = config.channels as usize;
    device.build_output_stream(
        config,
        move |out: &mut [T], _info: &OutputCallbackInfo| {
            // For F32 fast path, specialize or render into a pre-allocated RT scratch buffer
            // (never allocate inside this callback!).
            for s in out.iter_mut() {
                *s = T::EQUILIBRIUM;
            }
            let _ = (&mut render_interleaved_f32, channels);
        },
        err_fn,
        None,
    )
}

let stream = match supported.sample_format() {
    SampleFormat::F32 => { /* direct &mut [f32] zero-copy path */ }
    SampleFormat::I16 => { /* convert pre-allocated f32 scratch via i16::from_sample */ }
    SampleFormat::U16 => { /* convert pre-allocated f32 scratch via u16::from_sample */ }
    other => return Err(EngineError::UnsupportedSampleFormat(other.to_string())),
};
stream.play()?;
```

---

## 4. Compiler-Verified `Send` / `Sync` Semantics (CRITICAL on macOS CoreAudio)

Verified by `rustc` on `cpal 0.16.0` (macOS CoreAudio):

| Type | `Send` | `Sync` | Notes |
| --- | :---: | :---: | --- |
| `cpal::Host` | Yes | Yes | Safe to create/store anywhere. |
| `cpal::Device` | Yes | Yes | `Clone`; safe to pass to audio host thread. |
| **`cpal::Stream`** | **NO** | **NO** | Holds `Option<AudioObjectPropertyListener>` containing `Box<dyn FnMut()>` (not `+ Send`). |

**Architectural Consequence:**
You **cannot** store `cpal::Stream` inside a `Send + Sync` struct (such as `EngineHandle` or `Arc<Mutex<...>>`).
Instead, spawn a dedicated non-RT **Audio Host Thread** (`std::thread::Builder::new().name("isor-audio-host".into()).spawn(...)`) that constructs and owns `cpal::Stream` locally on its stack, controlled via a `std::sync::mpsc::Sender<HostCmd>` (or `async_channel`) for `Start` / `Pause` / `Shutdown`. Dropping `cpal::Stream` stops and tears down the CoreAudio `AudioUnit`.

---

## 5. Headless / CI Safety & Discovered Quirks

1. **Zero-device / Headless CI fallback:** On headless macOS/Linux runners, `host.default_output_device()` frequently returns `None`, or `default_output_config()` / `build_output_stream()` / `play()` returns an OS error. Engine startup MUST treat missing hardware or stream failure as a graceful degraded/offline state (returning `Ok(AudioHostMode::Headless)` or a typed non-panicking `Err`), never `.unwrap()` / `.expect()`.
2. **Dynamic callback frame count:** Even with `BufferSize::Fixed(N)`, CoreAudio can occasionally deliver a callback slice with fewer or slightly different frame counts than `N`. Always pre-allocate the RT `AudioBlockArena` with a generous `max_frames` ceiling (e.g., `4096`) and process `data.len() / channels` in chunks of `<= max_frames` so the RT callback never allocates or panics on unexpected buffer sizes.
3. **Never drop RT resources inside `data_callback`:** `data_callback` runs on the CoreAudio RT thread. Never allocate, lock a `Mutex`, format strings, or `drop()` heap-owning graphs inside it; send retired objects back over `rtrb` to a background collector thread.
4. **`error_callback`:** Invoked on device disconnect (`StreamError::DeviceNotAvailable`) or backend error. Keep it lightweight (set an `AtomicBool` / push a lightweight status code) rather than doing heavy work directly in the CoreAudio listener callback.
