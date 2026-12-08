# Verified Crate Reference: `rubato` v`5.1.0` (Rust 2024 Edition)

Authoritative, compiler-verified API surface for `rubato = "5.1.0"` (with re-exported `audioadapter = "5.0.0"` and `audioadapter-buffers = "5.2.0"`), verified in a Rust 2024 test suite for offline high-quality resampling (`44100 <-> 48000`, `96000 -> 48000`) with exact delay and tail handling.

---

## 1. Dependency & Imports

```toml
rubato = "5.1.0"
```

- Default features include `fft_resampler` (enables `Fft` synchronous resampler).
- `rubato` re-exports `audioadapter` and `audioadapter_buffers` directly — no extra `Cargo.toml` entries are required for standard planar/interleaved adapters:

```rust
use rubato::audioadapter_buffers::direct::{InterleavedSlice, SequentialSliceOfVecs};
use rubato::{
    Async, Fft, FixedAsync, FixedSync, Indexing, Resampler, SincInterpolationParameters,
    SincInterpolationType, WindowFunction,
};
```

---

## 2. Critical Breaking Changes in `5.1.0` (vs `0.15`/`0.16`)

1. **`audioadapter` buffer traits:** `Resampler` methods take `&dyn Adapter<T>` / `&mut dyn AdapterMut<T>` instead of `&[Vec<T>]`. Wrap planar `&[Vec<f32>]` with `SequentialSliceOfVecs::new(...)` / `new_mut(...)`, or interleaved `&[f32]` with `InterleavedSlice::new(...)` / `new_mut(...)`.
2. **`Fft::new` takes 5 arguments** (removed `sub_chunks`, which is now auto-derived as `(chunk_size / 256).max(1)`):
   `Fft::<f32>::new(sr_in, sr_out, chunk_size, nbr_channels, FixedSync::Both)`. Use `Fft::new_custom(...)` to override `sub_chunks` or `WindowFunction`.
3. **`SincInterpolationParameters::f_cutoff` is `Option<f32>`** (NOT `f32`). Pass `None` to auto-calculate optimal cutoff, or `Some(0.95)`.
4. **Built-in whole-clip offline methods:** `Resampler::process_all` and `Resampler::process_all_into_buffer` handle chunk looping, `Indexing::partial_len` on the final chunk, zero-padding tail flushing, and `output_delay()` startup-silence trimming automatically.

---

## 3. Core Verified Signatures

```rust
impl<T: Sample> Fft<T> {
    pub fn new(
        sample_rate_input: usize,
        sample_rate_output: usize,
        chunk_size: usize,
        nbr_channels: usize,
        fixed: FixedSync,
    ) -> Result<Self, ResamplerConstructionError>;

    pub fn new_custom(
        sample_rate_input: usize,
        sample_rate_output: usize,
        chunk_size: usize,
        sub_chunks: usize,
        nbr_channels: usize,
        window: WindowFunction,
        fixed: FixedSync,
    ) -> Result<Self, ResamplerConstructionError>;
}

impl<T: Sample> Async<T> {
    pub fn new_sinc(
        resample_ratio: f64,
        max_resample_ratio_relative: f64,
        parameters: &SincInterpolationParameters,
        chunk_size: usize,
        nbr_channels: usize,
        fixed: FixedAsync,
    ) -> Result<Self, ResamplerConstructionError>;
}

pub trait Resampler<T: Sample>: Send {
    fn output_delay(&self) -> usize;
    fn resample_ratio(&self) -> f64;
    fn reset(&mut self);
    fn input_frames_next(&self) -> usize;
    fn output_frames_next(&self) -> usize;

    fn process_into_buffer(
        &mut self,
        buffer_in: &dyn Adapter<T>,
        buffer_out: &mut dyn AdapterMut<T>,
        indexing: Option<&Indexing>,
    ) -> ResampleResult<(usize, usize)>;

    fn process_all_needed_output_len(&mut self, input_len: usize) -> usize;

    fn process_all_into_buffer(
        &mut self,
        buffer_in: &dyn Adapter<T>,
        buffer_out: &mut dyn AdapterMut<T>,
        input_len: usize,
        active_channels_mask: Option<&[bool]>,
    ) -> ResampleResult<(usize, usize)>;

    fn process_all(
        &mut self,
        buffer_in: &dyn Adapter<T>,
        input_len: usize,
        active_channels_mask: Option<&[bool]>,
    ) -> ResampleResult<InterleavedOwned<T>>;
}
```

