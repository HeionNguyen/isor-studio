//! Stage 1 verification suite for Slice 05 (`audio-import-waveforms-export`):
//! - Hard real-time `TrackKind::Audio` clip playback, fades, offsets, FX/sidechain, and `set_sample_rate` under `assert_no_alloc`.
//! - Synchronized 4-track offline master & multitrack stems bounce (`max_abs_diff < 1e-6`) across planar buffers and 24-bit PCM / 32-bit Float WAV round-trips via `symphonia`.

#[cfg(debug_assertions)]
#[global_allocator]
static A: assert_no_alloc::AllocDisabler = assert_no_alloc::AllocDisabler;

use std::io::Cursor;
use std::sync::Arc;
use isor_core::{AssetId, ClipId, DEFAULT_PPQ, DeviceId, NoteId, Pitch, Tick, TrackId};
use isor_engine::{
    AudioEngine, GraphCompiler, GraphUpdate, MAX_BLOCK_FRAMES, OfflineBounce, db_to_linear_gain,
};
use isor_protocol::{
    AbSlot, AudioClipSnapshot, CompiledMidiClip, CompiledMidiNote, CoreFxKind, CoreInstrumentKind,
    CoreRackSpec, DecodedAudioBuffer, EngineBridge, GridResolution, HumanizeSpec,
    OfflineRenderBuffer, RackFxSpec, RackInstrumentSpec, ScoreClipMode, SessionViewSnapshot,
    SidechainRoute, StereoPeakRms, TrackKind, TrackSnapshot,
};
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;

fn valid_asset_id(hex_char: char) -> AssetId {
    let mut s = String::from("sha256-");
    for _ in 0..64 {
        s.push(hex_char);
    }
    AssetId::new(s).expect("valid asset id")
}

fn synth_stereo_buffer(sample_rate: u32, frames: usize, freq_l: f32, freq_r: f32, amp: f32) -> Arc<DecodedAudioBuffer> {
    let mut left = Vec::with_capacity(frames);
    let mut right = Vec::with_capacity(frames);
    let sr = sample_rate as f32;
    for i in 0..frames {
        let t = (i as f32) / sr;
        left.push((std::f32::consts::TAU * freq_l * t).sin() * amp);
        right.push((std::f32::consts::TAU * freq_r * t).sin() * amp);
    }
    Arc::new(DecodedAudioBuffer::new_stereo(sample_rate, left, right).expect("stereo buffer"))
}

fn build_audio_track_snapshot(sample_rate: u32) -> SessionViewSnapshot {
    let buf_a = synth_stereo_buffer(sample_rate, 8_000, 220.0, 330.0, 0.45);
    let buf_b = synth_stereo_buffer(sample_rate, 6_000, 440.0, 550.0, 0.30);

    let clip_a = AudioClipSnapshot::new(
        ClipId::new("clip_audio_a").expect("clip id"),
        "Pad Stem",
        valid_asset_id('a'),
        Tick::ZERO,
        4_000,
        500,
        sample_rate,
        -3.0,
        200,
        400,
    )
    .expect("valid clip a")
    .with_audio_buffer(buf_a);

    let clip_b = AudioClipSnapshot::new(
        ClipId::new("clip_audio_b").expect("clip id"),
        "Overlapping Texture",
        valid_asset_id('b'),
        Tick::new(u64::from(DEFAULT_PPQ) / 8),
        4_000,
        0,
        sample_rate,
        -6.0,
        100,
        150,
    )
    .expect("valid clip b")
    .with_audio_buffer(buf_b);

    let mut track = TrackSnapshot::new(
        TrackId::new("trk_audio").expect("track id"),
        "Audio Loop",
        TrackKind::Audio,
    )
    .expect("audio track");
    track.hpf_hz = Some(40.0);
    track.audio_clips = Arc::from([Arc::new(clip_a), Arc::new(clip_b)]);

    let mut snap = SessionViewSnapshot::default();
    snap.transport.bpm = 120.0;
    snap.transport.is_playing = true;
    snap.tracks = Arc::from([Arc::new(track)]);
    snap
}

