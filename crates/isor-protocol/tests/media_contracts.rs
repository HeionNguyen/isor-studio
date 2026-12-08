use std::path::{Path, PathBuf};
use std::sync::Arc;

use isor_core::{
    AssetId, ClipId, DEFAULT_PPQ, DEFAULT_SAMPLE_RATE, RevisionId, SamplePos, TempoMap, Tick,
    TimeSignature, TrackId,
};
use isor_protocol::{
    AbSlot, AssetManifestTomlDto, AudioAssetTomlDto, AudioClipSnapshot, AudioClipTomlDto,
    BackendEvent, CANONICAL_MIPMAP_FACTORS, ChordTrackTomlDto, DecodedAudioBuffer, EngineBridge,
    ExportBarRange, ExportFormat, ExportJob, FormatError, ImportJob, ImportMediaKind, JobId,
    JobKind, JobProgress, JobStage, JobStatus, KeySignatureTomlDto, LiveMidiMessage,
    LiveMidiSource, MockStudioBackend, MockTelemetry, OfflineRenderBuffer, ProjectCommand,
    ProtocolError, RealtimeTelemetryReader, ScoreClipMode, SessionTomlDto, SessionViewSnapshot,
    StudioBackendHandle, TrackKind, TrackSnapshot, TrackTomlDto, TransportMeta, WavBitDepth,
    WaveformMipmap, WaveformMipmapLevel, WaveformPeakBucket, format_stem_filename,
    validate_sha256_asset_id,
};

const VALID_HEX_A: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const VALID_HEX_B: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

fn valid_asset_id(hex: &str) -> AssetId {
    AssetId::new(format!("sha256-{hex}")).expect("valid sha256 asset id")
}

