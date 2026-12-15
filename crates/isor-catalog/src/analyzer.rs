//! Deterministic audio decoding, EBU R128 loudness, spectral/dynamic/tempo/pitch extraction,
//! and semantic auto-tagging for `isor-catalog`.

use std::collections::HashSet;
use std::f64::consts::PI;
use std::io::Cursor;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use isor_core::{MAX_BPM, MAX_SAMPLE_RATE, MIN_BPM, MIN_SAMPLE_RATE, PitchClass};
use isor_protocol::{
    MAX_CREST_FACTOR_DB, MAX_SAMPLE_LUFS, MAX_SPECTRAL_CENTROID_HZ, MIN_CREST_FACTOR_DB,
    MIN_SAMPLE_LUFS, MIN_SPECTRAL_CENTROID_HZ, OfflineRenderBuffer, SampleCategory,
    SpectralBrightness, round_bpm, round_db_f32,
};
use sha2::{Digest, Sha256};
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;

use crate::error::CatalogError;

const FFT_SIZE: usize = 1024;
const FFT_HOP: usize = 512;
const MAX_FFT_FRAMES: usize = 64;
const MIN_LOOP_DURATION_MS: u32 = 1_500;
const MIN_AUTOCORR_BPM: f64 = 60.0;
const MAX_AUTOCORR_BPM: f64 = 180.0;
const PITCH_MIN_HZ: f64 = 32.703_195_662_574_83; // C1 (MIDI 24)
const PITCH_MAX_HZ: f64 = 2_093.004_522_404_789; // C7 (MIDI 96)

/// Complete acoustic and semantic feature summary extracted from a local audio sample.
#[derive(Clone, Debug, PartialEq)]
pub struct AnalyzedSample {
    pub sha256: String,
    pub duration_ms: u32,
    pub sample_rate: u32,
    pub bpm: Option<f64>,
    pub root_midi_note: Option<u8>,
    pub key_name: Option<String>,
    pub integrated_lufs: f32,
    pub spectral_centroid_hz: f32,
    pub crest_factor_db: f32,
    pub category: SampleCategory,
    pub tags: Vec<String>,
}

/// Returns `true` when `path` carries a supported audio sample extension (`.wav`, `.flac`, `.mp3`).
#[must_use]
pub fn is_supported_audio_path(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    ext.eq_ignore_ascii_case("wav")
        || ext.eq_ignore_ascii_case("flac")
        || ext.eq_ignore_ascii_case("mp3")
}