#[test]
fn audio_clip_playback_fades_offsets_and_hot_swap_zero_alloc() {
    let sr = 48_000;
    let snap = build_audio_track_snapshot(sr);
    let mut bounce =
        OfflineBounce::from_snapshots(&snap, None, AbSlot::OriginalA, sr).expect("compile bounce");
    let telemetry = bounce.telemetry_reader();

    // Pre-compile a second graph off-RT so we can verify 0-alloc / 0-Arc-drop hot-swap on RT thread.
    let updated_graph = GraphCompiler::compile(&snap, sr).expect("compile swap graph");
    let mut interleaved = vec![0.0_f32; (MAX_BLOCK_FRAMES + 512) * 2];
    let mut meters = [StereoPeakRms::SILENCE; 4];

    let (playhead, master_meter, all_finite, swapped_retired) = assert_no_alloc::assert_no_alloc(|| {
        bounce.process_interleaved(&mut interleaved, 2);
        let _ = bounce.push_graph_update(GraphUpdate {
            slot_a: updated_graph,
            slot_b: None,
            active_slot: AbSlot::OriginalA,
        });
        bounce.process_interleaved(&mut interleaved[..1024 * 2], 2);
        telemetry.read_track_meters(&mut meters);
        let finite = interleaved.iter().all(|s| s.is_finite());
        (
            telemetry.playhead_samples(),
            telemetry.master_meter(),
            finite,
            bounce.pending_retired_graphs(),
        )
    });

    assert!(all_finite, "audio clip samples must all be finite");
    assert_eq!(playhead, (MAX_BLOCK_FRAMES + 512 + 1024) as u64);
    assert!(
        master_meter.peak_l > 0.05 && master_meter.peak_r > 0.05,
        "expected audible stereo audio clip playback, got {master_meter:?}"
    );
    assert!(
        meters[0].peak_l > 0.05 && meters[0].peak_r > 0.05,
        "expected non-zero track[0] meter, got {:?}",
        meters[0]
    );
    assert_eq!(
        swapped_retired, 1,
        "retired graph holding Arc<[f32]> buffers must queue to GC instead of dropping on RT thread"
    );
    assert_eq!(bounce.drain_retired_graphs(), 1);
}

#[test]
fn audio_clip_exact_fade_envelope_and_set_sample_rate_zero_alloc() {
    let sr = 48_000;
    let dc = Arc::new(
        DecodedAudioBuffer::new_stereo(sr, vec![0.5_f32; 2_000], vec![-0.5_f32; 2_000])
            .expect("dc buffer"),
    );

    let clip = AudioClipSnapshot::new(
        ClipId::new("clip_fade").expect("clip id"),
        "Fade Check",
        valid_asset_id('c'),
        Tick::ZERO,
        1_000,
        100,
        sr,
        0.0,
        100,
        200,
    )
    .expect("valid clip")
    .with_audio_buffer(dc);

    let mut track = TrackSnapshot::new(
        TrackId::new("trk_dc").expect("track id"),
        "DC Track",
        TrackKind::Audio,
    )
    .expect("track");
    // Bypass default loop FX chain so DC fade envelope levels can be asserted sample-for-sample.
    track.rack = Some(Arc::new(
        CoreRackSpec::new(
            RackInstrumentSpec::core(CoreInstrumentKind::Loop),
            vec![],
            vec![],
        )
        .expect("empty fx rack"),
    ));
    track.audio_clips = Arc::from([Arc::new(clip)]);

    let mut snap = SessionViewSnapshot::default();
    snap.transport.is_playing = true;
    snap.tracks = Arc::from([Arc::new(track)]);

    let mut graph = GraphCompiler::compile(&snap, sr).expect("compile graph");

    let (first_l, mid_l, last_l, resampled_mid_l) = assert_no_alloc::assert_no_alloc(|| {
        graph.render_subblock(0, 1_000, true);
        let first_l = graph.arena.mix_left[0];
        let mid_l = graph.arena.mix_left[500];
        let last_l = graph.arena.mix_left[999];

        // Rescale sample rate on the RT thread with zero allocations.
        graph.set_sample_rate(96_000);
        graph.render_subblock(0, 2_000, true);
        let resampled_mid_l = graph.arena.mix_left[1_000];
        (first_l, mid_l, last_l, resampled_mid_l)
    });

    // At pan=0.0, constant-power pan factor is FRAC_1_SQRT_2 (~0.70710677).
    let expected_mid = 0.5 * std::f32::consts::FRAC_1_SQRT_2;
    assert!(
        first_l.abs() < 1e-6,
        "fade-in frame 0 must start at 0.0, got {first_l}"
    );
    assert!(
        (mid_l - expected_mid).abs() < 1e-5,
        "steady-state frame 500 expected {expected_mid}, got {mid_l}"
    );
    assert!(
        last_l.abs() < 1e-6,
        "fade-out final frame must reach 0.0, got {last_l}"
    );
    assert!(
        (resampled_mid_l - expected_mid).abs() < 1e-5,
        "resampled steady-state frame expected {expected_mid}, got {resampled_mid_l}"
    );
}