#[test]
fn serde_try_from_guards_reject_malformed_media_dtos() -> Result<(), Box<dyn std::error::Error>> {
    // 1. JobId basics & Display
    assert_eq!(JobId::FIRST.as_u64(), 1);
    assert_eq!(JobId::FIRST.next(), JobId::new(2));
    assert_eq!(JobId::new(7).to_string(), "job-7");

    // 2. SHA-256 asset ID validation
    let good_id = valid_asset_id(VALID_HEX_A);
    assert_eq!(validate_sha256_asset_id(&good_id)?, VALID_HEX_A);
    for bad in [
        "md5-0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        "sha256-0123456789ABCDEF0123456789abcdef0123456789abcdef0123456789abcdef",
        "sha256-0123456789abcdef",
        "sha256-zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz",
    ] {
        let id = AssetId::new(bad)?;
        assert!(matches!(
            validate_sha256_asset_id(&id),
            Err(FormatError::InvalidAudioAssetHash(_))
        ));
    }

    // 3. WaveformPeakBucket serde guards
    assert!(toml::from_str::<WaveformPeakBucket>("min = 0.5\nmax = -0.5\nrms = 0.2").is_err());
    assert!(toml::from_str::<WaveformPeakBucket>("min = nan\nmax = 0.5\nrms = 0.2").is_err());
    assert!(toml::from_str::<WaveformPeakBucket>("min = -1.2\nmax = 0.5\nrms = 0.2").is_err());
    assert!(toml::from_str::<WaveformPeakBucket>("min = -0.5\nmax = 0.5\nrms = 1.1").is_err());
    assert!(toml::from_str::<WaveformPeakBucket>("min = -0.5\nmax = 0.5\nrms = -0.1").is_err());

    // 4. WaveformMipmapLevel & WaveformMipmap serde guards
    let bad_level_zero = "frames_per_bucket = 0\n[[left]]\nmin = 0.0\nmax = 0.0\nrms = 0.0\n[[right]]\nmin = 0.0\nmax = 0.0\nrms = 0.0\n";
    assert!(toml::from_str::<WaveformMipmapLevel>(bad_level_zero).is_err());

    let bad_level_mismatch = "frames_per_bucket = 64\n[[left]]\nmin = 0.0\nmax = 0.0\nrms = 0.0\n[[left]]\nmin = 0.0\nmax = 0.0\nrms = 0.0\n[[right]]\nmin = 0.0\nmax = 0.0\nrms = 0.0\n";
    assert!(toml::from_str::<WaveformMipmapLevel>(bad_level_mismatch).is_err());

    let unsorted_mipmap = format!(
        r#"
asset_id = "sha256-{VALID_HEX_A}"
sample_rate = 48000
channels = 2
total_frames = 512

[[levels]]
frames_per_bucket = 256
left = [{{ min = -0.1, max = 0.1, rms = 0.05 }}]
right = [{{ min = -0.1, max = 0.1, rms = 0.05 }}]

[[levels]]
frames_per_bucket = 64
left = [{{ min = -0.1, max = 0.1, rms = 0.05 }}]
right = [{{ min = -0.1, max = 0.1, rms = 0.05 }}]
"#
    );
    assert!(toml::from_str::<WaveformMipmap>(&unsorted_mipmap).is_err());

    let zero_frames_with_levels = format!(
        r#"
asset_id = "sha256-{VALID_HEX_A}"
sample_rate = 48000
channels = 1
total_frames = 0

[[levels]]
frames_per_bucket = 64
left = [{{ min = 0.0, max = 0.0, rms = 0.0 }}]
right = [{{ min = 0.0, max = 0.0, rms = 0.0 }}]
"#
    );
    assert!(toml::from_str::<WaveformMipmap>(&zero_frames_with_levels).is_err());

    // 5. ImportMediaKind case-insensitive detection & ImportJob serde guards
    assert_eq!(
        ImportMediaKind::detect_from_path(Path::new("/tmp/Loop.WAV"))?,
        ImportMediaKind::AudioWav
    );
    assert_eq!(
        ImportMediaKind::detect_from_path(Path::new("/tmp/stem.FlAc"))?,
        ImportMediaKind::AudioFlac
    );
    assert_eq!(
        ImportMediaKind::detect_from_path(Path::new("/tmp/ref.MP3"))?,
        ImportMediaKind::AudioMp3
    );
    assert_eq!(
        ImportMediaKind::detect_from_path(Path::new("/tmp/chords.MiD"))?,
        ImportMediaKind::MidiSmf
    );
    assert_eq!(
        ImportMediaKind::detect_from_path(Path::new("/tmp/lead.MIDI"))?,
        ImportMediaKind::MidiSmf
    );
    assert!(matches!(
        ImportMediaKind::detect_from_path(Path::new("/tmp/bad.ogg")),
        Err(FormatError::UnsupportedMediaExtension(_))
    ));
    assert!(matches!(
        ImportMediaKind::detect_from_path(Path::new("/tmp/no_ext")),
        Err(FormatError::UnsupportedMediaExtension(_))
    ));

    assert!(toml::from_str::<ImportJob>("job_id = 0\nsource_path = \"/tmp/a.wav\"").is_err());
    assert!(toml::from_str::<ImportJob>("job_id = 1\nsource_path = \"/tmp/a.txt\"").is_err());
    assert!(toml::from_str::<ImportJob>("job_id = 1\nsource_path = \"\"").is_err());

    // 6. ExportBarRange & ExportJob serde guards
    assert!(toml::from_str::<ExportBarRange>("start_bar = 0\nend_bar_exclusive = 4").is_err());
    assert!(toml::from_str::<ExportBarRange>("start_bar = 4\nend_bar_exclusive = 4").is_err());
    assert!(toml::from_str::<ExportBarRange>("start_bar = 5\nend_bar_exclusive = 2").is_err());

    let bad_export_job_zero = r#"
job_id = 0
output_path = "/tmp/out.wav"
sample_rate = 48000
format = "master_flac24"
"#;
    assert!(toml::from_str::<ExportJob>(bad_export_job_zero).is_err());

    let bad_export_sr = r#"
job_id = 1
output_path = "/tmp/out.wav"
sample_rate = 100
format = "master_flac24"
"#;
    assert!(toml::from_str::<ExportJob>(bad_export_sr).is_err());

    // 7. JobProgress serde guards
    let bad_progress_frac = r#"
job_id = 1
kind = "export"
status = "running"
stage = "rendering_audio"
completed_units = 50
total_units = 100
fraction = 1.25
message = "Rendering"
"#;
    assert!(toml::from_str::<JobProgress>(bad_progress_frac).is_err());

    let bad_progress_units = r#"
job_id = 1
kind = "export"
status = "running"
stage = "rendering_audio"
completed_units = 101
total_units = 100
fraction = 0.5
message = "Rendering"
"#;
    assert!(toml::from_str::<JobProgress>(bad_progress_units).is_err());

    let bad_progress_completed = r#"
job_id = 1
kind = "export"
status = "completed"
stage = "completed"
completed_units = 50
total_units = 100
fraction = 0.5
message = "Done"
"#;
    assert!(toml::from_str::<JobProgress>(bad_progress_completed).is_err());

    let bad_progress_job0 = r#"
job_id = 0
kind = "import"
status = "running"
stage = "decoding"
completed_units = 1
total_units = 10
fraction = 0.1
message = "Decoding"
"#;
    assert!(toml::from_str::<JobProgress>(bad_progress_job0).is_err());

    // 8. NonAudioTrackClips rejection on MIDI and Bus tracks (TrackSnapshot & TrackTomlDto)
    let valid_clip = AudioClipSnapshot::new(
        ClipId::new("clip_vox")?,
        "Vocal Hook",
        good_id.clone(),
        Tick::ZERO,
        48_000,
        0,
        DEFAULT_SAMPLE_RATE,
        0.0,
        240,
        480,
    )?;
    let mut midi_track = TrackSnapshot::new(TrackId::new("trk_keys")?, "Keys", TrackKind::Midi)?;
    midi_track.audio_clips = Arc::from([Arc::new(valid_clip.clone())]);
    assert!(matches!(
        midi_track.validate(),
        Err(FormatError::NonAudioTrackClips {
            kind: TrackKind::Midi,
            ..
        })
    ));

    let mut bus_track = TrackSnapshot::new(TrackId::new("trk_bus")?, "Drum Bus", TrackKind::Bus)?;
    bus_track.audio_clips = Arc::from([Arc::new(valid_clip.clone())]);
    assert!(matches!(
        bus_track.validate(),
        Err(FormatError::NonAudioTrackClips {
            kind: TrackKind::Bus,
            ..
        })
    ));

    let clip_dto = AudioClipTomlDto::from_snapshot(&valid_clip)?;
    let midi_toml_err = TrackTomlDto::new(
        TrackId::new("trk_keys")?,
        "Keys",
        TrackKind::Midi,
        None,
        Some("scores/trk_keys.score".to_owned()),
        None,
    )?
    .with_audio_clips(vec![clip_dto.clone()]);
    assert!(matches!(
        midi_toml_err,
        Err(FormatError::NonAudioTrackClips {
            kind: TrackKind::Midi,
            ..
        })
    ));

    // Invalid fade sum & bad AudioAssetTomlDto paths/hashes
    assert!(
        AudioClipSnapshot::new(
            ClipId::new("clip_bad_fade")?,
            "Bad Fade",
            good_id.clone(),
            Tick::ZERO,
            100,
            0,
            DEFAULT_SAMPLE_RATE,
            0.0,
            60,
            50,
        )
        .is_err()
    );
    assert!(
        AudioAssetTomlDto::new(
            good_id.clone(),
            VALID_HEX_B, // mismatched hex
            "loop.wav",
            format!("assets/sha256-{VALID_HEX_A}.wav"),
            DEFAULT_SAMPLE_RATE,
            2,
            48_000,
            Some(92.0),
        )
        .is_err()
    );
    assert!(
        AudioAssetTomlDto::new(
            good_id,
            VALID_HEX_A,
            "loop.wav",
            "scores/not_in_assets.wav",
            DEFAULT_SAMPLE_RATE,
            2,
            48_000,
            None,
        )
        .is_err()
    );

    Ok(())
}