/// Computes a lowercase 64-character SHA-256 hex digest for raw file bytes.
#[must_use]
pub fn sha256_hex_bytes(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Decodes a local `.wav`, `.flac`, or `.mp3` file via `symphonia` (`0.6.1`) and extracts
/// its deterministic acoustic features, category classification, and semantic tags.
pub fn analyze_audio_file(
    path: &Path,
    cancel: Option<&AtomicBool>,
) -> Result<AnalyzedSample, CatalogError> {
    if is_cancelled(cancel) {
        return Err(CatalogError::Cancelled);
    }
    if !is_supported_audio_path(path) {
        return Err(CatalogError::UnsupportedFormat {
            path: path.to_path_buf(),
        });
    }

    let bytes = std::fs::read(path).map_err(|source| CatalogError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if is_cancelled(cancel) {
        return Err(CatalogError::Cancelled);
    }

    let sha256 = sha256_hex_bytes(&bytes);
    let ext_hint = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());
    let buffer = decode_bytes_to_stereo(bytes, ext_hint.as_deref(), path, cancel)?;
    if is_cancelled(cancel) {
        return Err(CatalogError::Cancelled);
    }

    Ok(analyze_pcm(&buffer, path, sha256))
}

/// Runs deterministic acoustic extraction and semantic auto-tagging on decoded stereo PCM.
#[must_use]
pub fn analyze_pcm(buf: &OfflineRenderBuffer, path: &Path, sha256: String) -> AnalyzedSample {
    let frame_count = buf.frame_len();
    let sample_rate = buf.sample_rate.clamp(MIN_SAMPLE_RATE, MAX_SAMPLE_RATE);
    let duration_ms = compute_duration_ms(frame_count, sample_rate);

    let loudness = isor_analysis::measure_ebu_r128_lufs(buf);
    let integrated_lufs = if loudness.integrated_lufs.is_finite() {
        round_db_f32(
            loudness
                .integrated_lufs
                .clamp(MIN_SAMPLE_LUFS, MAX_SAMPLE_LUFS),
        )
    } else {
        MIN_SAMPLE_LUFS
    };

    let mut mono = Vec::with_capacity(frame_count);
    let mut peak = 0.0_f64;
    let mut sum_sq_l = 0.0_f64;
    let mut sum_sq_r = 0.0_f64;
    for (&raw_l, &raw_r) in buf.left[..frame_count]
        .iter()
        .zip(&buf.right[..frame_count])
    {
        let l = sanitize_f32(raw_l);
        let r = sanitize_f32(raw_r);
        let lf = f64::from(l);
        let rf = f64::from(r);
        let m = 0.5 * (lf + rf);
        mono.push(m as f32);
        let abs_lr = lf.abs().max(rf.abs());
        if abs_lr > peak {
            peak = abs_lr;
        }
        sum_sq_l += lf * lf;
        sum_sq_r += rf * rf;
    }

    let rms = if frame_count > 0 {
        let frames_f64 = frame_count as f64;
        let rms_l = (sum_sq_l / frames_f64).sqrt();
        let rms_r = (sum_sq_r / frames_f64).sqrt();
        rms_l.max(rms_r)
    } else {
        0.0
    };
    let crest_factor_db = compute_crest_factor_db(peak, rms);
    let spectral_centroid_hz = compute_spectral_centroid_hz(&mono, sample_rate);

    let (stem_tokens, parent_tokens) = tokenize_path(path);
    let has_loop_hint = stem_tokens.iter().chain(parent_tokens.iter()).any(|t| {
        matches!(
            t.as_str(),
            "loop" | "loops" | "break" | "groove" | "drumloop" | "bpm"
        )
    });
    let filename_bpm_hint = extract_bpm_hint(&stem_tokens);

    let bpm = if duration_ms >= MIN_LOOP_DURATION_MS || has_loop_hint || filename_bpm_hint.is_some()
    {
        detect_bpm_autocorr(&mono, sample_rate)
            .or(filename_bpm_hint)
            .map(round_bpm)
    } else {
        None
    };

    let (root_midi_note, detected_key) = detect_root_pitch_yin(&mono, sample_rate);
    let key_name = detected_key.or_else(|| extract_key_hint(&stem_tokens));

    let category = classify_sample(
        &stem_tokens,
        &parent_tokens,
        duration_ms,
        spectral_centroid_hz,
        crest_factor_db,
        bpm,
        root_midi_note,
    );

    let tags = build_semantic_tags(
        category,
        spectral_centroid_hz,
        crest_factor_db,
        duration_ms,
        bpm,
        key_name.as_deref(),
        &stem_tokens,
    );

    AnalyzedSample {
        sha256,
        duration_ms,
        sample_rate,
        bpm,
        root_midi_note,
        key_name,
        integrated_lufs,
        spectral_centroid_hz,
        crest_factor_db,
        category,
        tags,
    }
}

fn decode_bytes_to_stereo(
    bytes: Vec<u8>,
    ext_hint: Option<&str>,
    source_path: &Path,
    cancel: Option<&AtomicBool>,
) -> Result<OfflineRenderBuffer, CatalogError> {
    let mss = MediaSourceStream::new(Box::new(Cursor::new(bytes)), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = ext_hint {
        hint.with_extension(ext);
    }

    let mut format = symphonia::default::get_probe()
        .probe(
            &hint,
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .map_err(|err| CatalogError::Decode {
            path: source_path.to_path_buf(),
            reason: err.to_string(),
        })?;

    let track = format
        .default_track(TrackType::Audio)
        .ok_or_else(|| CatalogError::Decode {
            path: source_path.to_path_buf(),
            reason: "no default audio track".to_owned(),
        })?;
    let track_id = track.id;
    let audio_params = track
        .codec_params
        .as_ref()
        .and_then(|params| params.audio())
        .ok_or_else(|| CatalogError::Decode {
            path: source_path.to_path_buf(),
            reason: "missing audio codec parameters".to_owned(),
        })?
        .clone();

    let sample_rate = audio_params
        .sample_rate
        .ok_or_else(|| CatalogError::Decode {
            path: source_path.to_path_buf(),
            reason: "missing sample rate".to_owned(),
        })?;
    if !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&sample_rate) {
        return Err(CatalogError::Decode {
            path: source_path.to_path_buf(),
            reason: format!(
                "unsupported sample rate {sample_rate} Hz (expected {MIN_SAMPLE_RATE}..={MAX_SAMPLE_RATE})"
            ),
        });
    }

    let channel_count = audio_params
        .channels
        .as_ref()
        .map(|c| c.count())
        .ok_or_else(|| CatalogError::Decode {
            path: source_path.to_path_buf(),
            reason: "missing channel layout".to_owned(),
        })?;
    if channel_count == 0 {
        return Err(CatalogError::Decode {
            path: source_path.to_path_buf(),
            reason: "audio stream has zero channels".to_owned(),
        });
    }

    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(&audio_params, &AudioDecoderOptions::default())
        .map_err(|err| CatalogError::Decode {
            path: source_path.to_path_buf(),
            reason: err.to_string(),
        })?;

    let mut left = Vec::new();
    let mut right = Vec::new();
    let mut scratch_planar: Vec<Vec<f32>> = Vec::new();

    loop {
        if is_cancelled(cancel) {
            return Err(CatalogError::Cancelled);
        }
        let packet = match format.next_packet() {
            Ok(Some(pkt)) => pkt,
            Ok(None) => break,
            Err(SymphoniaError::IoError(err))
                if err.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break;
            }
            Err(err) => {
                return Err(CatalogError::Decode {
                    path: source_path.to_path_buf(),
                    reason: err.to_string(),
                });
            }
        };
        if packet.track_id != track_id {
            continue;
        }
        match decoder.decode(&packet) {
            Ok(decoded) => {
                decoded.copy_to_vecs_planar(&mut scratch_planar);
                if let Some(ch0) = scratch_planar.first() {
                    let ch1 = scratch_planar.get(1).unwrap_or(ch0);
                    left.reserve(ch0.len());
                    right.reserve(ch0.len());
                    for (&sl, &sr) in ch0.iter().zip(ch1.iter()) {
                        left.push(sanitize_f32(sl));
                        right.push(sanitize_f32(sr));
                    }
                }
            }
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(err) => {
                return Err(CatalogError::Decode {
                    path: source_path.to_path_buf(),
                    reason: err.to_string(),
                });
            }
        }
    }

    if left.is_empty() {
        return Err(CatalogError::Decode {
            path: source_path.to_path_buf(),
            reason: "decoded audio stream contains zero frames".to_owned(),
        });
    }

    Ok(OfflineRenderBuffer {
        sample_rate,
        left,
        right,
    })
}

fn sanitize_f32(sample: f32) -> f32 {
    if sample.is_finite() { sample } else { 0.0 }
}

fn is_cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel.is_some_and(|flag| flag.load(Ordering::Relaxed))
}