fn build_four_track_sidechain_project(sample_rate: u32, master_gain_db: f32) -> SessionViewSnapshot {
    let ppq = u64::from(DEFAULT_PPQ);

    // Track 1: Percussion MIDI (IsorDrum)
    let drums_id = TrackId::new("trk_drums").expect("id");
    let drum_notes = vec![
        CompiledMidiNote::new_authored(NoteId::new(1), Pitch::from_midi(36).expect("p"), Tick::new(0), ppq / 2, 118).expect("n"),
        CompiledMidiNote::new_authored(NoteId::new(2), Pitch::from_midi(38).expect("p"), Tick::new(ppq), ppq / 2, 108).expect("n"),
        CompiledMidiNote::new_authored(NoteId::new(3), Pitch::from_midi(36).expect("p"), Tick::new(ppq * 2), ppq / 2, 120).expect("n"),
        CompiledMidiNote::new_authored(NoteId::new(4), Pitch::from_midi(42).expect("p"), Tick::new(ppq * 3), ppq / 2, 95).expect("n"),
    ];
    let drum_clip = CompiledMidiClip::new(
        ClipId::new("clip_drums").expect("id"),
        "Drums",
        1,
        2,
        None,
        ScoreClipMode::Notes,
        GridResolution::Sixteenth,
        None,
        DEFAULT_PPQ,
        HumanizeSpec::default(),
        drum_notes,
    )
    .expect("clip");
    let mut drums = TrackSnapshot::new(drums_id.clone(), "BoomBap Kit", TrackKind::Midi).expect("track");
    drums.register_hint = Some(Arc::from("percussion"));
    drums.gain_db = -6.0;
    drums.clips = Arc::from([Arc::new(drum_clip)]);
    drums.rack = Some(Arc::new(
        CoreRackSpec::new(RackInstrumentSpec::core(CoreInstrumentKind::Drum), vec![], vec![]).expect("rack"),
    ));

    // Track 2: Bass MIDI (IsorPoly) with active sidechain ducking from Drums
    let bass_id = TrackId::new("trk_bass").expect("id");
    let bass_notes = vec![
        CompiledMidiNote::new_authored(NoteId::new(1), Pitch::from_midi(41).expect("p"), Tick::new(0), ppq * 2, 105).expect("n"),
        CompiledMidiNote::new_authored(NoteId::new(2), Pitch::from_midi(43).expect("p"), Tick::new(ppq * 2), ppq * 2, 100).expect("n"),
    ];
    let bass_clip = CompiledMidiClip::new(
        ClipId::new("clip_bass").expect("id"),
        "Sub Bass",
        1,
        2,
        None,
        ScoreClipMode::Notes,
        GridResolution::Sixteenth,
        None,
        DEFAULT_PPQ,
        HumanizeSpec::default(),
        bass_notes,
    )
    .expect("clip");
    let mut bass = TrackSnapshot::new(bass_id, "Warm Bass", TrackKind::Midi).expect("track");
    bass.gain_db = -9.0;
    bass.pan = -0.15;
    bass.sidechain = Some(SidechainRoute::new(drums_id.clone(), -12.0, 120.0).expect("sc"));
    bass.clips = Arc::from([Arc::new(bass_clip)]);
    bass.rack = Some(Arc::new(
        CoreRackSpec::new(
            RackInstrumentSpec::core(CoreInstrumentKind::Poly),
            vec![
                RackFxSpec::core(DeviceId::new("fx_sc").expect("id"), CoreFxKind::SidechainComp, true)
                    .expect("fx"),
            ],
            vec![],
        )
        .expect("rack"),
    ));

    // Track 3: Keys MIDI (IsorKeys) with Reverb + Delay
    let keys_id = TrackId::new("trk_keys").expect("id");
    let keys_notes = vec![
        CompiledMidiNote::new_authored(NoteId::new(1), Pitch::from_midi(60).expect("p"), Tick::new(0), ppq * 3, 92).expect("n"),
        CompiledMidiNote::new_authored(NoteId::new(2), Pitch::from_midi(64).expect("p"), Tick::new(0), ppq * 3, 88).expect("n"),
        CompiledMidiNote::new_authored(NoteId::new(3), Pitch::from_midi(67).expect("p"), Tick::new(0), ppq * 3, 86).expect("n"),
    ];
    let keys_clip = CompiledMidiClip::new(
        ClipId::new("clip_keys").expect("id"),
        "Rhodes Chord",
        1,
        2,
        None,
        ScoreClipMode::Notes,
        GridResolution::Sixteenth,
        None,
        DEFAULT_PPQ,
        HumanizeSpec::default(),
        keys_notes,
    )
    .expect("clip");
    let mut keys = TrackSnapshot::new(keys_id, "Lo-Fi Keys", TrackKind::Midi).expect("track");
    keys.gain_db = -10.0;
    keys.pan = 0.25;
    keys.clips = Arc::from([Arc::new(keys_clip)]);
    keys.rack = Some(Arc::new(
        CoreRackSpec::new(
            RackInstrumentSpec::core(CoreInstrumentKind::Keys),
            vec![
                RackFxSpec::core(DeviceId::new("fx_rev").expect("id"), CoreFxKind::LushReverb, true)
                    .expect("fx"),
            ],
            vec![],
        )
        .expect("rack"),
    ));

    // Track 4: Audio Clip track with fade-in/fade-out and strip sidechain from Drums
    let audio_id = TrackId::new("trk_audio").expect("id");
    let audio_frames = sample_rate as usize; // 1.0 second stereo stem
    let audio_buf = synth_stereo_buffer(sample_rate, audio_frames, 329.63, 493.88, 0.25);
    let audio_clip = AudioClipSnapshot::new(
        ClipId::new("clip_vocal_pad").expect("id"),
        "Tape Pad",
        valid_asset_id('9'),
        Tick::ZERO,
        audio_frames as u64,
        0,
        sample_rate,
        -6.0,
        480,
        960,
    )
    .expect("audio clip")
    .with_audio_buffer(audio_buf);
    let mut audio_track = TrackSnapshot::new(audio_id, "Tape Pad", TrackKind::Audio).expect("track");
    audio_track.gain_db = -6.0;
    audio_track.pan = -0.2;
    audio_track.hpf_hz = Some(80.0);
    audio_track.sidechain = Some(SidechainRoute::new(drums_id, -9.0, 110.0).expect("sc"));
    audio_track.audio_clips = Arc::from([Arc::new(audio_clip)]);

    let mut snap = SessionViewSnapshot::default();
    snap.transport.bpm = 120.0;
    snap.transport.is_playing = true;
    snap.master.gain_db = master_gain_db;
    snap.master.limiter_ceiling_dbtp = -0.3;
    snap.tracks = Arc::from([
        Arc::new(drums),
        Arc::new(bass),
        Arc::new(keys),
        Arc::new(audio_track),
    ]);
    snap
}