#[test]
fn waveform_mipmap_pyramid_selection_envelopes_and_clip_timing()
-> Result<(), Box<dyn std::error::Error>> {
    let asset_id = valid_asset_id(VALID_HEX_A);
    let total_frames = 16_384_usize;
    let mut left = vec![0.0_f32; total_frames];
    let mut right = vec![0.0_f32; total_frames];

    // Region A [0..4096): constant +0.5 on L, -0.25 on R
    for i in 0..4096 {
        left[i] = 0.5;
        right[i] = -0.25;
    }
    // Inject non-finite & over-range samples to verify sanitization/clamping
    left[10] = f32::NAN;
    left[11] = 2.5;
    right[12] = -3.0;

    // Region B [4096..8192): alternating +0.8 / -0.8 on L (RMS = 0.8), silence on R
    for i in 4096..8192 {
        left[i] = if i % 2 == 0 { 0.8 } else { -0.8 };
        right[i] = 0.0;
    }

    let mipmap = WaveformMipmap::from_planar_f32(
        asset_id.clone(),
        DEFAULT_SAMPLE_RATE,
        &left,
        Some(&right),
    )?;
    assert_eq!(mipmap.channels, 2);
    assert_eq!(mipmap.total_frames, total_frames as u64);
    assert_eq!(mipmap.levels.len(), 4);
    let factors: Vec<u32> = mipmap.levels.iter().map(|l| l.frames_per_bucket).collect();
    assert_eq!(factors, CANONICAL_MIPMAP_FACTORS.to_vec());
    assert_eq!(mipmap.levels[0].bucket_count(), total_frames / 64);
    assert_eq!(mipmap.levels[1].bucket_count(), total_frames / 256);
    assert_eq!(mipmap.levels[2].bucket_count(), total_frames / 1024);
    assert_eq!(mipmap.levels[3].bucket_count(), total_frames / 4096);

    // Zoom selection across all 5 canonical factors
    assert_eq!(
        mipmap.select_level(16.0).map(|l| l.frames_per_bucket),
        Some(64)
    );
    assert_eq!(
        mipmap.select_level(64.0).map(|l| l.frames_per_bucket),
        Some(64)
    );
    assert_eq!(
        mipmap.select_level(300.0).map(|l| l.frames_per_bucket),
        Some(256)
    );
    assert_eq!(
        mipmap.select_level(1200.0).map(|l| l.frames_per_bucket),
        Some(1024)
    );
    assert_eq!(
        mipmap.select_level(8192.0).map(|l| l.frames_per_bucket),
        Some(4096)
    );

    // Envelope accuracy in Region A (first bucket had sanitized NaN -> 0.0, +2.5 -> +1.0, -3.0 -> -1.0)
    let (env_l0, env_r0) = mipmap.sample_column_envelope(0, 64);
    assert_eq!(env_l0.min, 0.0);
    assert_eq!(env_l0.max, 1.0);
    assert_eq!(env_r0.min, -1.0);
    assert_eq!(env_r0.max, -0.25);

    // Envelope accuracy in Region B (exact alternating +/-0.8 => min=-0.8, max=0.8, rms=0.8)
    let (env_lb, env_rb) = mipmap.sample_column_envelope(4096, 8192);
    assert!((env_lb.min - (-0.8)).abs() < 1e-5);
    assert!((env_lb.max - 0.8).abs() < 1e-5);
    assert!((env_lb.rms - 0.8).abs() < 1e-5);
    assert_eq!(env_rb, WaveformPeakBucket::SILENCE);

    // Out-of-bounds / empty spans yield SILENCE
    assert_eq!(
        mipmap.sample_column_envelope(20_000, 20_500),
        (WaveformPeakBucket::SILENCE, WaveformPeakBucket::SILENCE)
    );
    assert_eq!(
        mipmap.sample_column_envelope(500, 500),
        (WaveformPeakBucket::SILENCE, WaveformPeakBucket::SILENCE)
    );

    // Mono shares Arc between left and right
    let mono_mipmap =
        WaveformMipmap::from_planar_f32(asset_id.clone(), DEFAULT_SAMPLE_RATE, &left, None)?;
    assert_eq!(mono_mipmap.channels, 1);
    assert!(Arc::ptr_eq(
        &mono_mipmap.levels[0].left,
        &mono_mipmap.levels[0].right
    ));

    let mono_buf = DecodedAudioBuffer::new_mono(DEFAULT_SAMPLE_RATE, left.clone())?;
    assert_eq!(mono_buf.channels, 1);
    assert_eq!(mono_buf.frame_len(), total_frames as u64);
    assert!(Arc::ptr_eq(&mono_buf.left, &mono_buf.right));

    let stereo_buf = DecodedAudioBuffer::new_stereo(DEFAULT_SAMPLE_RATE, left, right)?;
    assert_eq!(stereo_buf.channels, 2);
    assert_eq!(stereo_buf.frame_len(), total_frames as u64);

    // Empty waveform contract
    let empty_wf = WaveformMipmap::from_planar_f32(asset_id.clone(), DEFAULT_SAMPLE_RATE, &[], None)?;
    assert_eq!(empty_wf.total_frames, 0);
    assert!(empty_wf.levels.is_empty());
    assert!(empty_wf.select_level(128.0).is_none());

    // AudioClipSnapshot PartialEq ignores runtime Arcs and converts sample-rate-rescaled duration_ticks
    let clip_with_runtime = AudioClipSnapshot::new(
        ClipId::new("clip_loop")?,
        "  Drum Break  ",
        asset_id,
        Tick::new(3_840),
        88_200, // 2.0 seconds at 44.1 kHz
        0,
        44_100,
        -1.5,
        128,
        256,
    )?
    .with_waveform(Arc::new(mipmap))
    .with_audio_buffer(Arc::new(stereo_buf));
    assert_eq!(clip_with_runtime.name.as_ref(), "Drum Break");
    assert!(clip_with_runtime.waveform.is_some());
    assert!(clip_with_runtime.audio_buffer.is_some());

    let serialized = toml::to_string_pretty(&clip_with_runtime)?;
    let decoded: AudioClipSnapshot = toml::from_str(&serialized)?;
    assert!(decoded.waveform.is_none());
    assert!(decoded.audio_buffer.is_none());
    assert_eq!(clip_with_runtime, decoded);

    // At 120 BPM, 4/4, 960 PPQ, 48 kHz: 2.0s == 1 bar == 3,840 ticks
    let tempo_map = TempoMap::new(120.0, TimeSignature::COMMON_4_4, DEFAULT_PPQ, 48_000)?;
    assert_eq!(clip_with_runtime.duration_ticks(&tempo_map), 3_840);
    assert_eq!(clip_with_runtime.end_tick(&tempo_map), Tick::new(7_680));

    Ok(())
}

