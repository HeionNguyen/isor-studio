//! Audio import (`symphonia` + `rubato`), content-addressed SHA-256 asset hashing,
//! WAV/FLAC offline encoders (`flacenc`), and Standard MIDI File (`.mid`) import/export (`midly`).

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::io::Cursor;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use flacenc::bitsink::ByteSink;
use flacenc::component::BitRepr;
use flacenc::config;
use flacenc::error::Verify;
use flacenc::source::MemSource;
use isor_core::{
    AssetId, BarBeat, ClipId, CoreError, MAX_SAMPLE_RATE, MIN_SAMPLE_RATE, NoteId, Pitch, TempoMap,
    Tick, TimeSignature,
};
use isor_protocol::{
    CompiledMidiClip, CompiledMidiNote, DecodedAudioBuffer, ExportBarRange, GridResolution,
    HumanizeSpec, JobId, OfflineRenderBuffer, ScoreClipMode, SessionViewSnapshot, TrackKind,
    WavBitDepth, WaveformMipmap,
};
use isor_score::format_score;
use midly::num::{u4, u7, u15, u24, u28};
use midly::{Format, Header, MetaMessage, MidiMessage, Smf, Timing, TrackEvent, TrackEventKind};
use rubato::audioadapter_buffers::direct::SequentialSliceOfVecs;
use rubato::{Fft, FixedSync, Resampler};
use sha2::{Digest, Sha256};
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;

use crate::error::SessionError;

const RUBATO_CHUNK_SIZE: usize = 1024;
const MIN_I24_F64: f64 = -8_388_608.0;
const MAX_I24_F64: f64 = 8_388_607.0;

/// Fully decoded, resampled, content-addressed audio asset ready for runtime caching and `.isor/assets/` persistence.
#[derive(Clone, Debug)]
pub struct DecodedAssetPayload {
    pub asset_id: AssetId,
    pub sha256_hex: String,
    pub original_name: Arc<str>,
    pub canonical_wav_bytes: Arc<[u8]>,
    pub buffer: Arc<DecodedAudioBuffer>,
    pub waveform: Arc<WaveformMipmap>,
    pub estimated_bpm: Option<f64>,
}

/// Raw planar `f32` audio decoded via `symphonia`.
#[derive(Clone, Debug)]
pub struct DecodedPlanarAudio {
    pub sample_rate: u32,
    pub channels: u8,
    pub planar: Vec<Vec<f32>>,
}

#[inline]
fn sanitize_f32(sample: f32) -> f32 {
    if sample.is_finite() { sample } else { 0.0 }
}

/// Computes lowercase 64-character SHA-256 hex digest of `bytes`.
#[must_use]
pub fn sha256_hex_bytes(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for byte in digest {
        out.push(HEX[usize::from(byte >> 4)] as char);
        out.push(HEX[usize::from(byte & 0x0F)] as char);
    }
    out
}

/// Decodes raw `.wav`, `.flac`, or `.mp3` bytes into normalized mono/stereo planar `f32` via `symphonia 0.6.1`.
pub fn decode_audio_bytes_to_planar_f32(
    bytes: Vec<u8>,
    ext_hint: Option<&str>,
    source_path: &Path,
    cancel: Option<&AtomicBool>,
    job_id: Option<JobId>,
) -> Result<DecodedPlanarAudio, SessionError> {
    if is_cancelled(cancel) {
        return Err(SessionError::JobCancelled {
            job_id: job_id.unwrap_or(JobId::FIRST),
        });
    }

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
        .map_err(|err| SessionError::MediaDecode {
            path: source_path.to_path_buf(),
            reason: format!("probe: {err}"),
        })?;

    let track = format
        .default_track(TrackType::Audio)
        .ok_or_else(|| SessionError::MediaDecode {
            path: source_path.to_path_buf(),
            reason: "no default audio track found".to_owned(),
        })?;
    let track_id = track.id;
    let audio_params = track
        .codec_params
        .as_ref()
        .and_then(|p| p.audio())
        .ok_or_else(|| SessionError::MediaDecode {
            path: source_path.to_path_buf(),
            reason: "missing audio codec parameters".to_owned(),
        })?
        .clone();

    let sample_rate = audio_params
        .sample_rate
        .ok_or_else(|| SessionError::MediaDecode {
            path: source_path.to_path_buf(),
            reason: "missing audio sample rate".to_owned(),
        })?;
    if !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&sample_rate) {
        return Err(SessionError::Core(CoreError::InvalidSampleRate(sample_rate)));
    }

    let raw_channels = audio_params
        .channels
        .as_ref()
        .map(|ch| ch.count())
        .unwrap_or(0);
    if raw_channels == 0 {
        return Err(SessionError::MediaDecode {
            path: source_path.to_path_buf(),
            reason: "audio stream reports 0 channels".to_owned(),
        });
    }

    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(&audio_params, &AudioDecoderOptions::default())
        .map_err(|err| SessionError::MediaDecode {
            path: source_path.to_path_buf(),
            reason: format!("probe: {err}"),
        })?;

    let mut planar: Vec<Vec<f32>> = vec![Vec::new(); raw_channels];
    let mut scratch: Vec<Vec<f32>> = Vec::new();

    loop {
        if is_cancelled(cancel) {
            return Err(SessionError::JobCancelled {
                job_id: job_id.unwrap_or(JobId::FIRST),
            });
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
                return Err(SessionError::MediaDecode {
                    path: source_path.to_path_buf(),
                    reason: format!("decode: {err}"),
                });
            }
        };
        if packet.track_id != track_id {
            continue;
        }
        match decoder.decode(&packet) {
            Ok(decoded) => {
                decoded.copy_to_vecs_planar(&mut scratch);
                let copy_channels = planar.len().min(scratch.len());
                for ch in 0..copy_channels {
                    planar[ch].extend(scratch[ch].iter().copied().map(sanitize_f32));
                }
            }
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(err) => {
                return Err(SessionError::MediaDecode {
                    path: source_path.to_path_buf(),
                    reason: format!("decode: {err}"),
                });
            }
        }
    }

    let frame_count = planar.first().map_or(0, Vec::len);
    if frame_count == 0 {
        return Err(SessionError::MediaDecode {
            path: source_path.to_path_buf(),
            reason: "decoded audio stream contains zero frames".to_owned(),
        });
    }

    // Normalize channel layout to mono (1) or stereo (2).
    let (norm_channels, norm_planar) = if raw_channels == 1 {
        (1_u8, vec![planar.swap_remove(0)])
    } else {
        let mut iter = planar.into_iter();
        let left = iter.next().unwrap_or_default();
        let right = iter.next().unwrap_or_else(|| left.clone());
        let len = left.len().min(right.len());
        (2_u8, vec![left[..len].to_vec(), right[..len].to_vec()])
    };

    Ok(DecodedPlanarAudio {
        sample_rate,
        channels: norm_channels,
        planar: norm_planar,
    })
}