fn compute_duration_ms(frame_count: usize, sample_rate: u32) -> u32 {
    if frame_count == 0 || sample_rate == 0 {
        return 0;
    }
    let sr = u64::from(sample_rate);
    let ms = ((frame_count as u64).saturating_mul(1_000) + sr / 2) / sr;
    ms.max(1).min(u64::from(u32::MAX)) as u32
}

fn compute_crest_factor_db(peak: f64, rms: f64) -> f32 {
    if !peak.is_finite() || !rms.is_finite() || peak <= 1e-9 || rms <= 1e-9 {
        return MIN_CREST_FACTOR_DB;
    }
    let db = 20.0 * (peak / rms).log10();
    if db.is_finite() {
        round_db_f32((db as f32).clamp(MIN_CREST_FACTOR_DB, MAX_CREST_FACTOR_DB))
    } else {
        MIN_CREST_FACTOR_DB
    }
}

/// Computes energy-weighted spectral centroid (Hz) via Hann-windowed Radix-2 FFT across active frames.
fn compute_spectral_centroid_hz(mono: &[f32], sample_rate: u32) -> f32 {
    if mono.is_empty() {
        return MIN_SPECTRAL_CENTROID_HZ;
    }

    let mut hann = [0.0_f64; FFT_SIZE];
    let denom = (FFT_SIZE - 1) as f64;
    for (i, w) in hann.iter_mut().enumerate() {
        *w = 0.5 * (1.0 - (2.0 * PI * (i as f64) / denom).cos());
    }

    let total_frames = if mono.len() <= FFT_SIZE {
        1
    } else {
        (mono.len() - FFT_SIZE) / FFT_HOP + 1
    };
    let stride = (total_frames / MAX_FFT_FRAMES).max(1);

    let mut frame_starts = Vec::with_capacity(total_frames.min(MAX_FFT_FRAMES));
    let mut frame_energies = Vec::with_capacity(total_frames.min(MAX_FFT_FRAMES));
    let mut max_energy = 0.0_f64;

    let mut idx = 0_usize;
    while idx < total_frames {
        let start = idx * FFT_HOP;
        let end = (start + FFT_SIZE).min(mono.len());
        let mut energy = 0.0_f64;
        for &s in &mono[start..end] {
            let v = f64::from(s);
            energy += v * v;
        }
        if energy > max_energy {
            max_energy = energy;
        }
        frame_starts.push(start);
        frame_energies.push(energy);
        idx += stride;
    }

    if max_energy <= 1e-12 {
        return MIN_SPECTRAL_CENTROID_HZ;
    }

    let active_threshold = (max_energy * 0.01).max(1e-12);
    let bin_hz = f64::from(sample_rate) / (FFT_SIZE as f64);
    let nyquist_bins = FFT_SIZE / 2;

    let mut re = [0.0_f64; FFT_SIZE];
    let mut im = [0.0_f64; FFT_SIZE];
    let mut weighted_centroid_sum = 0.0_f64;
    let mut weight_sum = 0.0_f64;

    for (&start, &energy) in frame_starts.iter().zip(&frame_energies) {
        if energy < active_threshold {
            continue;
        }
        re.fill(0.0);
        im.fill(0.0);
        let available = (mono.len() - start).min(FFT_SIZE);
        for i in 0..available {
            re[i] = f64::from(mono[start + i]) * hann[i];
        }

        fft_radix2_in_place(&mut re, &mut im);

        let mut mag_sum = 0.0_f64;
        let mut freq_mag_sum = 0.0_f64;
        for k in 1..=nyquist_bins {
            let mag = re[k].hypot(im[k]);
            mag_sum += mag;
            freq_mag_sum += (k as f64) * bin_hz * mag;
        }

        if mag_sum > 1e-12 {
            let frame_centroid = freq_mag_sum / mag_sum;
            let weight = energy.sqrt();
            weighted_centroid_sum += frame_centroid * weight;
            weight_sum += weight;
        }
    }

    if weight_sum <= 1e-12 {
        return MIN_SPECTRAL_CENTROID_HZ;
    }
    let centroid = (weighted_centroid_sum / weight_sum) as f32;
    if centroid.is_finite() {
        round_db_f32(centroid.clamp(MIN_SPECTRAL_CENTROID_HZ, MAX_SPECTRAL_CENTROID_HZ))
    } else {
        MIN_SPECTRAL_CENTROID_HZ
    }
}