#[test]
fn toml_round_trip_for_session_audio_clips_and_asset_manifest_has_zero_drift()
-> Result<(), Box<dyn std::error::Error>> {
    // 1. Existing MIDI-only SessionTomlDto omits audio_clips cleanly
    let midi_only = SessionTomlDto::new(
        "MIDI Only",
        92.0,
        TimeSignature::COMMON_4_4,
        DEFAULT_PPQ,
        KeySignatureTomlDto::default(),
        Vec::new(),
        ChordTrackTomlDto::default(),
        vec![TrackTomlDto::new(
            TrackId::new("trk_drums")?,
            "BoomBap Kit",
            TrackKind::Midi,
            Some("percussion".to_owned()),
            Some("scores/trk_drums.score".to_owned()),
            Some("racks/trk_drums.rack.toml".to_owned()),
        )?],
    )?;
    let midi_toml_1 = toml::to_string_pretty(&midi_only)?;
    assert!(!midi_toml_1.contains("audio_clips"));
    let midi_reparsed: SessionTomlDto = toml::from_str(&midi_toml_1)?;
    assert_eq!(midi_only, midi_reparsed);
    assert_eq!(midi_toml_1, toml::to_string_pretty(&midi_reparsed)?);

    // 2. SessionTomlDto WITH audio_clips serializes without ValueAfterTable and round-trips byte-identically
    let clip_late = AudioClipTomlDto::new(
        ClipId::new("clip_b")?,
        "Guitar Tail",
        valid_asset_id(VALID_HEX_B),
        7_680,
        96_000,
        1_024,
        DEFAULT_SAMPLE_RATE,
        -2.256,
        512,
        1_024,
    )?;
    let clip_early = AudioClipTomlDto::new(
        ClipId::new("clip_a")?,
        "Guitar Intro",
        valid_asset_id(VALID_HEX_A),
        0,
        96_000,
        0,
        DEFAULT_SAMPLE_RATE,
        0.0,
        0,
        0,
    )?;

    let audio_track = TrackTomlDto::new(
        TrackId::new("trk_guitar")?,
        "Acoustic Guitar",
        TrackKind::Audio,
        None,
        None,
        Some("racks/trk_guitar.rack.toml".to_owned()),
    )?
    // Deliberately pass out-of-order clips to verify deterministic sorting by start_tick
    .with_audio_clips(vec![clip_late, clip_early])?;
    assert_eq!(audio_track.audio_clips[0].id.as_str(), "clip_a");
    assert_eq!(audio_track.audio_clips[1].id.as_str(), "clip_b");
    assert_eq!(audio_track.audio_clips[1].gain_db, -2.26);

    let session_with_audio = SessionTomlDto::new(
        "Hybrid Session",
        88.0,
        TimeSignature::COMMON_4_4,
        DEFAULT_PPQ,
        KeySignatureTomlDto::default(),
        Vec::new(),
        ChordTrackTomlDto::default(),
        vec![audio_track],
    )?;
    let session_toml_1 = toml::to_string_pretty(&session_with_audio)?;
    let session_reparsed: SessionTomlDto = toml::from_str(&session_toml_1)?;
    let session_toml_2 = toml::to_string_pretty(&session_reparsed)?;
    assert_eq!(session_with_audio, session_reparsed);
    assert_eq!(session_toml_1, session_toml_2);

    // Verify AudioClipTomlDto <-> AudioClipSnapshot conversion
    let snap = session_reparsed.tracks[0].audio_clips[1].to_snapshot()?;
    let back_dto = AudioClipTomlDto::from_snapshot(&snap)?;
    assert_eq!(back_dto, session_reparsed.tracks[0].audio_clips[1]);

    // 3. AssetManifestTomlDto sorts by asset_id and round-trips byte-identically
    let asset_b = AudioAssetTomlDto::new(
        valid_asset_id(VALID_HEX_B),
        VALID_HEX_B,
        "vocal_take2.flac",
        format!("assets/sha256-{VALID_HEX_B}.wav"),
        DEFAULT_SAMPLE_RATE,
        2,
        192_000,
        Some(90.126),
    )?;
    let asset_a = AudioAssetTomlDto::new(
        valid_asset_id(VALID_HEX_A),
        VALID_HEX_A,
        "drum_loop.wav",
        format!("assets/sha256-{VALID_HEX_A}.wav"),
        44_100,
        1,
        88_200,
        None,
    )?;
    let manifest = AssetManifestTomlDto::new(vec![asset_b, asset_a])?;
    assert_eq!(manifest.assets[0].sha256_hex, VALID_HEX_A);
    assert_eq!(manifest.assets[1].sha256_hex, VALID_HEX_B);
    assert_eq!(manifest.assets[1].estimated_bpm, Some(90.13));

    let manifest_toml_1 = toml::to_string_pretty(&manifest)?;
    let manifest_reparsed: AssetManifestTomlDto = toml::from_str(&manifest_toml_1)?;
    let manifest_toml_2 = toml::to_string_pretty(&manifest_reparsed)?;
    assert_eq!(manifest, manifest_reparsed);
    assert_eq!(manifest_toml_1, manifest_toml_2);

    Ok(())
}