/// Offline high-quality FFT resampling (`rubato 5.1.0`) with exact integer-rational frame count truncation.
pub fn resample_planar_f32(
    planar_in: &[Vec<f32>],
    sr_in: u32,
    sr_out: u32,
) -> Result<Vec<Vec<f32>>, SessionError> {
    if !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&sr_in) {
        return Err(SessionError::Core(CoreError::InvalidSampleRate(sr_in)));
    }
    if !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&sr_out) {
        return Err(SessionError::Core(CoreError::InvalidSampleRate(sr_out)));
    }

    let channels = planar_in.len();
    if channels == 0 || sr_in == sr_out {
        return Ok(planar_in.to_vec());
    }
    let input_len = planar_in[0].len();
    if input_len == 0 {
        return Ok(vec![Vec::new(); channels]);
    }
    if planar_in.iter().any(|ch| ch.len() != input_len) {
        return Err(SessionError::MediaEncode {
            reason: "planar channels have mismatched frame lengths".to_owned(),
        });
    }

    let mut resampler = Fft::<f32>::new(
        sr_in as usize,
        sr_out as usize,
        RUBATO_CHUNK_SIZE,
        channels,
        FixedSync::Both,
    )
    .map_err(|err| SessionError::MediaEncode {
        reason: format!("failed to construct rubato FFT resampler: {err}"),
    })?;

    let needed = resampler.process_all_needed_output_len(input_len);
    let mut planar_out = vec![vec![0.0_f32; needed]; channels];

    let adapter_in =
        SequentialSliceOfVecs::new(planar_in, channels, input_len).map_err(|err| {
            SessionError::MediaEncode {
                reason: format!("rubato input adapter error: {err}"),
            }
        })?;
    let mut adapter_out =
        SequentialSliceOfVecs::new_mut(&mut planar_out, channels, needed).map_err(|err| {
            SessionError::MediaEncode {
                reason: format!("rubato output adapter error: {err}"),
            }
        })?;

    let (_consumed, produced) = resampler
        .process_all_into_buffer(&adapter_in, &mut adapter_out, input_len, None)
        .map_err(|err| SessionError::MediaEncode {
            reason: format!("rubato resampling error: {err}"),
        })?;

    // Exact rational frame count avoids +1 IEEE-754 ceil() overshoot (docs/refs/rubato-5.1.0.md §5).
    let exact_u128 = (u128::from(input_len as u64) * u128::from(sr_out) + u128::from(sr_in / 2))
        / u128::from(sr_in);
    let exact_len = usize::try_from(exact_u128).unwrap_or(produced);
    let final_len = produced.min(exact_len).max(1);
    for ch in &mut planar_out {
        ch.truncate(final_len);
        for s in ch.iter_mut() {
            *s = sanitize_f32(*s);
        }
    }

    Ok(planar_out)
}