fn encode_wav_pcm24(buf: &OfflineRenderBuffer) -> Vec<u8> {
    let frames = buf.frame_len();
    let channels: u16 = 2;
    let bits_per_sample: u16 = 24;
    let block_align: u16 = channels * (bits_per_sample / 8);
    let byte_rate: u32 = buf.sample_rate * u32::from(block_align);
    let data_bytes: u32 = (frames * usize::from(block_align)) as u32;
    let riff_size: u32 = 36 + data_bytes;

    let mut out = Vec::with_capacity((44 + data_bytes) as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16_u32.to_le_bytes());
    out.extend_from_slice(&1_u16.to_le_bytes()); // WAVE_FORMAT_PCM
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&buf.sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits_per_sample.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());

    let scale = 8_388_607.0_f64;
    for i in 0..frames {
        for sample in [buf.left[i], buf.right[i]] {
            let clamped = f64::from(sample).clamp(-1.0, 1.0);
            let q = (clamped * scale).round() as i32;
            let clamped_i24 = q.clamp(-8_388_608, 8_388_607);
            let bytes = clamped_i24.to_le_bytes();
            out.extend_from_slice(&bytes[0..3]);
        }
    }
    out
}

fn encode_wav_float32(buf: &OfflineRenderBuffer) -> Vec<u8> {
    let frames = buf.frame_len();
    let channels: u16 = 2;
    let bits_per_sample: u16 = 32;
    let block_align: u16 = channels * (bits_per_sample / 8);
    let byte_rate: u32 = buf.sample_rate * u32::from(block_align);
    let data_bytes: u32 = (frames * usize::from(block_align)) as u32;
    let riff_size: u32 = 36 + data_bytes;

    let mut out = Vec::with_capacity((44 + data_bytes) as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16_u32.to_le_bytes());
    out.extend_from_slice(&3_u16.to_le_bytes()); // WAVE_FORMAT_IEEE_FLOAT
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&buf.sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits_per_sample.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());

    for i in 0..frames {
        out.extend_from_slice(&buf.left[i].to_le_bytes());
        out.extend_from_slice(&buf.right[i].to_le_bytes());
    }
    out
}