#[test]
fn mock_backend_auto_complete_import_export_clip_crud_and_stem_filenames()
-> Result<(), Box<dyn std::error::Error>> {
    // Stem filename determinism
    assert_eq!(
        format_stem_filename(1, "BoomBap Kit"),
        "01_boombap_kit.wav"
    );
    assert_eq!(
        format_stem_filename(2, "Warm Rhodes (MK1)!"),
        "02_warm_rhodes_mk1.wav"
    );
    assert_eq!(format_stem_filename(10, "   "), "10_track.wav");
    assert_eq!(WavBitDepth::Pcm24.label(), "24-bit PCM");
    assert_eq!(WavBitDepth::Pcm24.bits_per_sample(), 24);
    assert_eq!(WavBitDepth::Float32.label(), "32-bit Float");
    assert_eq!(WavBitDepth::Float32.bits_per_sample(), 32);

    let backend = MockStudioBackend::new(SessionViewSnapshot::default());
    let rx = backend.subscribe_events();
    let _initial = rx.try_recv()?;

    // 1. Auto-complete audio ImportMedia (target_track_id = None -> creates TrackKind::Audio)
    let job_audio = ImportJob::new(
        JobId::new(1),
        PathBuf::from("/samples/Dusty Break.wav"),
        None,
        Tick::new(3_840),
    )?;
    backend.send_command(ProjectCommand::ImportMedia(job_audio.clone()))?;
    assert_eq!(backend.recorded_import_jobs(), vec![job_audio]);

    let ev1 = rx.try_recv()?;
    let ev2 = rx.try_recv()?;
    let ev3 = rx.try_recv()?;
    assert!(matches!(
        ev1,
        BackendEvent::JobProgressUpdated(ref p)
            if p.job_id == JobId::new(1)
                && p.kind == JobKind::Import
                && p.status == JobStatus::Running
                && (p.fraction - 0.5).abs() < 1e-6
    ));
    assert!(matches!(ev2, BackendEvent::SnapshotUpdated(_)));
    assert!(matches!(
        ev3,
        BackendEvent::JobProgressUpdated(ref p)
            if p.job_id == JobId::new(1)
                && p.status == JobStatus::Completed
                && (p.fraction - 1.0).abs() < 1e-6
    ));

    let snap = backend.snapshot();
    assert_eq!(snap.tracks.len(), 1);
    assert_eq!(snap.tracks[0].kind, TrackKind::Audio);
    assert_eq!(snap.tracks[0].audio_clips.len(), 1);
    let imported_clip = &snap.tracks[0].audio_clips[0];
    assert_eq!(imported_clip.start_tick, Tick::new(3_840));
    assert!(imported_clip.waveform.is_some());
    assert!(imported_clip.audio_buffer.is_some());
    assert_eq!(
        imported_clip
            .waveform
            .as_ref()
            .map(|w| w.levels.len()),
        Some(4)
    );
    let audio_track_id = snap.tracks[0].id.clone();

    // 2. Auto-complete MIDI ImportMedia (target_track_id = None -> creates TrackKind::Midi)
    let job_midi = ImportJob::new(
        JobId::new(2),
        PathBuf::from("/midi/chords.mid"),
        None,
        Tick::ZERO,
    )?;
    backend.send_command(ProjectCommand::ImportMedia(job_midi))?;
    while rx.try_recv().is_ok() {}

    let snap2 = backend.snapshot();
    assert_eq!(snap2.tracks.len(), 2);
    assert_eq!(snap2.tracks[1].kind, TrackKind::Midi);
    assert_eq!(snap2.tracks[1].clips.len(), 1);
    assert_eq!(snap2.tracks[1].clips[0].mode, ScoreClipMode::Notes);
    assert!(!snap2.tracks[1].clips[0].notes.is_empty());
    let midi_track_id = snap2.tracks[1].id.clone();

    // Wrong track kind rejections
    let bad_audio_to_midi = ImportJob::new(
        JobId::new(3),
        PathBuf::from("/samples/snare.flac"),
        Some(midi_track_id.clone()),
        Tick::ZERO,
    )?;
    assert!(matches!(
        backend.send_command(ProjectCommand::ImportMedia(bad_audio_to_midi)),
        Err(ProtocolError::Format(FormatError::NonAudioTrackClips { .. }))
    ));
    let bad_midi_to_audio = ImportJob::new(
        JobId::new(4),
        PathBuf::from("/midi/lead.midi"),
        Some(audio_track_id.clone()),
        Tick::ZERO,
    )?;
    assert!(matches!(
        backend.send_command(ProjectCommand::ImportMedia(bad_midi_to_audio)),
        Err(ProtocolError::Format(FormatError::NonMidiTrackClips { .. }))
    ));

    // 3. UpsertAudioClip / RemoveAudioClip with Undo/Redo & A/B preview
    let manual_clip = AudioClipSnapshot::new(
        ClipId::new("clip_manual")?,
        "Guitar Double",
        valid_asset_id(VALID_HEX_B),
        Tick::new(7_680),
        48_000,
        0,
        DEFAULT_SAMPLE_RATE,
        -3.0,
        128,
        256,
    )?;
    backend.send_command(ProjectCommand::UpsertAudioClip {
        track_id: audio_track_id.clone(),
        clip: manual_clip.clone(),
    })?;
    assert_eq!(backend.snapshot().tracks[0].audio_clips.len(), 2);

    // Undo / Redo
    backend.send_command(ProjectCommand::Undo)?;
    assert_eq!(backend.snapshot().tracks[0].audio_clips.len(), 1);
    backend.send_command(ProjectCommand::Redo)?;
    assert_eq!(backend.snapshot().tracks[0].audio_clips.len(), 2);

    // A/B preview isolation for RemoveAudioClip
    backend.send_command(ProjectCommand::BeginPreview {
        summary: "Trim double".to_owned(),
    })?;
    backend.send_command(ProjectCommand::RemoveAudioClip {
        track_id: audio_track_id.clone(),
        clip_id: ClipId::new("clip_manual")?,
    })?;
    assert_eq!(backend.snapshot().active_ab_slot, AbSlot::PreviewB);
    assert_eq!(backend.snapshot().tracks[0].audio_clips.len(), 1);
    backend.send_command(ProjectCommand::ToggleAbSlot)?;
    assert_eq!(backend.snapshot().tracks[0].audio_clips.len(), 2);
    backend.send_command(ProjectCommand::RevertPreview)?;
    assert_eq!(backend.snapshot().tracks[0].audio_clips.len(), 2);

    // 4. ExportMedia across all 4 ExportFormat variants
    while rx.try_recv().is_ok() {}
    let export_jobs = [
        ExportJob::new(
            JobId::new(10),
            ExportFormat::MasterWav {
                bit_depth: WavBitDepth::Pcm24,
            },
            PathBuf::from("/exports/mix_24.wav"),
            DEFAULT_SAMPLE_RATE,
            Some(ExportBarRange::new(1, 5)?),
        )?,
        ExportJob::new(
            JobId::new(11),
            ExportFormat::MasterFlac24,
            PathBuf::from("/exports/mix.flac"),
            DEFAULT_SAMPLE_RATE,
            None,
        )?,
        ExportJob::new(
            JobId::new(12),
            ExportFormat::StemsWav {
                bit_depth: WavBitDepth::Float32,
                include_master_bus: true,
            },
            PathBuf::from("/exports/stems"),
            DEFAULT_SAMPLE_RATE,
            None,
        )?,
        ExportJob::new(
            JobId::new(13),
            ExportFormat::StandardMidiFormat1,
            PathBuf::from("/exports/song.mid"),
            DEFAULT_SAMPLE_RATE,
            None,
        )?,
    ];
    for job in &export_jobs {
        backend.send_command(ProjectCommand::ExportMedia(job.clone()))?;
        let mid = rx.try_recv()?;
        let done = rx.try_recv()?;
        assert!(matches!(
            mid,
            BackendEvent::JobProgressUpdated(ref p)
                if p.job_id == job.job_id && p.status == JobStatus::Running
        ));
        match done {
            BackendEvent::JobProgressUpdated(p) => {
                assert_eq!(p.job_id, job.job_id);
                assert_eq!(p.status, JobStatus::Completed);
                assert_eq!(p.stage, JobStage::Completed);
                assert_eq!(p.fraction, 1.0);
                if matches!(job.format, ExportFormat::StemsWav { .. }) {
                    assert_eq!(p.output_paths.len(), 2);
                    assert_eq!(
                        p.output_paths[0],
                        PathBuf::from("/exports/stems/01_dusty_break.wav")
                    );
                    assert_eq!(
                        p.output_paths[1],
                        PathBuf::from("/exports/stems/02_chords.wav")
                    );
                } else {
                    assert_eq!(p.output_paths.as_ref(), std::slice::from_ref(&job.output_path));
                }
            }
            other => panic!("expected JobProgressUpdated, got {other:?}"),
        }
    }
    assert_eq!(backend.recorded_export_jobs().len(), 4);

    Ok(())
}