/// Decodes an audio file (`.wav`, `.flac`, `.mp3`), resamples to `target_sample_rate` if needed,
/// computes its content-addressed `sha256-...` [`AssetId`], and builds its 4-level [`WaveformMipmap`].
pub fn import_audio_file(
    source_path: &Path,
    target_sample_rate: u32,
    cancel: Option<&AtomicBool>,
    job_id: Option<JobId>,
    mut on_stage: impl FnMut(&'static str, f32),
) -> Result<DecodedAssetPayload, SessionError> {
    if !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&target_sample_rate) {
        return Err(SessionError::Core(CoreError::InvalidSampleRate(
            target_sample_rate,
        )));
    }
    if is_cancelled(cancel) {
        return Err(SessionError::JobCancelled {
            job_id: job_id.unwrap_or(JobId::FIRST),
        });
    }

    let raw_bytes = fs::read(source_path).map_err(|source| SessionError::Io {
        path: source_path.to_path_buf(),
        source,
    })?;
    let ext_hint = source_path.extension().and_then(|e| e.to_str());
    let original_name: Arc<str> = source_path
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(|| Arc::from("audio.wav"), Arc::from);

    on_stage("decoding", 0.2);
    let decoded = decode_audio_bytes_to_planar_f32(raw_bytes, ext_hint, source_path, cancel, job_id)?;

    if is_cancelled(cancel) {
        return Err(SessionError::JobCancelled {
            job_id: job_id.unwrap_or(JobId::FIRST),
        });
    }

    let final_planar = if decoded.sample_rate != target_sample_rate {
        on_stage("resampling", 0.5);
        resample_planar_f32(&decoded.planar, decoded.sample_rate, target_sample_rate)?
    } else {
        decoded.planar
    };

    if is_cancelled(cancel) {
        return Err(SessionError::JobCancelled {
            job_id: job_id.unwrap_or(JobId::FIRST),
        });
    }

    let buffer = if decoded.channels == 1 {
        let mono = final_planar.into_iter().next().unwrap_or_default();
        Arc::new(DecodedAudioBuffer::new_mono(target_sample_rate, mono)?)
    } else {
        let mut iter = final_planar.into_iter();
        let left = iter.next().unwrap_or_default();
        let right = iter.next().unwrap_or_else(|| left.clone());
        Arc::new(DecodedAudioBuffer::new_stereo(
            target_sample_rate,
            left,
            right,
        )?)
    };

    let canonical_wav = encode_decoded_buffer_wav_f32(&buffer)?;
    let sha256_hex = sha256_hex_bytes(&canonical_wav);
    let asset_id = AssetId::new(format!("sha256-{sha256_hex}"))?;

    on_stage("mipmap", 0.8);
    let waveform = Arc::new(WaveformMipmap::from_planar_f32(
        asset_id.clone(),
        buffer.sample_rate,
        &buffer.left,
        if buffer.channels == 1 {
            None
        } else {
            Some(&buffer.right)
        },
    )?);

    Ok(DecodedAssetPayload {
        asset_id,
        sha256_hex,
        original_name,
        canonical_wav_bytes: Arc::from(canonical_wav),
        buffer,
        waveform,
        estimated_bpm: None,
    })
}

/// Rehydrates a stored `<project>.isor/assets/sha256-<hex>.wav` asset into `Arc<DecodedAudioBuffer>` + `Arc<WaveformMipmap>`.
pub fn load_stored_audio_asset(
    asset_id: &AssetId,
    asset_path: &Path,
) -> Result<(Arc<DecodedAudioBuffer>, Arc<WaveformMipmap>), SessionError> {
    let raw_bytes = fs::read(asset_path).map_err(|source| SessionError::Io {
        path: asset_path.to_path_buf(),
        source,
    })?;
    let ext_hint = asset_path
        .extension()
        .and_then(|e| e.to_str())
        .or(Some("wav"));
    let decoded = decode_audio_bytes_to_planar_f32(raw_bytes, ext_hint, asset_path, None, None)?;

    let buffer = if decoded.channels == 1 {
        let mono = decoded.planar.into_iter().next().unwrap_or_default();
        Arc::new(DecodedAudioBuffer::new_mono(decoded.sample_rate, mono)?)
    } else {
        let mut iter = decoded.planar.into_iter();
        let left = iter.next().unwrap_or_default();
        let right = iter.next().unwrap_or_else(|| left.clone());
        Arc::new(DecodedAudioBuffer::new_stereo(
            decoded.sample_rate,
            left,
            right,
        )?)
    };

    let waveform = Arc::new(WaveformMipmap::from_planar_f32(
        asset_id.clone(),
        buffer.sample_rate,
        &buffer.left,
        if buffer.channels == 1 {
            None
        } else {
            Some(&buffer.right)
        },
    )?);

    Ok((buffer, waveform))
}