/// Iterative in-place Radix-2 Cooley-Tukey FFT (`N` must be a power of 2).
fn fft_radix2_in_place(re: &mut [f64], im: &mut [f64]) {
    let n = re.len();
    debug_assert!(n.is_power_of_two() && im.len() == n);

    let mut j = 0_usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }

    let mut len = 2_usize;
    while len <= n {
        let half = len >> 1;
        let angle = -2.0 * PI / (len as f64);
        let wlen_re = angle.cos();
        let wlen_im = angle.sin();

        let mut start = 0_usize;
        while start < n {
            let mut w_re = 1.0_f64;
            let mut w_im = 0.0_f64;
            for k in 0..half {
                let u_idx = start + k;
                let v_idx = u_idx + half;
                let u_re = re[u_idx];
                let u_im = im[u_idx];
                let v_re = re[v_idx] * w_re - im[v_idx] * w_im;
                let v_im = re[v_idx] * w_im + im[v_idx] * w_re;

                re[u_idx] = u_re + v_re;
                im[u_idx] = u_im + v_im;
                re[v_idx] = u_re - v_re;
                im[v_idx] = u_im - v_im;

                let next_w_re = w_re * wlen_re - w_im * wlen_im;
                let next_w_im = w_re * wlen_im + w_im * wlen_re;
                w_re = next_w_re;
                w_im = next_w_im;
            }
            start += len;
        }
        len <<= 1;
    }
}

/// Estimates loop tempo in `[60.0, 180.0]` BPM using onset-envelope autocorrelation.
fn detect_bpm_autocorr(mono: &[f32], sample_rate: u32) -> Option<f64> {
    let hop = ((sample_rate as usize) / 100).max(1); // ~10ms hop (~100 Hz envelope)
    let win = hop.saturating_mul(2);
    if mono.len() < win * 4 {
        return None;
    }

    let env_sr = f64::from(sample_rate) / (hop as f64);
    let num_frames = (mono.len() - win) / hop + 1;
    if num_frames < 80 {
        return None;
    }

    let mut onset = Vec::with_capacity(num_frames);
    let mut prev_log_rms = 0.0_f64;
    let mut max_onset = 0.0_f64;

    for f in 0..num_frames {
        let start = f * hop;
        let end = (start + win).min(mono.len());
        let mut sum_sq = 0.0_f64;
        for &s in &mono[start..end] {
            let v = f64::from(s);
            sum_sq += v * v;
        }
        let rms = (sum_sq / ((end - start) as f64)).sqrt();
        let log_rms = (1.0 + 50.0 * rms).ln();
        let diff = if f == 0 {
            0.0
        } else {
            (log_rms - prev_log_rms).max(0.0)
        };
        prev_log_rms = log_rms;
        if diff > max_onset {
            max_onset = diff;
        }
        onset.push(diff);
    }

    if max_onset <= 1e-6 {
        return None;
    }

    let peak_thresh = max_onset * 0.15;
    let mut distinct_peaks = 0_usize;
    let mut last_peak_idx: Option<usize> = None;
    for i in 1..(onset.len() - 1) {
        if onset[i] >= peak_thresh
            && onset[i] >= onset[i - 1]
            && onset[i] >= onset[i + 1]
            && last_peak_idx.is_none_or(|prev| i.saturating_sub(prev) >= 8)
        {
            distinct_peaks += 1;
            last_peak_idx = Some(i);
        }
    }
    if distinct_peaks < 2 {
        return None;
    }

    let acf_zero: f64 = onset.iter().map(|&v| v * v).sum();
    if acf_zero <= 1e-12 {
        return None;
    }

    let min_lag = ((60.0 * env_sr / MAX_AUTOCORR_BPM).floor() as usize).max(1);
    let max_lag = ((60.0 * env_sr / MIN_AUTOCORR_BPM).ceil() as usize).min(onset.len() - 1);
    if min_lag >= max_lag {
        return None;
    }

    let mut acf = vec![0.0_f64; onset.len()];
    let max_needed_lag = (max_lag.saturating_mul(2)).min(onset.len() - 1);
    for lag in min_lag..=max_needed_lag {
        let mut sum = 0.0_f64;
        for i in 0..(onset.len() - lag) {
            sum += onset[i] * onset[i + lag];
        }
        acf[lag] = sum;
    }

    let mut best_lag = min_lag;
    let mut best_score = -1.0_f64;

    for lag in min_lag..=max_lag {
        let bpm = 60.0 * env_sr / (lag as f64);
        let prior = 1.0 + 0.08 * (-0.5 * ((bpm - 120.0) / 35.0).powi(2)).exp();
        let harmonic = if lag * 2 < acf.len() {
            0.35 * acf[lag * 2]
        } else {
            0.0
        };
        let score = (acf[lag] + harmonic) * prior;
        if score > best_score {
            best_score = score;
            best_lag = lag;
        }
    }

    let confidence = acf[best_lag] / acf_zero;
    if confidence < 0.12 {
        return None;
    }

    let refined_lag = if best_lag > min_lag && best_lag < max_lag {
        parabolic_peak_offset(acf[best_lag - 1], acf[best_lag], acf[best_lag + 1]) + best_lag as f64
    } else {
        best_lag as f64
    };

    if refined_lag <= 0.0 || !refined_lag.is_finite() {
        return None;
    }
    let bpm = (60.0 * env_sr / refined_lag).clamp(MIN_AUTOCORR_BPM, MAX_AUTOCORR_BPM);
    Some(bpm)
}