#[test]
fn mock_backend_manual_job_stepping_progress_and_cancel() -> Result<(), Box<dyn std::error::Error>>
{
    let backend = MockStudioBackend::new(SessionViewSnapshot::default());
    backend.set_manual_job_stepping(true);
    let rx = backend.subscribe_events();
    let _initial = rx.try_recv()?;

    // 1. Manual import stepping
    let import_job = ImportJob::new(
        JobId::new(20),
        PathBuf::from("/samples/vinyl.mp3"),
        None,
        Tick::ZERO,
    )?;
    backend.send_command(ProjectCommand::ImportMedia(import_job))?;
    assert_eq!(backend.snapshot().revision_id, RevisionId::INITIAL);
    assert!(backend.snapshot().tracks.is_empty());

    let ev_start = rx.try_recv()?;
    assert!(matches!(
        ev_start,
        BackendEvent::JobProgressUpdated(ref p)
            if p.job_id == JobId::new(20)
                && p.status == JobStatus::Running
                && (p.fraction - 0.25).abs() < 1e-6
    ));
    assert!(rx.try_recv().is_err());

    backend.emit_job_progress(JobProgress::new(
        JobId::new(20),
        JobKind::Import,
        JobStatus::Running,
        JobStage::BuildingMipmap,
        75,
        100,
        0.75,
        "Building 4-level mipmap",
        Vec::new(),
    )?)?;
    let ev_mid = rx.try_recv()?;
    assert!(matches!(
        ev_mid,
        BackendEvent::JobProgressUpdated(ref p)
            if p.stage == JobStage::BuildingMipmap && (p.fraction - 0.75).abs() < 1e-6
    ));

    backend.complete_pending_job(JobId::new(20))?;
    let ev_snap = rx.try_recv()?;
    let ev_done = rx.try_recv()?;
    assert!(matches!(ev_snap, BackendEvent::SnapshotUpdated(ref s) if s.tracks.len() == 1));
    assert!(matches!(
        ev_done,
        BackendEvent::JobProgressUpdated(ref p)
            if p.job_id == JobId::new(20) && p.status == JobStatus::Completed
    ));

    // 2. Manual export stepping + CancelJob
    let export_job = ExportJob::new(
        JobId::new(21),
        ExportFormat::MasterWav {
            bit_depth: WavBitDepth::Pcm24,
        },
        PathBuf::from("/exports/cancel_me.wav"),
        DEFAULT_SAMPLE_RATE,
        None,
    )?;
    backend.send_command(ProjectCommand::ExportMedia(export_job))?;
    let ev_exp_start = rx.try_recv()?;
    assert!(matches!(
        ev_exp_start,
        BackendEvent::JobProgressUpdated(ref p)
            if p.job_id == JobId::new(21) && p.status == JobStatus::Running
    ));

    backend.send_command(ProjectCommand::CancelJob {
        job_id: JobId::new(21),
    })?;
    assert_eq!(backend.cancelled_job_ids(), vec![JobId::new(21)]);
    let ev_cancel = rx.try_recv()?;
    assert!(matches!(
        ev_cancel,
        BackendEvent::JobProgressUpdated(ref p)
            if p.job_id == JobId::new(21)
                && p.kind == JobKind::Export
                && p.status == JobStatus::Cancelled
                && p.stage == JobStage::Cancelled
    ));
    // Completing an already-cancelled job returns NotFound
    assert!(matches!(
        backend.complete_pending_job(JobId::new(21)),
        Err(ProtocolError::NotFound { kind: "JobId", .. })
    ));

    Ok(())
}