/// Encodes a [`DecodedAudioBuffer`] (mono or stereo) as lossless 32-bit IEEE Float WAV (`WAVE_FORMAT_IEEE_FLOAT`).
pub fn encode_decoded_buffer_wav_f32(buf: &DecodedAudioBuffer) -> Result<Vec<u8>, SessionError> {
    let frames = buf.left.len().min(buf.right.len());
    let channels: u16 = if buf.channels == 1 { 1 } else { 2 };
    let bits_per_sample: u16 = 32;
    let block_align: u16 = channels * (bits_per_sample / 8);
    let byte_rate: u32 = buf
        .sample_rate
        .checked_mul(u32::from(block_align))
        .ok_or_else(|| SessionError::MediaEncode {
            reason: "WAV byte rate overflow".to_owned(),
        })?;
    let data_bytes_usize = frames
        .checked_mul(usize::from(block_align))
        .ok_or_else(|| SessionError::MediaEncode {
            reason: "WAV payload size overflow".to_owned(),
        })?;
    let data_bytes = u32::try_from(data_bytes_usize).map_err(|_| SessionError::MediaEncode {
        reason: "WAV payload exceeds 4 GiB RIFF limit".to_owned(),
    })?;
    let riff_size = data_bytes
        .checked_add(36)
        .ok_or_else(|| SessionError::MediaEncode {
            reason: "WAV RIFF header size overflow".to_owned(),
        })?;

    let mut out = Vec::with_capacity(44 + data_bytes_usize);
    write_wav_header(
        &mut out,
        riff_size,
        3, // WAVE_FORMAT_IEEE_FLOAT
        channels,
        buf.sample_rate,
        byte_rate,
        block_align,
        bits_per_sample,
        data_bytes,
    );

    if channels == 1 {
        for i in 0..frames {
            out.extend_from_slice(&sanitize_f32(buf.left[i]).to_le_bytes());
        }
    } else {
        for i in 0..frames {
            out.extend_from_slice(&sanitize_f32(buf.left[i]).to_le_bytes());
            out.extend_from_slice(&sanitize_f32(buf.right[i]).to_le_bytes());
        }
    }
    Ok(out)
}