fn decode_wav_symphonia(bytes: Vec<u8>) -> OfflineRenderBuffer {
    let mss = MediaSourceStream::new(Box::new(Cursor::new(bytes)), Default::default());
    let mut hint = Hint::new();
    hint.with_extension("wav");

    let mut format = symphonia::default::get_probe()
        .probe(&hint, mss, FormatOptions::default(), MetadataOptions::default())
        .expect("probe wav");
    let track = format.default_track(TrackType::Audio).expect("audio track");
    let track_id = track.id;
    let params = track
        .codec_params
        .as_ref()
        .and_then(|p| p.audio())
        .expect("audio codec params")
        .clone();
    let sample_rate = params.sample_rate.expect("sample rate");
    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(&params, &AudioDecoderOptions::default())
        .expect("decoder");

    let mut left = Vec::new();
    let mut right = Vec::new();
    let mut scratch: Vec<Vec<f32>> = Vec::new();

    loop {
        let packet = match format.next_packet() {
            Ok(Some(pkt)) => pkt,
            Ok(None) => break,
            Err(SymphoniaError::IoError(err)) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
                break;
            }
            Err(err) => panic!("unexpected wav packet error: {err}"),
        };
        if packet.track_id != track_id {
            continue;
        }
        let decoded = decoder.decode(&packet).expect("decode packet");
        decoded.copy_to_vecs_planar(&mut scratch);
        left.extend_from_slice(&scratch[0]);
        right.extend_from_slice(&scratch[1]);
    }

    OfflineRenderBuffer {
        sample_rate,
        left,
        right,
    }
}

fn max_abs_diff_stems_vs_master(
    stems: &[OfflineRenderBuffer],
    master: &OfflineRenderBuffer,
) -> f32 {
    let frames = master.frame_len();
    for stem in stems {
        assert_eq!(stem.frame_len(), frames);
    }
    let mut max_diff = 0.0_f32;
    for i in 0..frames {
        let mut sum_l = 0.0_f32;
        let mut sum_r = 0.0_f32;
        for stem in stems {
            sum_l += stem.left[i];
            sum_r += stem.right[i];
        }
        max_diff = max_diff.max((sum_l - master.left[i]).abs());
        max_diff = max_diff.max((sum_r - master.right[i]).abs());
    }
    max_diff
}