---

## 4. Offline High-Quality Resampling Pattern (Planar `Vec<Vec<f32>>`)

```rust
use rubato::audioadapter_buffers::direct::SequentialSliceOfVecs;
use rubato::{Fft, FixedSync, Resampler};

pub fn resample_planar_offline(
    planar_in: &[Vec<f32>],
    sr_in: usize,
    sr_out: usize,
) -> Result<Vec<Vec<f32>>, String> {
    let channels = planar_in.len();
    if channels == 0 || sr_in == sr_out {
        return Ok(planar_in.to_vec());
    }
    let input_len = planar_in[0].len();
    if input_len == 0 {
        return Ok(vec![Vec::new(); channels]);
    }

    let mut resampler = Fft::<f32>::new(sr_in, sr_out, 1024, channels, FixedSync::Both)
        .map_err(|e| e.to_string())?;
    let needed = resampler.process_all_needed_output_len(input_len);
    let mut planar_out = vec![vec![0.0f32; needed]; channels];

    let adapter_in = SequentialSliceOfVecs::new(planar_in, channels, input_len)
        .map_err(|e| e.to_string())?;
    let mut adapter_out = SequentialSliceOfVecs::new_mut(&mut planar_out, channels, needed)
        .map_err(|e| e.to_string())?;

    let (_consumed, produced) = resampler
        .process_all_into_buffer(&adapter_in, &mut adapter_out, input_len, None)
        .map_err(|e| e.to_string())?;

    // Exact rational frame count avoids +1 IEEE-754 ceil() overshoot (see §5)
    let exact_len = ((input_len as u128 * sr_out as u128 + (sr_in as u128 / 2)) / sr_in as u128)
        as usize;
    let final_len = produced.min(exact_len);
    for ch in &mut planar_out {
        ch.truncate(final_len);
    }
    Ok(planar_out)
}
```

---

## 5. Compiler-Verified Semantics & Discovered Quirks

| Type | `Send` | `Sync` | Notes |
| --- | :---: | :---: | --- |
| `Fft<f32>` | Yes | No | Own per worker/import task; call `reset()` to reuse. |
| `Async<f32>` | Yes | No | Own per worker/import task; supports dynamic ratio changes. |

1. **`+1` frame overshoot in `process_all` / `process_all_into_buffer`:** Internally, `rubato` computes `expected_output_len = (self.resample_ratio() * input_len as f64).ceil() as usize`. For `44100 -> 48000` with `input_len = 44100`, `48000.0 / 44100.0 * 44100.0 = 48000.00000000001`, so `.ceil()` returns **`48001`** instead of `48000`. Always clamp/truncate to the exact integer-rational frame count when exact clip duration is required.
2. **Sub-sample group-delay precision in `Fft`:** `Fft::output_delay()` returns `fft_size_out / 2` (integer). Because even-length symmetric linear-phase windows have group delay `(N - 1) / 2`, the output trimmed by `output_delay()` can exhibit a `±0.5` sample sub-sample offset (empirically verified: `+0.5` frames at `44100 -> 48000`, `-0.5` frames at `48000 -> 44100`, `0.0` frames at `96000 -> 48000`).
3. **Never size `chunk_size` to the whole clip:** Keep `chunk_size` around `1024` and use `process_all` / `process_all_into_buffer` so FFT scratch buffers stay small and startup delay is trimmed automatically.
4. **Offline / background only:** Allocate and run `rubato` resamplers on background import/export threads, never on the CoreAudio real-time callback.