/// Encodes a stereo [`OfflineRenderBuffer`] to RIFF WAV (`24-bit PCM` or `32-bit IEEE Float`).
pub fn encode_wav_stereo(
    buf: &OfflineRenderBuffer,
    bit_depth: WavBitDepth,
) -> Result<Vec<u8>, SessionError> {
    if buf.left.len() != buf.right.len() {
        return Err(SessionError::MediaEncode {
            reason: "stereo offline buffer left/right channel lengths differ".to_owned(),
        });
    }
    let frames = buf.left.len();
    let channels: u16 = 2;
    let bits_per_sample = bit_depth.bits_per_sample();
    let format_tag: u16 = match bit_depth {
        WavBitDepth::Pcm24 => 1,   // WAVE_FORMAT_PCM
        WavBitDepth::Float32 => 3, // WAVE_FORMAT_IEEE_FLOAT
    };
    let block_align: u16 = channels * (bits_per_sample / 8);
    let byte_rate: u32 = buf
        .sample_rate
        .checked_mul(u32::from(block_align))
        .ok_or_else(|| SessionError::MediaEncode {
            reason: "WAV byte rate overflow".to_owned(),
        })?;
    let data_bytes_usize = frames
        .checked_mul(usize::from(block_align))
        .ok_or_else(|| SessionError::MediaEncode {
            reason: "WAV payload size overflow".to_owned(),
        })?;
    let data_bytes = u32::try_from(data_bytes_usize).map_err(|_| SessionError::MediaEncode {
        reason: "WAV payload exceeds 4 GiB RIFF limit".to_owned(),
    })?;
    let riff_size = data_bytes
        .checked_add(36)
        .ok_or_else(|| SessionError::MediaEncode {
            reason: "WAV RIFF header size overflow".to_owned(),
        })?;

    let mut out = Vec::with_capacity(44 + data_bytes_usize);
    write_wav_header(
        &mut out,
        riff_size,
        format_tag,
        channels,
        buf.sample_rate,
        byte_rate,
        block_align,
        bits_per_sample,
        data_bytes,
    );

    match bit_depth {
        WavBitDepth::Pcm24 => {
            for i in 0..frames {
                for sample in [buf.left[i], buf.right[i]] {
                    let s = f64::from(sanitize_f32(sample)).clamp(-1.0, 1.0);
                    let quantized = (s * MAX_I24_F64)
                        .round()
                        .clamp(MIN_I24_F64, MAX_I24_F64) as i32;
                    let bytes = quantized.to_le_bytes();
                    out.extend_from_slice(&bytes[0..3]);
                }
            }
        }
        WavBitDepth::Float32 => {
            for i in 0..frames {
                out.extend_from_slice(&sanitize_f32(buf.left[i]).to_le_bytes());
                out.extend_from_slice(&sanitize_f32(buf.right[i]).to_le_bytes());
            }
        }
    }

    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn write_wav_header(
    out: &mut Vec<u8>,
    riff_size: u32,
    format_tag: u16,
    channels: u16,
    sample_rate: u32,
    byte_rate: u32,
    block_align: u16,
    bits_per_sample: u16,
    data_bytes: u32,
) {
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16_u32.to_le_bytes());
    out.extend_from_slice(&format_tag.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits_per_sample.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
}

/// Encodes a stereo [`OfflineRenderBuffer`] to pure-Rust 24-bit lossless FLAC via `flacenc 0.5.1`.
pub fn encode_flac_24bit_stereo(buf: &OfflineRenderBuffer) -> Result<Vec<u8>, SessionError> {
    if buf.left.len() != buf.right.len() {
        return Err(SessionError::MediaEncode {
            reason: "stereo offline buffer left/right channel lengths differ".to_owned(),
        });
    }
    let frames = buf.left.len();
    if frames == 0 {
        return Err(SessionError::MediaEncode {
            reason: "cannot encode empty audio buffer to FLAC".to_owned(),
        });
    }

    // Signed 24-bit samples MUST be right-aligned in i32: [-8_388_608, 8_388_607].
    let mut samples_i32 = Vec::with_capacity(frames.saturating_mul(2));
    for i in 0..frames {
        for sample in [buf.left[i], buf.right[i]] {
            let s = f64::from(sanitize_f32(sample)).clamp(-1.0, 1.0);
            let q = (s * MAX_I24_F64)
                .round()
                .clamp(MIN_I24_F64, MAX_I24_F64) as i32;
            samples_i32.push(q);
        }
    }

    let mut cfg = config::Encoder::default();
    cfg.multithread = false;
    let verified = cfg
        .into_verified()
        .map_err(|(_, err)| SessionError::MediaEncode {
            reason: format!("invalid flacenc configuration: {err}"),
        })?;

    let source = MemSource::from_samples(&samples_i32, 2, 24, buf.sample_rate as usize);
    let mut stream = flacenc::encode_with_fixed_block_size(&verified, source, verified.block_size)
        .map_err(|err| SessionError::MediaEncode {
            reason: format!("flacenc encoding failed: {err}"),
        })?;
    // RFC 9639 §8.2: fixed-blocksize streams must advertise `min_block_size == max_block_size == block_size`
    // even when the final audio frame is shorter; restore after `add_frame` shrinks `min_block_size`.
    stream
        .stream_info_mut()
        .set_block_sizes(verified.block_size, verified.block_size)
        .map_err(|err| SessionError::MediaEncode {
            reason: format!("flacenc stream_info block size normalization failed: {err}"),
        })?;

    let mut sink = ByteSink::new();
    stream
        .write(&mut sink)
        .map_err(|err| SessionError::MediaEncode {
            reason: format!("flacenc bitstream write failed: {err}"),
        })?;
    Ok(sink.into_inner())
}

/// Imports a Standard MIDI File (`.mid`, Format 0 or Format 1) into a 960-PPQ [`CompiledMidiClip`]
/// (`ScoreClipMode::Notes`) and its canonical `IsorScore v1` `notes` DSL string.
pub fn import_smf_bytes_to_clip(
    bytes: &[u8],
    source_path: &Path,
    clip_id: ClipId,
    fallback_name: &str,
    place_at_tick: Tick,
    time_signature: TimeSignature,
    session_ppq: u32,
) -> Result<(CompiledMidiClip, String), SessionError> {
    let smf = Smf::parse(bytes).map_err(|err| SessionError::MediaDecode {
        path: source_path.to_path_buf(),
        reason: format!("MIDI SMF parse error: {err}"),
    })?;

    let src_ppq = match smf.header.timing {
        Timing::Metrical(ticks_per_beat) => u32::from(ticks_per_beat.as_int()).max(1),
        Timing::Timecode(..) => {
            return Err(SessionError::MediaDecode {
                path: source_path.to_path_buf(),
                reason: "SMPTE timecode MIDI files are not supported; metrical PPQ timing required"
                    .to_owned(),
            });
        }
    };

    let mut discovered_name: Option<String> = None;
    let mut raw_notes: Vec<(u64, u64, u8, u8)> = Vec::new(); // (start_tick, duration_ticks, key, velocity)
    let fallback_dur = u64::from(session_ppq / 4).max(1);

    for (track_idx, track) in smf.tracks.iter().enumerate() {
        let mut abs_src_tick: u64 = 0;
        let mut active: BTreeMap<(u8, u8), VecDeque<(u64, u8)>> = BTreeMap::new();

        for event in track {
            abs_src_tick = abs_src_tick.saturating_add(u64::from(event.delta.as_int()));
            let scaled_tick = scale_ticks_u64(abs_src_tick, src_ppq, session_ppq);

            match event.kind {
                TrackEventKind::Meta(MetaMessage::TrackName(name_bytes)) => {
                    if discovered_name.is_none() && (track_idx > 0 || smf.tracks.len() == 1) {
                        let owned = String::from_utf8_lossy(name_bytes).trim().to_owned();
                        if !owned.is_empty() {
                            discovered_name = Some(owned);
                        }
                    }
                }
                TrackEventKind::Midi { channel, message } => {
                    let ch = channel.as_int();
                    match message {
                        MidiMessage::NoteOn { key, vel } if vel.as_int() > 0 => {
                            let k = key.as_int();
                            let v = vel.as_int();
                            active
                                .entry((ch, k))
                                .or_default()
                                .push_back((scaled_tick, v));
                        }
                        MidiMessage::NoteOff { key, .. }
                        | MidiMessage::NoteOn { key, .. } => {
                            let k = key.as_int();
                            if let Some(queue) = active.get_mut(&(ch, k))
                                && let Some((start_tick, velocity)) = queue.pop_front()
                            {
                                let dur = scaled_tick.saturating_sub(start_tick).max(1);
                                raw_notes.push((start_tick, dur, k, velocity));
                            }
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }

        // Close any hanging notes cleanly at track end.
        let track_end_tick = scale_ticks_u64(abs_src_tick, src_ppq, session_ppq);
        for ((_, key), mut queue) in active {
            while let Some((start_tick, velocity)) = queue.pop_front() {
                let end_tick = track_end_tick.max(start_tick.saturating_add(fallback_dur));
                let dur = end_tick.saturating_sub(start_tick).max(1);
                raw_notes.push((start_tick, dur, key, velocity));
            }
        }
    }

    raw_notes.sort_by_key(|&(start, dur, key, vel)| (start, key, dur, vel));

    let ticks_per_bar = time_signature.ticks_per_bar(session_ppq).max(1);
    let bar_start_u64 = (place_at_tick.as_u64() / ticks_per_bar).saturating_add(1);
    let bar_start = u32::try_from(bar_start_u64).unwrap_or(u32::MAX);
    let in_bar_offset = place_at_tick.as_u64() % ticks_per_bar;

    let mut compiled_notes = Vec::with_capacity(raw_notes.len());
    let mut max_end_tick: u64 = 0;

    for (idx, (note_start, dur, key, velocity)) in raw_notes.into_iter().enumerate() {
        let pitch = Pitch::from_midi(key)?;
        let rel_start = in_bar_offset.saturating_add(note_start);
        let rel_end = rel_start.saturating_add(dur.max(1));
        if rel_end > max_end_tick {
            max_end_tick = rel_end;
        }
        let note = CompiledMidiNote::new_authored(
            NoteId::new((idx as u64).saturating_add(1)),
            pitch,
            Tick::new(rel_start),
            dur.max(1),
            velocity.clamp(1, 127),
        )?;
        compiled_notes.push(note);
    }

    let length_bars_u64 = if max_end_tick == 0 {
        1
    } else {
        max_end_tick.div_ceil(ticks_per_bar).max(1)
    };
    let length_bars = u32::try_from(length_bars_u64).unwrap_or(u32::MAX);

    let clip_name = discovered_name
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_name);

    let clip = CompiledMidiClip::new(
        clip_id,
        clip_name,
        bar_start,
        length_bars,
        None,
        ScoreClipMode::Notes,
        GridResolution::Sixteenth,
        None,
        session_ppq,
        HumanizeSpec::default(),
        compiled_notes,
    )?;

    let score_dsl = format_score(std::slice::from_ref(&clip), time_signature);
    Ok((clip, score_dsl))
}

/// Exports a [`SessionViewSnapshot`] to Standard MIDI File Format 1 (`Format::Parallel`, `Timing::Metrical`).
pub fn export_session_to_smf_format1(
    snapshot: &SessionViewSnapshot,
    bar_range: Option<ExportBarRange>,
) -> Result<Vec<u8>, SessionError> {
    if let Some(range) = bar_range {
        range.validate()?;
    }

    let session_ppq = snapshot.transport.ppq.max(8);
    let smf_ppq_u16 = u16::try_from(session_ppq)
        .unwrap_or(u15::max_value().as_int())
        .min(u15::max_value().as_int())
        .max(1);
    let smf_ppq = u32::from(smf_ppq_u16);

    let tempo_map = TempoMap::new(
        snapshot.transport.bpm,
        snapshot.transport.time_signature,
        session_ppq,
        48_000,
    )?;

    let tick_window = match bar_range {
        Some(range) => {
            let start_t = tempo_map
                .bar_beat_to_tick(BarBeat::new(range.start_bar, 1, 0))?
                .as_u64();
            let end_t = tempo_map
                .bar_beat_to_tick(BarBeat::new(range.end_bar_exclusive, 1, 0))?
                .as_u64();
            Some((start_t, end_t))
        }
        None => None,
    };

    // Own track name strings so `Smf<'_>` can borrow them safely until `write_std`.
    let conductor_name = snapshot.transport.title.as_bytes().to_vec();
    let midi_tracks: Vec<&Arc<isor_protocol::TrackSnapshot>> = snapshot
        .tracks
        .iter()
        .filter(|t| t.kind == TrackKind::Midi)
        .collect();
    let track_names: Vec<Vec<u8>> = midi_tracks
        .iter()
        .map(|t| t.name.as_bytes().to_vec())
        .collect();

    let mut smf = Smf::new(Header::new(
        Format::Parallel,
        Timing::Metrical(u15::new(smf_ppq_u16)),
    ));

    // Track 0: Conductor track with TempoMap meta events.
    let mut conductor: Vec<TrackEvent<'_>> = Vec::new();
    conductor.push(TrackEvent {
        delta: u28::new(0),
        kind: TrackEventKind::Meta(MetaMessage::TrackName(&conductor_name)),
    });

    let mut prev_conductor_tick: u64 = 0;
    for pt in tempo_map.points() {
        let pt_tick = pt.tick.as_u64();
        let rel_tick = match tick_window {
            Some((win_start, win_end)) => {
                if pt_tick >= win_end {
                    continue;
                }
                pt_tick.saturating_sub(win_start)
            }
            None => pt_tick,
        };
        let scaled = scale_ticks_u64(rel_tick, session_ppq, smf_ppq);
        let delta = scaled.saturating_sub(prev_conductor_tick);
        prev_conductor_tick = scaled;

        let us_per_beat = (60_000_000.0 / pt.bpm.max(1.0))
            .round()
            .clamp(1.0, f64::from(u24::max_value().as_int())) as u32;
        let denom_pow2 = pt.time_signature.denominator().max(1).trailing_zeros() as u8;

        conductor.push(TrackEvent {
            delta: clamp_u28(delta),
            kind: TrackEventKind::Meta(MetaMessage::Tempo(u24::new(us_per_beat))),
        });
        conductor.push(TrackEvent {
            delta: u28::new(0),
            kind: TrackEventKind::Meta(MetaMessage::TimeSignature(
                pt.time_signature.numerator(),
                denom_pow2,
                24,
                8,
            )),
        });
    }
    conductor.push(TrackEvent {
        delta: u28::new(0),
        kind: TrackEventKind::Meta(MetaMessage::EndOfTrack),
    });
    smf.tracks.push(conductor);

    // Tracks 1..N: One MIDI track per `TrackKind::Midi` track.
    let mut non_perc_ch: u8 = 0;
    for (idx, trk) in midi_tracks.iter().enumerate() {
        let ch_num = if trk.is_percussion() {
            9_u8
        } else {
            let assigned = non_perc_ch;
            non_perc_ch = (non_perc_ch + 1) % 16;
            if non_perc_ch == 9 {
                non_perc_ch = 10;
            }
            assigned
        };
        let ch4 = u4::new(ch_num & 0x0F);

        let mut abs_events: Vec<(u64, u8, u8, TrackEventKind<'_>)> = Vec::new();
        for clip in trk.clips.iter() {
            collect_clip_midi_events(
                clip,
                &tempo_map,
                snapshot.transport.time_signature,
                session_ppq,
                smf_ppq,
                tick_window,
                ch4,
                &mut abs_events,
            )?;
        }

        // Order by (abs_tick, order [NoteOff=0 before NoteOn=1], pitch).
        abs_events.sort_by_key(|&(tick, order, pitch, _)| (tick, order, pitch));

        let mut track_events: Vec<TrackEvent<'_>> = Vec::with_capacity(abs_events.len() + 2);
        track_events.push(TrackEvent {
            delta: u28::new(0),
            kind: TrackEventKind::Meta(MetaMessage::TrackName(&track_names[idx])),
        });

        let mut prev_tick: u64 = 0;
        for (abs_tick, _, _, kind) in abs_events {
            let delta = abs_tick.saturating_sub(prev_tick);
            prev_tick = abs_tick;
            track_events.push(TrackEvent {
                delta: clamp_u28(delta),
                kind,
            });
        }
        track_events.push(TrackEvent {
            delta: u28::new(0),
            kind: TrackEventKind::Meta(MetaMessage::EndOfTrack),
        });
        smf.tracks.push(track_events);
    }

    let mut out = Vec::new();
    smf.write_std(&mut out)
        .map_err(|err| SessionError::MediaEncode {
            reason: format!("MIDI SMF write failed: {err}"),
        })?;
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn collect_clip_midi_events<'a>(
    clip: &CompiledMidiClip,
    tempo_map: &TempoMap,
    time_signature: TimeSignature,
    session_ppq: u32,
    smf_ppq: u32,
    tick_window: Option<(u64, u64)>,
    channel: u4,
    out: &mut Vec<(u64, u8, u8, TrackEventKind<'a>)>,
) -> Result<(), SessionError> {
    if clip.notes.is_empty() || clip.length_bars == 0 {
        return Ok(());
    }
    let clip_ppq = clip.ppq.max(8);
    let ticks_per_bar_clip = time_signature.ticks_per_bar(clip_ppq);
    let clip_total_ticks = u64::from(clip.length_bars).saturating_mul(ticks_per_bar_clip);
    let clip_start_session_tick = tempo_map
        .bar_beat_to_tick(BarBeat::new(clip.bar_start, 1, 0))?
        .as_u64();

    let repeat_period_ticks = match clip.loop_bars {
        Some(lb) if lb >= 1 && lb < clip.length_bars => {
            let period = u64::from(lb).saturating_mul(ticks_per_bar_clip);
            let already_expanded = clip.notes.iter().any(|n| {
                n.authored_start_tick.as_u64() >= period || n.start_tick.as_u64() >= period
            });
            if already_expanded || period == 0 {
                None
            } else {
                Some(period)
            }
        }
        _ => None,
    };

    let mut emit_note = |rel_start_clip: u64, rel_end_clip: u64, key: u8, vel: u8| {
        let start_session = clip_start_session_tick
            .saturating_add(scale_ticks_u64(rel_start_clip, clip_ppq, session_ppq));
        let end_session = clip_start_session_tick
            .saturating_add(scale_ticks_u64(rel_end_clip, clip_ppq, session_ppq))
            .max(start_session.saturating_add(1));

        let (shifted_start, shifted_end) = match tick_window {
            Some((win_start, win_end)) => {
                if end_session <= win_start || start_session >= win_end {
                    return;
                }
                let s = start_session.max(win_start).saturating_sub(win_start);
                let e = end_session
                    .min(win_end)
                    .saturating_sub(win_start)
                    .max(s.saturating_add(1));
                (s, e)
            }
            None => (start_session, end_session),
        };

        let smf_start = scale_ticks_u64(shifted_start, session_ppq, smf_ppq);
        let smf_end = scale_ticks_u64(shifted_end, session_ppq, smf_ppq)
            .max(smf_start.saturating_add(1));
        let key7 = u7::new(key & 0x7F);
        let vel7 = u7::new(vel.clamp(1, 127) & 0x7F);

        out.push((
            smf_start,
            1, // NoteOn after NoteOff at identical tick
            key,
            TrackEventKind::Midi {
                channel,
                message: MidiMessage::NoteOn {
                    key: key7,
                    vel: vel7,
                },
            },
        ));
        out.push((
            smf_end,
            0, // NoteOff before NoteOn at identical tick
            key,
            TrackEventKind::Midi {
                channel,
                message: MidiMessage::NoteOff {
                    key: key7,
                    vel: u7::new(0),
                },
            },
        ));
    };

    if let Some(period) = repeat_period_ticks {
        let mut offset = 0_u64;
        while offset < clip_total_ticks {
            for note in clip.notes.iter() {
                let rel_start = offset.saturating_add(note.start_tick.as_u64());
                if rel_start >= clip_total_ticks {
                    continue;
                }
                let rel_end = rel_start
                    .saturating_add(note.duration_ticks.max(1))
                    .min(clip_total_ticks);
                emit_note(rel_start, rel_end, note.pitch.midi(), note.velocity);
            }
            offset = offset.saturating_add(period);
        }
    } else {
        for note in clip.notes.iter() {
            let rel_start = note.start_tick.as_u64();
            if rel_start >= clip_total_ticks {
                continue;
            }
            let rel_end = rel_start
                .saturating_add(note.duration_ticks.max(1))
                .min(clip_total_ticks);
            emit_note(rel_start, rel_end, note.pitch.midi(), note.velocity);
        }
    }

    Ok(())
}

/// Computes the sample-accurate `(start_sample, frame_count)` offline export window for `snapshot`.
pub fn compute_export_window(
    snapshot: &SessionViewSnapshot,
    sample_rate: u32,
    bar_range: Option<ExportBarRange>,
) -> Result<(u64, u64), SessionError> {
    if !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&sample_rate) {
        return Err(SessionError::Core(CoreError::InvalidSampleRate(sample_rate)));
    }
    let tempo_map = TempoMap::new(
        snapshot.transport.bpm,
        snapshot.transport.time_signature,
        snapshot.transport.ppq,
        sample_rate,
    )?;

    if let Some(range) = bar_range {
        range.validate()?;
        let start_sample = tempo_map
            .bar_beat_to_sample(BarBeat::new(range.start_bar, 1, 0))?
            .as_u64();
        let end_sample = tempo_map
            .bar_beat_to_sample(BarBeat::new(range.end_bar_exclusive, 1, 0))?
            .as_u64();
        let frames = end_sample.saturating_sub(start_sample).max(1);
        return Ok((start_sample, frames));
    }

    let mut max_end_bar: u64 = 0;
    let mut max_audio_end_sample: u64 = 0;

    for sec in snapshot.sections.iter() {
        max_end_bar = max_end_bar.max(sec.end_bar_exclusive());
    }
    if let Some(lr) = snapshot.transport.loop_range {
        max_end_bar = max_end_bar.max(u64::from(lr.end_bar));
    }
    for trk in snapshot.tracks.iter() {
        for clip in trk.clips.iter() {
            max_end_bar = max_end_bar.max(clip.end_bar_exclusive());
        }
        for aclip in trk.audio_clips.iter() {
            let start_s = tempo_map.tick_to_sample(aclip.start_tick).as_u64();
            let scaled_dur = scale_ticks_u64(aclip.duration_frames, aclip.sample_rate, sample_rate);
            let end_s = start_s.saturating_add(scaled_dur.max(1));
            if end_s > max_audio_end_sample {
                max_audio_end_sample = end_s;
            }
        }
    }

    let bar_end_sample = if max_end_bar >= 2 {
        let end_bar_u32 = u32::try_from(max_end_bar).unwrap_or(u32::MAX);
        tempo_map
            .bar_beat_to_sample(BarBeat::new(end_bar_u32, 1, 0))?
            .as_u64()
    } else if max_audio_end_sample > 0 {
        0
    } else {
        // Default 4-bar bounce for an empty session.
        tempo_map
            .bar_beat_to_sample(BarBeat::new(5, 1, 0))?
            .as_u64()
    };

    let total_frames = bar_end_sample.max(max_audio_end_sample).max(1);
    Ok((0, total_frames))
}

#[inline]
fn is_cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel.is_some_and(|flag| flag.load(Ordering::Acquire))
}

#[inline]
fn scale_ticks_u64(value: u64, from_unit: u32, to_unit: u32) -> u64 {
    if from_unit == to_unit || from_unit == 0 {
        value
    } else {
        let scaled = (u128::from(value) * u128::from(to_unit)) / u128::from(from_unit);
        u64::try_from(scaled).unwrap_or(u64::MAX)
    }
}

#[inline]
fn clamp_u28(delta: u64) -> u28 {
    let max_val = u64::from(u28::max_value().as_int());
    let clamped = delta.min(max_val) as u32;
    u28::new(clamped)
}