/// Deterministic YIN (CMNDF) pitch detector returning `(Option<u8>, Option<String>)` for pitched samples.
fn detect_root_pitch_yin(mono: &[f32], sample_rate: u32) -> (Option<u8>, Option<String>) {
    let sr = f64::from(sample_rate);
    let tau_min = ((sr / PITCH_MAX_HZ).floor() as usize).max(2);
    let tau_max_ideal = (sr / PITCH_MIN_HZ).ceil() as usize;

    let min_needed = (tau_min + 4) * 2;
    if mono.len() < min_needed {
        return (None, None);
    }

    // Skip a short initial attack transient when there is enough sustain body.
    let attack_skip = if mono.len() > tau_max_ideal * 2 + (sample_rate as usize / 25) {
        (sample_rate as usize) / 100
    } else {
        0
    };
    let search_slice = &mono[attack_skip..];
    let window_span = (tau_max_ideal * 2).min(search_slice.len());

    // Pick the highest-energy window within the first ~1.5 seconds of sustain.
    let scan_limit = search_slice.len().min(sample_rate as usize * 3 / 2);
    let mut best_start = 0_usize;
    let mut best_energy = -1.0_f64;
    let step = (window_span / 4).max(1);
    let mut pos = 0_usize;
    while pos + window_span <= scan_limit {
        let mut energy = 0.0_f64;
        for &s in &search_slice[pos..(pos + window_span)] {
            let v = f64::from(s);
            energy += v * v;
        }
        if energy > best_energy {
            best_energy = energy;
            best_start = pos;
        }
        pos += step;
    }
    if best_energy <= 1e-8 {
        return (None, None);
    }

    let segment = &search_slice[best_start..(best_start + window_span)];
    let tau_max = (segment.len() / 2).min(tau_max_ideal);
    if tau_max <= tau_min + 2 {
        return (None, None);
    }
    let window_len = tau_max;

    let mut diff = vec![0.0_f64; tau_max + 1];
    for tau in 1..=tau_max {
        let mut sum = 0.0_f64;
        for j in 0..window_len {
            let delta = f64::from(segment[j]) - f64::from(segment[j + tau]);
            sum += delta * delta;
        }
        diff[tau] = sum;
    }

    let mut cmndf = vec![1.0_f64; tau_max + 1];
    let mut running_sum = 0.0_f64;
    for tau in 1..=tau_max {
        running_sum += diff[tau];
        cmndf[tau] = if running_sum > 1e-12 {
            diff[tau] * (tau as f64) / running_sum
        } else {
            1.0
        };
    }

    let mut chosen_tau: Option<usize> = None;
    let mut tau = tau_min;
    while tau <= tau_max {
        if cmndf[tau] < 0.18 {
            while tau < tau_max && cmndf[tau + 1] < cmndf[tau] {
                tau += 1;
            }
            chosen_tau = Some(tau);
            break;
        }
        tau += 1;
    }

    if chosen_tau.is_none() {
        let mut min_val = f64::INFINITY;
        let mut min_tau = tau_min;
        for (t, &val) in cmndf.iter().enumerate().take(tau_max + 1).skip(tau_min) {
            if val < min_val {
                min_val = val;
                min_tau = t;
            }
        }
        if min_val < 0.22 {
            chosen_tau = Some(min_tau);
        }
    }

    let best_tau = match chosen_tau {
        Some(t) => t,
        None => return (None, None),
    };

    let refined_tau = if best_tau > tau_min && best_tau < tau_max {
        parabolic_valley_offset(cmndf[best_tau - 1], cmndf[best_tau], cmndf[best_tau + 1])
            + best_tau as f64
    } else {
        best_tau as f64
    };

    if refined_tau <= 0.0 || !refined_tau.is_finite() {
        return (None, None);
    }

    let f0 = sr / refined_tau;
    if !(PITCH_MIN_HZ..=PITCH_MAX_HZ).contains(&f0) {
        return (None, None);
    }

    let midi_f = 69.0 + 12.0 * (f0 / 440.0).log2();
    if !midi_f.is_finite() {
        return (None, None);
    }
    let midi_note = midi_f.round().clamp(0.0, 127.0) as u8;
    let key_name = PitchClass::from_semitone(midi_note % 12)
        .sharp_name()
        .to_owned();
    (Some(midi_note), Some(key_name))
}

fn parabolic_peak_offset(left: f64, center: f64, right: f64) -> f64 {
    let denom = left - 2.0 * center + right;
    if denom >= -1e-12 {
        return 0.0;
    }
    (0.5 * (left - right) / denom).clamp(-0.5, 0.5)
}

fn parabolic_valley_offset(left: f64, center: f64, right: f64) -> f64 {
    let denom = left - 2.0 * center + right;
    if denom <= 1e-12 {
        return 0.0;
    }
    (0.5 * (left - right) / denom).clamp(-0.5, 0.5)
}

fn tokenize_path(path: &Path) -> (Vec<String>, Vec<String>) {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    let stem_tokens = split_identifier_tokens(stem);

    let mut parent_tokens = Vec::new();
    if let Some(parent) = path.parent() {
        for comp in parent.components().rev().take(2) {
            if let Some(text) = comp.as_os_str().to_str() {
                parent_tokens.extend(split_identifier_tokens(text));
            }
        }
    }
    (stem_tokens, parent_tokens)
}