struct StubBridge {
    telemetry: Arc<MockTelemetry>,
}

impl EngineBridge for StubBridge {
    fn telemetry(&self) -> Arc<dyn RealtimeTelemetryReader> {
        Arc::clone(&self.telemetry) as Arc<dyn RealtimeTelemetryReader>
    }

    fn sync_session_graphs(
        &self,
        _base_snapshot: &SessionViewSnapshot,
        _preview_snapshot: Option<&SessionViewSnapshot>,
        _active_slot: AbSlot,
    ) -> Result<(), ProtocolError> {
        Ok(())
    }

    fn apply_transport(
        &self,
        _transport: &TransportMeta,
        _seek: Option<SamplePos>,
    ) -> Result<(), ProtocolError> {
        Ok(())
    }

    fn set_active_ab_slot(&self, _slot: AbSlot) -> Result<(), ProtocolError> {
        Ok(())
    }

    fn send_live_midi(
        &self,
        _target_track_id: Option<&TrackId>,
        _target_track_index: Option<u16>,
        _message: LiveMidiMessage,
        _source: LiveMidiSource,
    ) -> Result<(), ProtocolError> {
        Ok(())
    }
}

#[test]
fn engine_bridge_offline_render_defaults_and_buffer_len() {
    let bridge = StubBridge {
        telemetry: Arc::new(MockTelemetry::default()),
    };
    let snap = SessionViewSnapshot::default();
    let mut progress = |_done: u64, _total: u64| true;

    assert!(matches!(
        bridge.render_offline_master(&snap, DEFAULT_SAMPLE_RATE, 0, 1024, &mut progress),
        Err(ProtocolError::BackendUnavailable(_))
    ));
    assert!(matches!(
        bridge.render_offline_stems(&snap, DEFAULT_SAMPLE_RATE, 0, 1024, true, &mut progress),
        Err(ProtocolError::BackendUnavailable(_))
    ));

    let buf = OfflineRenderBuffer {
        sample_rate: DEFAULT_SAMPLE_RATE,
        left: vec![0.1, 0.2, 0.3],
        right: vec![-0.1, -0.2, -0.3],
    };
    assert_eq!(buf.frame_len(), 3);
}