#[test]
fn four_track_stems_sum_matches_master_within_1e_6_planar_and_wav_roundtrip() {
    let sr = 48_000;
    let total_frames = 48_000_u64; // 1.0 second = 2 beats at 120 BPM
    let snap = build_four_track_sidechain_project(sr, -3.0);

    let engine = AudioEngine::start_headless(sr).expect("start headless engine");
    let master = engine
        .render_offline_master(&snap, sr, 0, total_frames, &mut |_, _| true)
        .expect("render master");
    let stems = engine
        .render_offline_stems(&snap, sr, 0, total_frames, true, &mut |_, _| true)
        .expect("render stems");

    assert_eq!(stems.len(), 4);
    assert_eq!(stems[0].0.as_str(), "trk_drums");
    assert_eq!(stems[1].0.as_str(), "trk_bass");
    assert_eq!(stems[2].0.as_str(), "trk_keys");
    assert_eq!(stems[3].0.as_str(), "trk_audio");

    // Verify all 4 stems actually produced non-trivial stereo energy.
    for (track_id, stem) in &stems {
        let peak = stem
            .left
            .iter()
            .chain(stem.right.iter())
            .fold(0.0_f32, |acc, s| acc.max(s.abs()));
        assert!(
            peak > 0.01,
            "stem '{track_id}' must carry audible signal, got peak {peak}"
        );
    }

    let raw_stems: Vec<OfflineRenderBuffer> = stems.iter().map(|(_, b)| b.clone()).collect();
    let planar_diff = max_abs_diff_stems_vs_master(&raw_stems, &master);
    assert!(
        planar_diff < 1e-6,
        "planar 4-track stem sum vs master diff must be < 1e-6, got {planar_diff}"
    );

    // 32-bit IEEE Float WAV round-trip via symphonia
    let master_f32 = decode_wav_symphonia(encode_wav_float32(&master));
    let stems_f32: Vec<OfflineRenderBuffer> = raw_stems
        .iter()
        .map(|s| decode_wav_symphonia(encode_wav_float32(s)))
        .collect();
    let diff_f32 = max_abs_diff_stems_vs_master(&stems_f32, &master_f32);
    assert!(
        diff_f32 < 1e-6,
        "32-bit Float WAV 4-track stem sum vs master diff must be < 1e-6, got {diff_f32}"
    );

    // 24-bit PCM WAV round-trip via symphonia
    let master_pcm24 = decode_wav_symphonia(encode_wav_pcm24(&master));
    let stems_pcm24: Vec<OfflineRenderBuffer> = raw_stems
        .iter()
        .map(|s| decode_wav_symphonia(encode_wav_pcm24(s)))
        .collect();
    let diff_pcm24 = max_abs_diff_stems_vs_master(&stems_pcm24, &master_pcm24);
    assert!(
        diff_pcm24 < 1e-6,
        "24-bit PCM WAV 4-track stem sum vs master diff must be < 1e-6, got {diff_pcm24}"
    );
}

#[test]
fn stems_without_master_bus_and_cancellation_behave_cleanly() {
    let sr = 48_000;
    let total_frames = 12_000_u64;
    let snap = build_four_track_sidechain_project(sr, -6.0);

    let master = OfflineBounce::render_master_planar(&snap, sr, 0, total_frames, &mut |_, _| true)
        .expect("render master");
    let pre_master_stems =
        OfflineBounce::render_stems_planar(&snap, sr, 0, total_frames, false, &mut |_, _| true)
            .expect("render pre-master stems");

    let master_gain = db_to_linear_gain(-6.0);
    let mut max_diff = 0.0_f32;
    for i in 0..master.frame_len() {
        let mut sum_l = 0.0_f32;
        let mut sum_r = 0.0_f32;
        for (_, stem) in &pre_master_stems {
            sum_l += stem.left[i];
            sum_r += stem.right[i];
        }
        max_diff = max_diff.max((sum_l * master_gain - master.left[i]).abs());
        max_diff = max_diff.max((sum_r * master_gain - master.right[i]).abs());
    }
    assert!(
        max_diff < 1e-6,
        "pre-master stems scaled by master gain must match master < 1e-6, got {max_diff}"
    );

    // Cooperative cancellation mid-bounce
    let mut calls = 0usize;
    let cancelled = OfflineBounce::render_master_planar(&snap, sr, 0, total_frames, &mut |done, _| {
        calls += 1;
        done < 2_048
    });
    assert!(cancelled.is_err(), "returning false from on_progress must abort render");
    assert!(calls >= 2);
}