fn split_identifier_tokens(raw: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '#' {
            current.push(ch.to_ascii_lowercase());
        } else if !current.is_empty() {
            tokens.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn extract_bpm_hint(tokens: &[String]) -> Option<f64> {
    for (idx, tok) in tokens.iter().enumerate() {
        if let Some(prefix) = tok.strip_suffix("bpm")
            && let Ok(val) = prefix.parse::<f64>()
            && (MIN_BPM..=MAX_BPM).contains(&val)
        {
            return Some(val);
        }
        if tok == "bpm" {
            if idx > 0
                && let Ok(val) = tokens[idx - 1].parse::<f64>()
                && (MIN_BPM..=MAX_BPM).contains(&val)
            {
                return Some(val);
            }
            if idx + 1 < tokens.len()
                && let Ok(val) = tokens[idx + 1].parse::<f64>()
                && (MIN_BPM..=MAX_BPM).contains(&val)
            {
                return Some(val);
            }
        }
    }
    None
}

fn extract_key_hint(tokens: &[String]) -> Option<String> {
    for tok in tokens {
        if tok.len() < 2 || tok.len() > 7 {
            continue;
        }
        let (cleaned, has_explicit_mode, has_short_m) = if let Some(s) = tok
            .strip_suffix("minor")
            .or_else(|| tok.strip_suffix("major"))
            .or_else(|| tok.strip_suffix("min"))
            .or_else(|| tok.strip_suffix("maj"))
        {
            (s, true, false)
        } else if let Some(s) = tok.strip_suffix('m') {
            (s, false, true)
        } else {
            (tok.as_str(), false, false)
        };
        if let Some(pc) = parse_filename_key_pitch_class(cleaned, has_explicit_mode, has_short_m) {
            return Some(pc.sharp_name().to_owned());
        }
    }
    None
}

fn parse_filename_key_pitch_class(
    cleaned: &str,
    has_explicit_mode: bool,
    has_short_m: bool,
) -> Option<PitchClass> {
    let mut chars = cleaned.chars();
    let first = chars.next()?.to_ascii_uppercase();
    if !matches!(first, 'A'..='G') {
        return None;
    }
    let rest = chars.as_str();
    let canonical = match rest {
        "" => {
            if !has_explicit_mode && !has_short_m {
                return None;
            }
            first.to_string()
        }
        "#" => format!("{first}#"),
        "s" => {
            if !has_explicit_mode {
                return None;
            }
            format!("{first}#")
        }
        "b" => {
            if matches!(first, 'D' | 'C' | 'F') && !has_explicit_mode {
                return None;
            }
            format!("{first}b")
        }
        _ => return None,
    };
    PitchClass::parse(&canonical).ok()
}

pub(crate) fn parse_pitch_class_case_insensitive(raw: &str) -> Option<PitchClass> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut chars = trimmed.chars();
    let first = chars.next()?.to_ascii_uppercase();
    let rest: String = chars.collect();
    let canonical = match rest.to_ascii_lowercase().as_str() {
        "" => first.to_string(),
        "#" | "s" | "sharp" => format!("{first}#"),
        "b" | "flat" => format!("{first}b"),
        _ => return None,
    };
    PitchClass::parse(&canonical).ok()
}

fn classify_from_tokens(tokens: &[String]) -> Option<SampleCategory> {
    if tokens
        .iter()
        .any(|t| matches!(t.as_str(), "loop" | "loops" | "break" | "drumloop"))
    {
        return Some(SampleCategory::Loop);
    }
    for tok in tokens {
        match tok.as_str() {
            "kick" | "bd" | "bassdrum" => return Some(SampleCategory::Kick),
            "snare" | "sd" | "rim" | "rimshot" => return Some(SampleCategory::Snare),
            "hihat" | "hat" | "hh" | "chh" | "ohh" | "closedhat" | "openhat" => {
                return Some(SampleCategory::HiHat);
            }
            "clap" | "cp" | "handclap" => return Some(SampleCategory::Clap),
            _ => {}
        }
    }
    // Check adjacent "hi" + "hat"
    if tokens
        .windows(2)
        .any(|w| w[0] == "hi" && (w[1] == "hat" || w[1] == "hats"))
    {
        return Some(SampleCategory::HiHat);
    }
    for tok in tokens {
        if let Some(cat) = SampleCategory::parse(tok)
            && cat != SampleCategory::Other
        {
            return Some(cat);
        }
    }
    None
}

fn classify_sample(
    stem_tokens: &[String],
    parent_tokens: &[String],
    duration_ms: u32,
    spectral_centroid_hz: f32,
    crest_factor_db: f32,
    bpm: Option<f64>,
    root_midi_note: Option<u8>,
) -> SampleCategory {
    if let Some(cat) = classify_from_tokens(stem_tokens) {
        return cat;
    }
    if let Some(cat) = classify_from_tokens(parent_tokens) {
        return cat;
    }

    // Acoustic fallback classification when filename/path carries no category keywords.
    if duration_ms >= MIN_LOOP_DURATION_MS && bpm.is_some() {
        return SampleCategory::Loop;
    }
    if spectral_centroid_hz >= 3_500.0 && duration_ms <= 900 && root_midi_note.is_none() {
        return SampleCategory::HiHat;
    }
    if spectral_centroid_hz < 900.0 && crest_factor_db >= 6.5 && duration_ms <= 1_200 {
        return SampleCategory::Kick;
    }
    if let Some(midi) = root_midi_note {
        if midi <= 52 || (midi <= 57 && spectral_centroid_hz < 350.0) {
            return SampleCategory::Bass;
        }
        return SampleCategory::Keys;
    }
    if duration_ms <= 1_000
        && crest_factor_db >= 7.0
        && (900.0..3_500.0).contains(&spectral_centroid_hz)
    {
        return SampleCategory::Snare;
    }
    if duration_ms >= MIN_LOOP_DURATION_MS {
        return SampleCategory::Fx;
    }
    SampleCategory::Other
}

fn build_semantic_tags(
    category: SampleCategory,
    spectral_centroid_hz: f32,
    crest_factor_db: f32,
    duration_ms: u32,
    bpm: Option<f64>,
    key_name: Option<&str>,
    stem_tokens: &[String],
) -> Vec<String> {
    let mut tags = Vec::new();
    let mut seen = HashSet::new();
    let mut push_tag = |raw: &str| {
        let lower = raw.trim().to_ascii_lowercase();
        if !lower.is_empty() && seen.insert(lower.clone()) {
            tags.push(lower);
        }
    };

    push_tag(category.as_str());

    let brightness = SpectralBrightness::from_centroid_hz(spectral_centroid_hz);
    push_tag(brightness.label());

    if crest_factor_db >= 10.0 {
        push_tag("punchy");
    } else if crest_factor_db <= 5.5 {
        push_tag("smooth");
    }

    if duration_ms <= 600 {
        push_tag("oneshot");
    } else if duration_ms >= MIN_LOOP_DURATION_MS && bpm.is_some() {
        push_tag("loop");
    }

    if let Some(b) = bpm {
        let rounded = b.round() as u32;
        push_tag(&format!("{rounded}bpm"));
    }

    if let Some(key) = key_name {
        push_tag(key);
    }

    for tok in stem_tokens {
        if tok.len() >= 2 {
            push_tag(tok);
        }
    }

    tags
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unpitched_noise_buffer(sr: u32, duration_ms: u32) -> OfflineRenderBuffer {
        let frames = ((u64::from(sr) * u64::from(duration_ms)) / 1000) as usize;
        let mut left = Vec::with_capacity(frames);
        let mut state: u64 = 0x1234_5678_9ABC_DEF0;
        for _ in 0..frames {
            state ^= state >> 12;
            state ^= state << 25;
            state ^= state >> 27;
            let raw = ((state.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 40) as f64 / 16_777_216.0)
                * 2.0
                - 1.0;
            left.push((raw * 0.4) as f32);
        }
        let right = left.clone();
        OfflineRenderBuffer {
            sample_rate: sr,
            left,
            right,
        }
    }

    #[test]
    fn parabolic_offset_enforces_concavity_and_convexity_signs() {
        // Concave-down peak shifts toward the higher neighbor.
        let peak_shift = parabolic_peak_offset(0.8, 1.0, 0.9);
        assert!(
            peak_shift > 0.0 && peak_shift <= 0.5,
            "expected positive shift toward higher right neighbor, got {peak_shift}"
        );
        // Upward-opening triple (`denom > 0`) is not a peak -> must return 0.0.
        assert_eq!(parabolic_peak_offset(1.2, 1.0, 1.1), 0.0);
        assert_eq!(parabolic_peak_offset(1.0, 1.0, 1.0), 0.0);

        // Concave-up valley shifts toward the lower neighbor.
        let valley_shift = parabolic_valley_offset(0.2, 0.0, 0.1);
        assert!(
            valley_shift > 0.0 && valley_shift <= 0.5,
            "expected positive shift toward lower right neighbor, got {valley_shift}"
        );
        // Downward-opening triple (`denom < 0`) is not a valley -> must return 0.0.
        assert_eq!(parabolic_valley_offset(-0.2, 0.0, -0.1), 0.0);
        assert_eq!(parabolic_valley_offset(0.0, 0.0, 0.0), 0.0);
    }

    #[test]
    fn extract_key_hint_handles_accidental_modes_and_rejects_non_key_tokens() {
        let cases = [
            ("pad_F#min.wav", Some("F#")),
            ("pad_F#minor.wav", Some("F#")),
            ("chord_Bbmaj.wav", Some("A#")),
            ("chord_C#major.wav", Some("C#")),
            ("synth_Ebmin.wav", Some("D#")),
            ("pad_Aminor.wav", Some("A")),
            ("pad_Cmajor.wav", Some("C")),
            ("pad_fsmin.wav", Some("F#")),
            ("chord_dbmaj.wav", Some("C#")),
            ("kick_0_db.wav", None),
            ("cb_perc.wav", None),
            ("hit_as_is.wav", None),
            ("es_perc.wav", None),
            ("bs_drum.wav", None),
            ("drum_fs.wav", None),
        ];
        let noise = unpitched_noise_buffer(44_100, 300);
        for (filename, expected_key) in cases {
            let analyzed = analyze_pcm(&noise, Path::new(filename), "0".repeat(64));
            assert_eq!(
                analyzed.key_name.as_deref(),
                expected_key,
                "unexpected key_name for {filename}"
            );
        }

        // Explicit `parse_pitch_class_case_insensitive` remains permissive for search queries.
        assert_eq!(
            parse_pitch_class_case_insensitive("fs").map(PitchClass::sharp_name),
            Some("F#")
        );
        assert_eq!(
            parse_pitch_class_case_insensitive("db").map(PitchClass::sharp_name),
            Some("C#")
        );
    }

    #[test]
    fn analyze_pcm_preserves_short_attached_bpm_and_drumloop_hints() {
        let short_kick = unpitched_noise_buffer(44_100, 400);
        let attached = analyze_pcm(&short_kick, Path::new("kick_120bpm.wav"), "1".repeat(64));
        let spaced = analyze_pcm(&short_kick, Path::new("kick_120_bpm.wav"), "1".repeat(64));
        assert_eq!(attached.bpm, Some(120.0));
        assert_eq!(spaced.bpm, Some(120.0));

        // 1-bar high-tempo drumloop (`~1412 ms < MIN_LOOP_DURATION_MS`) with no sharp onsets
        // must preserve `filename_bpm_hint` instead of discarding it to `None`.
        let sr = 44_100_u32;
        let frames = ((u64::from(sr) * 1_412) / 1000) as usize;
        // 500 Hz has exact integer cycles per 10ms hop (441 samples), yielding zero onset ripple.
        let steady: Vec<f32> = (0..frames)
            .map(|i| ((2.0 * PI * 500.0 * (i as f64) / f64::from(sr)).sin() * 0.5) as f32)
            .collect();
        let short_loop = OfflineRenderBuffer {
            sample_rate: sr,
            left: steady.clone(),
            right: steady,
        };
        let analyzed_loop = analyze_pcm(
            &short_loop,
            Path::new("170bpm_drumloop.wav"),
            "2".repeat(64),
        );
        assert_eq!(analyzed_loop.category, SampleCategory::Loop);
        assert_eq!(analyzed_loop.bpm, Some(170.0));

        // Short rhythmic `drumloop` without a filename BPM token also runs autocorr via `has_loop_hint`.
        let beat_period = 60.0 / 170.0;
        let mut pulse = vec![0.0_f32; frames];
        let mut beat_t = 0.0_f64;
        while beat_t < 1.412 {
            let start = (beat_t * f64::from(sr)).round() as usize;
            let hit_len = (sr as usize) / 10;
            for j in 0..hit_len {
                let idx = start + j;
                if idx >= frames {
                    break;
                }
                let local_t = (j as f64) / f64::from(sr);
                let env = (-local_t / 0.020).exp();
                pulse[idx] = ((2.0 * PI * 100.0 * local_t).sin() * env * 0.85) as f32;
            }
            beat_t += beat_period;
        }
        let rhythmic_short_loop = OfflineRenderBuffer {
            sample_rate: sr,
            left: pulse.clone(),
            right: pulse,
        };
        let detected = analyze_pcm(
            &rhythmic_short_loop,
            Path::new("fast_drumloop.wav"),
            "5".repeat(64),
        );
        assert_eq!(detected.category, SampleCategory::Loop);
        let detected_bpm = detected.bpm.expect("drumloop should detect BPM < 1500ms");
        assert!(
            (detected_bpm - 170.0).abs() <= 5.0,
            "expected ~170 BPM for short drumloop, got {detected_bpm}"
        );
    }

    #[test]
    fn analyze_pcm_stereo_crest_factor_avoids_hard_pan_and_antiphase_bias() {
        let sr = 44_100_u32;
        let frames = (sr as usize * 800) / 1000;

        // Hard-panned sustained bass note (`L = 55 Hz sine, R = 0.0`).
        let mut left = Vec::with_capacity(frames);
        for i in 0..frames {
            let t = (i as f64) / f64::from(sr);
            left.push(((2.0 * PI * 55.0 * t).sin() * 0.8) as f32);
        }
        let hard_panned = OfflineRenderBuffer {
            sample_rate: sr,
            left: left.clone(),
            right: vec![0.0; frames],
        };
        let analyzed_pan = analyze_pcm(&hard_panned, Path::new("01_tone.wav"), "3".repeat(64));
        assert!(
            (analyzed_pan.crest_factor_db - 3.01).abs() < 0.5,
            "hard-panned sine crest should be ~3.01 dB, got {}",
            analyzed_pan.crest_factor_db
        );
        assert_eq!(
            analyzed_pan.category,
            SampleCategory::Bass,
            "hard-panned sustained bass must not be misclassified as Kick"
        );

        // Anti-phase stereo sine (`L = +s, R = -s`): mono sum cancels to 0, stereo crest is ~3.01 dB.
        let right_inv: Vec<f32> = left.iter().map(|s| -*s).collect();
        let antiphase = OfflineRenderBuffer {
            sample_rate: sr,
            left,
            right: right_inv,
        };
        let analyzed_anti = analyze_pcm(&antiphase, Path::new("02_wide.wav"), "4".repeat(64));
        assert!(
            (analyzed_anti.crest_factor_db - 3.01).abs() < 0.5,
            "anti-phase sine crest should be ~3.01 dB, got {}",
            analyzed_anti.crest_factor_db
        );
    }
}
