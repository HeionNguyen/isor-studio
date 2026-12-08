//! Stage 2 integration tests for Slice 05 (`audio-import-waveforms-export`):
//! - Audio `.wav` & `.flac` import with `symphonia 0.6.1`, `rubato 5.1.0` resampling (`44.1kHz -> 48kHz`, `96kHz -> 48kHz`),
//!   content-addressed SHA-256 deduplication, 4-level `WaveformMipmap` generation, and `0`-byte-drift `.isor/` asset persistence & rehydration.
//! - Standard MIDI File (`.mid`, Format 0 & Format 1) import to 960 PPQ `IsorScore v1` `notes` DSL + SMF Format 1 export round-trip (`midly 0.5.3`).
//! - Offline `MasterWav` (24-bit PCM & 32-bit Float), `MasterFlac24` (`flacenc 0.5.1`), `StemsWav` (`<NN>_<track>.wav`, stem sum vs master `< 1e-6`),
//!   throttled `JobProgressUpdated` (`<= 25` updates), and concurrent `CancelJob` cooperative cancellation.
//! - `UpsertAudioClip` / `RemoveAudioClip` Undo/Redo and A/B preview isolation.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier};

use isor_core::{AssetId, ClipId, DEFAULT_PPQ, SamplePos, Tick, TrackId};
use isor_protocol::{
    ASSETS_DIR, ASSETS_MANIFEST_FILE, AbSlot, AssetManifestTomlDto, AudioClipSnapshot,
    BackendEvent, CANONICAL_MIPMAP_FACTORS, DecodedAudioBuffer, EngineBridge, ExportBarRange,
    ExportFormat, ExportJob, FormatError, ImportJob, JobId, JobKind, JobProgress, JobStage,
    JobStatus, LiveMidiMessage, LiveMidiSource, OfflineRenderBuffer, ProjectCommand, ProtocolError,
    RealtimeTelemetryReader, SCORES_DIR, ScoreClipMode, SessionViewSnapshot, StudioBackendHandle,
    TrackKind, TransportMeta, WavBitDepth, WaveformMipmap, format_stem_filename,
};
use isor_score::{ScoreCompileContext, compile_score, format_score};
use isor_session::{
    SessionBackend, SessionState, SessionTelemetry, build_demo_core_rack_session,
    decode_audio_bytes_to_planar_f32, encode_flac_24bit_stereo, encode_wav_stereo,
    load_isor_folder, save_isor_folder,
};
use midly::num::{u4, u7, u15, u24, u28};
use midly::{Format, Header, MetaMessage, MidiMessage, Smf, Timing, TrackEvent, TrackEventKind};

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> Self {
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("isor_s05_{label}_{pid}_{seq}"));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn synth_stereo_offline_buf(
    sample_rate: u32,
    frames: usize,
    freq_l: f32,
    freq_r: f32,
    amp: f32,
) -> OfflineRenderBuffer {
    let mut left = Vec::with_capacity(frames);
    let mut right = Vec::with_capacity(frames);
    let sr = sample_rate as f32;
    for i in 0..frames {
        let t = (i as f32) / sr;
        left.push((std::f32::consts::TAU * freq_l * t).sin() * amp);
        right.push((std::f32::consts::TAU * freq_r * t).sin() * amp);
    }
    OfflineRenderBuffer {
        sample_rate,
        left,
        right,
    }
}

/// Deterministic test `EngineBridge` rendering distinct stereo signals per track whose sum equals master exactly,
/// with optional barrier/delay hooks to deterministically exercise concurrent `CancelJob`.
struct TestOfflineEngineBridge {
    telemetry: Arc<SessionTelemetry>,
    chunk_frames: usize,
    cancel_barrier: Option<Arc<Barrier>>,
    started_flag: Arc<AtomicBool>,
}

impl TestOfflineEngineBridge {
    fn new(sample_rate: u32) -> Self {
        Self {
            telemetry: Arc::new(SessionTelemetry::new(sample_rate)),
            chunk_frames: 512,
            cancel_barrier: None,
            started_flag: Arc::new(AtomicBool::new(false)),
        }
    }

    fn with_cancel_barrier(sample_rate: u32, barrier: Arc<Barrier>) -> Self {
        Self {
            telemetry: Arc::new(SessionTelemetry::new(sample_rate)),
            chunk_frames: 256,
            cancel_barrier: Some(barrier),
            started_flag: Arc::new(AtomicBool::new(false)),
        }
    }

    fn synth_track_sample(track_idx: usize, sample_pos: u64, sample_rate: u32) -> (f32, f32) {
        let t = (sample_pos as f32) / (sample_rate as f32);
        let base_freq = 110.0 * (track_idx as f32 + 1.0);
        let amp = 0.14;
        let l = (std::f32::consts::TAU * base_freq * t).sin() * amp;
        let r = (std::f32::consts::TAU * (base_freq * 1.25) * t).cos() * amp;
        (l, r)
    }
}

impl EngineBridge for TestOfflineEngineBridge {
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

    fn render_offline_master(
        &self,
        snapshot: &SessionViewSnapshot,
        sample_rate: u32,
        start_sample: u64,
        frame_count: u64,
        on_progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> Result<OfflineRenderBuffer, ProtocolError> {
        let stems = self.render_offline_stems(
            snapshot,
            sample_rate,
            start_sample,
            frame_count,
            true,
            on_progress,
        )?;
        let frames = frame_count as usize;
        let mut left = vec![0.0_f32; frames];
        let mut right = vec![0.0_f32; frames];
        for (_, stem) in &stems {
            for i in 0..frames {
                left[i] += stem.left[i];
                right[i] += stem.right[i];
            }
        }
        Ok(OfflineRenderBuffer {
            sample_rate,
            left,
            right,
        })
    }

    fn render_offline_stems(
        &self,
        snapshot: &SessionViewSnapshot,
        sample_rate: u32,
        start_sample: u64,
        frame_count: u64,
        include_master_bus: bool,
        on_progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> Result<Vec<(TrackId, OfflineRenderBuffer)>, ProtocolError> {
        let frames = frame_count as usize;
        let master_scale = if include_master_bus {
            10.0_f32.powf(snapshot.master.gain_db / 20.0)
        } else {
            1.0
        };
        let mut stems: Vec<(TrackId, OfflineRenderBuffer)> = snapshot
            .tracks
            .iter()
            .map(|t| {
                (
                    t.id.clone(),
                    OfflineRenderBuffer {
                        sample_rate,
                        left: Vec::with_capacity(frames),
                        right: Vec::with_capacity(frames),
                    },
                )
            })
            .collect();

        let mut rendered = 0usize;
        if !on_progress(0, frame_count) {
            return Err(ProtocolError::InvalidCommand("cancelled".to_owned()));
        }

        let mut barrier_hit = false;
        while rendered < frames {
            let chunk = (frames - rendered).min(self.chunk_frames);
            for offset in 0..chunk {
                let abs_pos = start_sample + (rendered + offset) as u64;
                for (t_idx, (_, buf)) in stems.iter_mut().enumerate() {
                    let (l, r) = Self::synth_track_sample(t_idx, abs_pos, sample_rate);
                    buf.left.push(l * master_scale);
                    buf.right.push(r * master_scale);
                }
            }
            rendered += chunk;
            if !barrier_hit && let Some(ref barrier) = self.cancel_barrier {
                barrier_hit = true;
                self.started_flag.store(true, Ordering::Release);
                // Synchronize with main test thread: first barrier signals export started,
                // second barrier waits until CancelJob has been dispatched.
                barrier.wait();
                barrier.wait();
            }
            if !on_progress(rendered as u64, frame_count) {
                return Err(ProtocolError::InvalidCommand("cancelled".to_owned()));
            }
        }
        Ok(stems)
    }
}

fn drain_events(rx: &isor_protocol::async_channel::Receiver<BackendEvent>) -> Vec<BackendEvent> {
    let mut events = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        events.push(ev);
    }
    events
}

#[test]
fn audio_import_wav_flac_rubato_resample_dedup_mipmap_and_isor_roundtrip() {
    let tmp = TempDirGuard::new("audio_import_roundtrip");

    // 1. Synthesize a 44.1 kHz 24-bit WAV (0.5s = 22,050 frames) and a 96 kHz 24-bit FLAC (0.25s = 24,000 frames)
    let wav_44k_buf = synth_stereo_offline_buf(44_100, 22_050, 220.0, 330.0, 0.55);
    let wav_44k_bytes =
        encode_wav_stereo(&wav_44k_buf, WavBitDepth::Pcm24).expect("encode 44.1k wav");
    let wav_44k_path = tmp.path().join("Warm Loop 44k.wav");
    fs::write(&wav_44k_path, &wav_44k_bytes).expect("write wav");

    let flac_96k_buf = synth_stereo_offline_buf(96_000, 24_000, 440.0, 660.0, 0.45);
    let flac_96k_bytes = encode_flac_24bit_stereo(&flac_96k_buf).expect("encode 96k flac");
    let flac_96k_path = tmp.path().join("Vocal Chop 96k.flac");
    fs::write(&flac_96k_path, &flac_96k_bytes).expect("write flac");

    let backend = SessionBackend::new(SessionState::default()); // 48,000 Hz session
    let rx = backend.subscribe_events();
    let _ = drain_events(&rx);

    // 2. Import 44.1 kHz WAV (target_track_id = None -> creates TrackKind::Audio, resamples to 48 kHz = 24,000 frames)
    let job1 = ImportJob::new(JobId::new(1), &wav_44k_path, None, Tick::ZERO).expect("job1");
    backend
        .send_command(ProjectCommand::ImportMedia(job1))
        .expect("import 44.1k wav");

    let events1 = drain_events(&rx);
    let job1_updates: Vec<&JobProgress> = events1
        .iter()
        .filter_map(|e| match e {
            BackendEvent::JobProgressUpdated(p) if p.job_id == JobId::new(1) => Some(p),
            _ => None,
        })
        .collect();
    assert!(
        job1_updates.len() <= 25 && !job1_updates.is_empty(),
        "progress updates must be throttled to <= 25, got {}",
        job1_updates.len()
    );
    assert_eq!(
        job1_updates.last().expect("terminal").status,
        JobStatus::Completed
    );

    let snap1 = backend.snapshot();
    assert_eq!(snap1.tracks.len(), 1);
    let audio_track = &snap1.tracks[0];
    assert_eq!(audio_track.kind, TrackKind::Audio);
    assert_eq!(audio_track.audio_clips.len(), 1);
    let clip1 = &audio_track.audio_clips[0];
    assert_eq!(clip1.sample_rate, 48_000);
    assert_eq!(clip1.duration_frames, 24_000);
    let wf1 = clip1.waveform.as_ref().expect("4-level mipmap attached");
    assert_eq!(wf1.levels.len(), CANONICAL_MIPMAP_FACTORS.len());
    assert_eq!(wf1.total_frames, 24_000);
    assert!(clip1.audio_buffer.is_some());

    // 3. Re-import the exact same WAV onto the same track at bar 2 -> verifies SHA-256 asset deduplication!
    let bar2_tick = Tick::new(u64::from(DEFAULT_PPQ) * 4);
    let job2 = ImportJob::new(
        JobId::new(2),
        &wav_44k_path,
        Some(audio_track.id.clone()),
        bar2_tick,
    )
    .expect("job2");
    backend
        .send_command(ProjectCommand::ImportMedia(job2))
        .expect("re-import wav");
    let _ = drain_events(&rx);

    let snap2 = backend.snapshot();
    assert_eq!(snap2.tracks[0].audio_clips.len(), 2);
    assert_eq!(
        snap2.tracks[0].audio_clips[0].asset_id, snap2.tracks[0].audio_clips[1].asset_id,
        "identical imported audio must deduplicate to identical sha256 AssetId"
    );

    // 4. Import 96 kHz FLAC onto a new audio track -> resamples 96k -> 48k (24,000 -> 12,000 frames)
    let job3 = ImportJob::new(JobId::new(3), &flac_96k_path, None, Tick::ZERO).expect("job3");
    backend
        .send_command(ProjectCommand::ImportMedia(job3))
        .expect("import 96k flac");
    let _ = drain_events(&rx);

    let snap3 = backend.snapshot();
    assert_eq!(snap3.tracks.len(), 2);
    let clip_flac = &snap3.tracks[1].audio_clips[0];
    assert_eq!(clip_flac.sample_rate, 48_000);
    assert_eq!(clip_flac.duration_frames, 12_000);
    assert!(clip_flac.waveform.is_some());

    // 5. Save `.isor/` bundle, verify assets/manifest.toml + sha256-*.wav deduplication, and 0-byte-drift re-save!
    let proj_dir = tmp.path().join("imported.isor");
    backend
        .send_command(ProjectCommand::SaveProject {
            path: proj_dir.clone(),
        })
        .expect("save project");

    let manifest_path = proj_dir.join(ASSETS_DIR).join(ASSETS_MANIFEST_FILE);
    let manifest_raw = fs::read_to_string(&manifest_path).expect("read assets/manifest.toml");
    let manifest: AssetManifestTomlDto = toml::from_str(&manifest_raw).expect("parse manifest");
    assert_eq!(
        manifest.assets.len(),
        2,
        "2 distinct audio payloads across 3 clips must deduplicate to 2 manifest entries"
    );
    for entry in &manifest.assets {
        assert!(proj_dir.join(&entry.relative_path).exists());
    }

    let session_bytes_1 = fs::read(proj_dir.join("session.toml")).expect("session.toml");
    let reloaded = load_isor_folder(&proj_dir, 48_000).expect("load project");
    assert_eq!(reloaded, backend.base_state());
    for trk in reloaded.tracks().iter() {
        for clip in trk.audio_clips.iter() {
            assert!(
                clip.audio_buffer.is_some(),
                "reloaded clip '{}' must rehydrate DecodedAudioBuffer",
                clip.id
            );
            let wf = clip
                .waveform
                .as_ref()
                .expect("reloaded clip must rehydrate WaveformMipmap");
            assert_eq!(wf.levels.len(), 4);
        }
    }

    // Re-save to a second folder and verify 0-byte drift on session.toml & assets/manifest.toml
    let proj_dir_2 = tmp.path().join("re_saved.isor");
    save_isor_folder(&proj_dir_2, &reloaded).expect("re-save project");
    assert_eq!(
        session_bytes_1,
        fs::read(proj_dir_2.join("session.toml")).expect("session2")
    );
    assert_eq!(
        manifest_raw.as_bytes(),
        fs::read(proj_dir_2.join(ASSETS_DIR).join(ASSETS_MANIFEST_FILE)).expect("manifest2")
    );
}

#[test]
fn midi_smf_format0_and_format1_import_to_isor_score_and_smf1_export_roundtrip() {
    let tmp = TempDirGuard::new("midi_roundtrip");

    // 1. Build a 480-PPQ SMF Format 0 file using NoteOn vel=0 as NoteOff
    let mut smf0 = Smf::new(Header::new(
        Format::SingleTrack,
        Timing::Metrical(u15::new(480)),
    ));
    smf0.tracks.push(vec![
        TrackEvent {
            delta: u28::new(0),
            kind: TrackEventKind::Meta(MetaMessage::TrackName(b"Lead Motif")),
        },
        TrackEvent {
            delta: u28::new(0),
            kind: TrackEventKind::Meta(MetaMessage::Tempo(u24::new(500_000))),
        },
        TrackEvent {
            delta: u28::new(0),
            kind: TrackEventKind::Midi {
                channel: u4::new(0),
                message: MidiMessage::NoteOn {
                    key: u7::new(60),
                    vel: u7::new(100),
                },
            },
        },
        TrackEvent {
            delta: u28::new(480), // 1 quarter note at 480 PPQ -> 960 ticks at 960 PPQ
            kind: TrackEventKind::Midi {
                channel: u4::new(0),
                message: MidiMessage::NoteOn {
                    key: u7::new(60),
                    vel: u7::new(0), // vel==0 NoteOff
                },
            },
        },
        TrackEvent {
            delta: u28::new(0),
            kind: TrackEventKind::Midi {
                channel: u4::new(0),
                message: MidiMessage::NoteOn {
                    key: u7::new(64),
                    vel: u7::new(92),
                },
            },
        },
        TrackEvent {
            delta: u28::new(240), // 0.5 beat -> 480 ticks at 960 PPQ
            kind: TrackEventKind::Midi {
                channel: u4::new(0),
                message: MidiMessage::NoteOff {
                    key: u7::new(64),
                    vel: u7::new(0),
                },
            },
        },
        TrackEvent {
            delta: u28::new(0),
            kind: TrackEventKind::Meta(MetaMessage::EndOfTrack),
        },
    ]);
    let mut smf0_bytes = Vec::new();
    smf0.write_std(&mut smf0_bytes).expect("write smf0");
    let smf0_path = tmp.path().join("motif.mid");
    fs::write(&smf0_path, &smf0_bytes).expect("save smf0");

    // 2. Import SMF Format 0 into SessionBackend (960 PPQ)
    let backend = SessionBackend::new(SessionState::default());
    let import_job = ImportJob::new(JobId::new(10), &smf0_path, None, Tick::ZERO).expect("job");
    backend
        .send_command(ProjectCommand::ImportMedia(import_job))
        .expect("import smf0");

    let snap = backend.snapshot();
    assert_eq!(snap.tracks.len(), 1);
    let midi_trk = &snap.tracks[0];
    assert_eq!(midi_trk.kind, TrackKind::Midi);
    assert_eq!(midi_trk.clips.len(), 1);
    let clip = &midi_trk.clips[0];
    assert_eq!(clip.mode, ScoreClipMode::Notes);
    assert_eq!(clip.ppq, DEFAULT_PPQ);
    assert_eq!(clip.notes.len(), 2);
    assert_eq!(clip.notes[0].pitch.midi(), 60);
    assert_eq!(clip.notes[0].start_tick, Tick::new(0));
    assert_eq!(clip.notes[0].duration_ticks, 960);
    assert_eq!(clip.notes[1].pitch.midi(), 64);
    assert_eq!(clip.notes[1].start_tick, Tick::new(960));
    assert_eq!(clip.notes[1].duration_ticks, 480);

    // 3. Verify canonical IsorScore v1 `notes` DSL round-trip via format_score & compile_score
    let dsl = format_score(&[clip.as_ref().clone()], snap.transport.time_signature);
    assert!(dsl.contains("@isor-score v1"));
    assert!(dsl.contains("notes {"));
    let ctx = ScoreCompileContext {
        bpm: snap.transport.bpm,
        time_signature: snap.transport.time_signature,
        ppq: snap.transport.ppq,
        scale: snap.transport.scale,
        chords: &snap.chords,
        is_percussion: false,
    };
    let recompiled = compile_score(&dsl, &ctx);
    assert!(
        !recompiled.has_errors(),
        "IsorScore diagnostics: {:?}",
        recompiled.diagnostics
    );
    assert_eq!(recompiled.clips[0].notes.len(), 2);

    // Verify `.isor/` save writes `scores/<track_id>.score` cleanly
    let proj_dir = tmp.path().join("midi_proj.isor");
    backend
        .send_command(ProjectCommand::SaveProject {
            path: proj_dir.clone(),
        })
        .expect("save midi project");
    assert!(
        proj_dir
            .join(SCORES_DIR)
            .join(format!("{}.score", midi_trk.id))
            .exists()
    );

    // 4. Export to Standard MIDI Format 1 and verify Track 0 conductor + MIDI tracks via midly
    let export_mid_path = tmp.path().join("exported.mid");
    let export_job = ExportJob::new(
        JobId::new(11),
        ExportFormat::StandardMidiFormat1,
        &export_mid_path,
        48_000,
        Some(ExportBarRange::new(1, 2).expect("range")),
    )
    .expect("export job");
    backend
        .send_command(ProjectCommand::ExportMedia(export_job))
        .expect("export smf1");

    let exported_bytes = fs::read(&export_mid_path).expect("read exported.mid");
    let parsed = Smf::parse(&exported_bytes).expect("parse exported smf1");
    assert_eq!(parsed.header.format, Format::Parallel);
    assert_eq!(parsed.header.timing, Timing::Metrical(u15::new(960)));
    assert_eq!(parsed.tracks.len(), 2, "Track 0 conductor + 1 MIDI track");
    assert!(
        parsed.tracks[0]
            .iter()
            .any(|e| matches!(e.kind, TrackEventKind::Meta(MetaMessage::Tempo(_))))
    );
    assert!(parsed.tracks[0].iter().any(|e| matches!(
        e.kind,
        TrackEventKind::Meta(MetaMessage::TimeSignature(4, 2, _, _))
    )));

    // Re-import the exported Format 1 MIDI back onto a new track and verify notes match!
    let reimport_job =
        ImportJob::new(JobId::new(12), &export_mid_path, None, Tick::ZERO).expect("reimport");
    backend
        .send_command(ProjectCommand::ImportMedia(reimport_job))
        .expect("reimport smf1");
    let snap_after = backend.snapshot();
    assert_eq!(snap_after.tracks.len(), 2);
    assert_eq!(snap_after.tracks[1].clips[0].notes.len(), 2);
    assert_eq!(snap_after.tracks[1].clips[0].notes[0].pitch.midi(), 60);
    assert_eq!(snap_after.tracks[1].clips[0].notes[1].pitch.midi(), 64);
}

#[test]
fn export_master_wav_flac24_and_four_track_stems_sum_within_1e_6() {
    let tmp = TempDirGuard::new("export_formats");
    let sr = 48_000;
    let demo_state = build_demo_core_rack_session(sr).expect("demo session");
    let bridge = Arc::new(TestOfflineEngineBridge::new(sr));
    let backend = SessionBackend::with_engine_bridge(demo_state, bridge);
    let rx = backend.subscribe_events();
    let _ = drain_events(&rx);

    let one_bar = Some(ExportBarRange::new(1, 2).expect("bar 1..2"));

    let assert_job_progress = |job_id: u64, expected_outputs: usize| {
        let evs = drain_events(&rx);
        let updates: Vec<&JobProgress> = evs
            .iter()
            .filter_map(|e| match e {
                BackendEvent::JobProgressUpdated(p) if p.job_id == JobId::new(job_id) => Some(p),
                _ => None,
            })
            .collect();
        assert!(
            (1..=25).contains(&updates.len()),
            "job-{job_id} emitted {} progress events (expected 1..=25)",
            updates.len()
        );
        let terminal = updates.last().expect("terminal progress event");
        assert_eq!(terminal.status, JobStatus::Completed);
        assert_eq!(terminal.output_paths.len(), expected_outputs);
    };

    // 1. Export Master WAV 24-bit PCM
    let master_pcm24_path = tmp.path().join("master_24.wav");
    backend
        .send_command(ProjectCommand::ExportMedia(
            ExportJob::new(
                JobId::new(20),
                ExportFormat::MasterWav {
                    bit_depth: WavBitDepth::Pcm24,
                },
                &master_pcm24_path,
                sr,
                one_bar,
            )
            .expect("job"),
        ))
        .expect("export master pcm24");
    assert_job_progress(20, 1);

    // 2. Export Master WAV 32-bit Float
    let master_f32_path = tmp.path().join("master_32f.wav");
    backend
        .send_command(ProjectCommand::ExportMedia(
            ExportJob::new(
                JobId::new(21),
                ExportFormat::MasterWav {
                    bit_depth: WavBitDepth::Float32,
                },
                &master_f32_path,
                sr,
                one_bar,
            )
            .expect("job"),
        ))
        .expect("export master f32");
    assert_job_progress(21, 1);

    // 3. Export Master FLAC 24-bit lossless
    let master_flac_path = tmp.path().join("master_24.flac");
    backend
        .send_command(ProjectCommand::ExportMedia(
            ExportJob::new(
                JobId::new(22),
                ExportFormat::MasterFlac24,
                &master_flac_path,
                sr,
                one_bar,
            )
            .expect("job"),
        ))
        .expect("export master flac24");
    assert_job_progress(22, 1);

    // 4. Export Multitrack Stems WAV (24-bit PCM & 32-bit Float, include_master_bus: true)
    let stems_pcm24_dir = tmp.path().join("stems_24");
    backend
        .send_command(ProjectCommand::ExportMedia(
            ExportJob::new(
                JobId::new(23),
                ExportFormat::StemsWav {
                    bit_depth: WavBitDepth::Pcm24,
                    include_master_bus: true,
                },
                &stems_pcm24_dir,
                sr,
                one_bar,
            )
            .expect("job"),
        ))
        .expect("export stems pcm24");
    assert_job_progress(23, 4);

    let stems_f32_dir = tmp.path().join("stems_32f");
    backend
        .send_command(ProjectCommand::ExportMedia(
            ExportJob::new(
                JobId::new(24),
                ExportFormat::StemsWav {
                    bit_depth: WavBitDepth::Float32,
                    include_master_bus: true,
                },
                &stems_f32_dir,
                sr,
                one_bar,
            )
            .expect("job"),
        ))
        .expect("export stems f32");
    assert_job_progress(24, 4);

    // Verify deterministic stem filenames & symphonia decode parity (< 1e-6)
    let snap = backend.snapshot();
    assert_eq!(snap.tracks.len(), 4);
    let expected_names: Vec<String> = snap
        .tracks
        .iter()
        .enumerate()
        .map(|(i, t)| format_stem_filename(i + 1, t.name.as_ref()))
        .collect();
    assert_eq!(expected_names[0], "01_boombap_kit.wav");

    let decode = |p: &Path, ext: &str| {
        let bytes = fs::read(p).expect("read artifact");
        decode_audio_bytes_to_planar_f32(bytes, Some(ext), p, None, None)
            .expect("decode via symphonia")
    };

    let m24 = decode(&master_pcm24_path, "wav");
    let m32 = decode(&master_f32_path, "wav");
    let mflac = decode(&master_flac_path, "flac");
    assert_eq!(m24.sample_rate, sr);
    assert_eq!(mflac.sample_rate, sr);
    assert_eq!(m24.planar[0].len(), mflac.planar[0].len());

    // 24-bit FLAC vs 24-bit PCM WAV must match bit-exact (0.0 diff)
    let mut flac_vs_pcm24_diff = 0.0_f32;
    for ch in 0..2 {
        for i in 0..m24.planar[ch].len() {
            flac_vs_pcm24_diff =
                flac_vs_pcm24_diff.max((m24.planar[ch][i] - mflac.planar[ch][i]).abs());
        }
    }
    assert!(
        flac_vs_pcm24_diff < 1e-6,
        "24-bit FLAC vs 24-bit WAV diff must be < 1e-6, got {flac_vs_pcm24_diff}"
    );

    // Sum 4 stems (both 24-bit PCM and 32-bit Float) vs respective Master WAV -> max_abs_diff < 1e-6
    for (dir, master_dec, label) in [
        (&stems_pcm24_dir, &m24, "24-bit PCM"),
        (&stems_f32_dir, &m32, "32-bit Float"),
    ] {
        let stem_decs: Vec<_> = expected_names
            .iter()
            .map(|name| decode(&dir.join(name), "wav"))
            .collect();
        let frames = master_dec.planar[0].len();
        let mut max_diff = 0.0_f32;
        for ch in 0..2 {
            for i in 0..frames {
                let sum: f32 = stem_decs.iter().map(|s| s.planar[ch][i]).sum();
                max_diff = max_diff.max((sum - master_dec.planar[ch][i]).abs());
            }
        }
        assert!(
            max_diff < 1e-6,
            "{label} 4-track stem sum vs master diff must be < 1e-6, got {max_diff}"
        );
    }
}

#[test]
fn concurrent_cancel_job_aborts_export_without_writing_partial_file() {
    let tmp = TempDirGuard::new("cancel_export");
    let sr = 48_000;
    let demo_state = build_demo_core_rack_session(sr).expect("demo session");
    let barrier = Arc::new(Barrier::new(2));
    let bridge = Arc::new(TestOfflineEngineBridge::with_cancel_barrier(
        sr,
        Arc::clone(&barrier),
    ));
    let backend = SessionBackend::with_engine_bridge(demo_state, bridge);
    let rx = backend.subscribe_events();
    let _ = drain_events(&rx);

    let cancel_out_path = tmp.path().join("cancelled_mix.wav");
    let export_job = ExportJob::new(
        JobId::new(77),
        ExportFormat::MasterWav {
            bit_depth: WavBitDepth::Pcm24,
        },
        &cancel_out_path,
        sr,
        Some(ExportBarRange::new(1, 5).expect("4 bars")),
    )
    .expect("job");

    let backend_worker = backend.clone();
    let worker = std::thread::spawn(move || {
        backend_worker.send_command(ProjectCommand::ExportMedia(export_job))
    });

    // Wait until export has entered the offline render loop (off `self.inner` mutex).
    barrier.wait();
    // Dispatch CancelJob concurrently while ExportMedia is running.
    backend
        .send_command(ProjectCommand::CancelJob {
            job_id: JobId::new(77),
        })
        .expect("cancel job");
    // Release render loop so it observes cancel_flag immediately.
    barrier.wait();

    let worker_res = worker.join().expect("join export worker");
    assert!(
        worker_res.is_ok(),
        "cancelled export should settle cleanly: {worker_res:?}"
    );
    assert!(
        !cancel_out_path.exists(),
        "cancelled export must NOT write partial output file"
    );

    let events = drain_events(&rx);
    let terminal = events
        .iter()
        .filter_map(|e| match e {
            BackendEvent::JobProgressUpdated(p) if p.job_id == JobId::new(77) => Some(p),
            _ => None,
        })
        .next_back()
        .expect("terminal cancelled event");
    assert_eq!(terminal.status, JobStatus::Cancelled);
}

#[test]
fn upsert_and_remove_audio_clip_support_undo_redo_and_ab_preview_isolation() {
    let backend = SessionBackend::new(SessionState::default());
    let audio_id = TrackId::new("trk_vox").expect("id");
    let midi_id = TrackId::new("trk_keys").expect("id");

    backend
        .send_command(ProjectCommand::AddTrack {
            track_id: audio_id.clone(),
            name: "Vocals".to_owned(),
            kind: TrackKind::Audio,
            register_hint: None,
        })
        .expect("add audio track");
    backend
        .send_command(ProjectCommand::AddTrack {
            track_id: midi_id.clone(),
            name: "Keys".to_owned(),
            kind: TrackKind::Midi,
            register_hint: None,
        })
        .expect("add midi track");

    let asset_id = AssetId::new(format!("sha256-{}", "a".repeat(64))).expect("asset id");
    let buf = Arc::new(DecodedAudioBuffer::new_mono(48_000, vec![0.25_f32; 4_800]).expect("mono"));
    let wf = Arc::new(
        WaveformMipmap::from_planar_f32(asset_id.clone(), 48_000, &buf.left, None).expect("wf"),
    );
    let clip = AudioClipSnapshot::new(
        ClipId::new("clip_vox_1").expect("clip id"),
        "Chorus Take 1",
        asset_id,
        Tick::ZERO,
        4_800,
        0,
        48_000,
        -2.5,
        120,
        240,
    )
    .expect("clip")
    .with_audio_buffer(buf)
    .with_waveform(wf);

    // Reject audio clip on MIDI track
    let wrong_kind = backend.send_command(ProjectCommand::UpsertAudioClip {
        track_id: midi_id,
        clip: clip.clone(),
    });
    assert!(matches!(
        wrong_kind,
        Err(ProtocolError::Format(
            FormatError::NonAudioTrackClips { .. }
        ))
    ));

    // Upsert on Audio track -> Undo -> Redo
    backend
        .send_command(ProjectCommand::UpsertAudioClip {
            track_id: audio_id.clone(),
            clip: clip.clone(),
        })
        .expect("upsert audio clip");
    assert_eq!(backend.snapshot().tracks[0].audio_clips.len(), 1);

    backend
        .send_command(ProjectCommand::Undo)
        .expect("undo upsert");
    assert_eq!(backend.snapshot().tracks[0].audio_clips.len(), 0);
    backend
        .send_command(ProjectCommand::Redo)
        .expect("redo upsert");
    assert_eq!(backend.snapshot().tracks[0].audio_clips.len(), 1);

    // A/B Preview isolation for RemoveAudioClip
    backend
        .send_command(ProjectCommand::BeginPreview {
            summary: "Mute vocal clip preview".to_owned(),
        })
        .expect("begin preview");
    backend
        .send_command(ProjectCommand::RemoveAudioClip {
            track_id: audio_id.clone(),
            clip_id: clip.id.clone(),
        })
        .expect("remove in preview");
    assert_eq!(backend.snapshot().tracks[0].audio_clips.len(), 0);
    // Undo must be rejected while preview is pending
    assert!(backend.send_command(ProjectCommand::Undo).is_err());

    backend
        .send_command(ProjectCommand::SetAbSlot(AbSlot::OriginalA))
        .expect("switch A");
    assert_eq!(backend.snapshot().tracks[0].audio_clips.len(), 1);

    backend
        .send_command(ProjectCommand::RevertPreview)
        .expect("revert preview");
    assert_eq!(backend.snapshot().tracks[0].audio_clips.len(), 1);

    // Confirm MIDI track cannot receive audio ImportMedia & audio track cannot receive MIDI ImportMedia
    let bad_audio = ImportJob::new(
        JobId::new(90),
        PathBuf::from("/tmp/nonexistent.wav"),
        Some(TrackId::new("trk_keys").expect("id")),
        Tick::ZERO,
    )
    .expect("job");
    assert!(matches!(
        backend.send_command(ProjectCommand::ImportMedia(bad_audio)),
        Err(ProtocolError::Format(
            FormatError::NonAudioTrackClips { .. }
        ))
    ));

    let bad_midi = ImportJob::new(
        JobId::new(91),
        PathBuf::from("/tmp/nonexistent.mid"),
        Some(audio_id),
        Tick::ZERO,
    )
    .expect("job");
    assert!(matches!(
        backend.send_command(ProjectCommand::ImportMedia(bad_midi)),
        Err(ProtocolError::Format(FormatError::NonMidiTrackClips { .. }))
    ));
}

#[test]
fn late_cancel_job_after_export_and_import_completion_is_benign_noop() {
    let tmp = TempDirGuard::new("late_cancel_noop");
    let sr = 48_000;
    let demo_state = build_demo_core_rack_session(sr).expect("demo session");
    let bridge = Arc::new(TestOfflineEngineBridge::new(sr));
    let backend = SessionBackend::with_engine_bridge(demo_state, bridge);
    let rx = backend.subscribe_events();
    let _ = drain_events(&rx);

    // JobId(0) remains rejected with InvalidJobSpec.
    assert!(matches!(
        backend.send_command(ProjectCommand::CancelJob {
            job_id: JobId::new(0),
        }),
        Err(ProtocolError::Format(FormatError::InvalidJobSpec(_)))
    ));

    // Unknown/never-started job ID is a benign no-op with zero synthetic events.
    backend
        .send_command(ProjectCommand::CancelJob {
            job_id: JobId::new(999),
        })
        .expect("unknown cancel is benign no-op");
    assert!(
        drain_events(&rx)
            .iter()
            .all(|e| !matches!(e, BackendEvent::JobProgressUpdated(_))),
        "unknown CancelJob must not fabricate JobProgressUpdated events"
    );

    // 1. Complete an audio ImportMedia job, then send a late CancelJob for the same JobId.
    let wav_buf = synth_stereo_offline_buf(sr, 4_800, 220.0, 330.0, 0.4);
    let wav_bytes = encode_wav_stereo(&wav_buf, WavBitDepth::Pcm24).expect("encode wav");
    let wav_path = tmp.path().join("late_cancel_src.wav");
    fs::write(&wav_path, &wav_bytes).expect("write wav");

    let import_job_id = JobId::new(101);
    let import_job =
        ImportJob::new(import_job_id, &wav_path, None, Tick::ZERO).expect("import job");
    backend
        .send_command(ProjectCommand::ImportMedia(import_job))
        .expect("import succeeds");
    assert_eq!(backend.active_job_count(), 0);

    let import_events = drain_events(&rx);
    let import_terminal = import_events
        .iter()
        .filter_map(|e| match e {
            BackendEvent::JobProgressUpdated(p) if p.job_id == import_job_id => Some(p),
            _ => None,
        })
        .next_back()
        .expect("import terminal progress");
    assert_eq!(import_terminal.kind, JobKind::Import);
    assert_eq!(import_terminal.status, JobStatus::Completed);

    backend
        .send_command(ProjectCommand::CancelJob {
            job_id: import_job_id,
        })
        .expect("late cancel after import completion is benign no-op");
    let post_import_cancel_events = drain_events(&rx);
    assert!(
        post_import_cancel_events
            .iter()
            .all(|e| !matches!(e, BackendEvent::JobProgressUpdated(_))),
        "late CancelJob after ImportMedia completion must emit zero extra JobProgressUpdated events, got: {post_import_cancel_events:?}"
    );

    // 2. Complete an ExportMedia job, then send a late CancelJob for the same JobId.
    let export_path = tmp.path().join("late_cancel_export.wav");
    let export_job_id = JobId::new(102);
    let export_job = ExportJob::new(
        export_job_id,
        ExportFormat::MasterWav {
            bit_depth: WavBitDepth::Pcm24,
        },
        &export_path,
        sr,
        Some(ExportBarRange::new(1, 2).expect("bar 1..2")),
    )
    .expect("export job");
    backend
        .send_command(ProjectCommand::ExportMedia(export_job))
        .expect("export succeeds");
    assert_eq!(backend.active_job_count(), 0);

    let export_events = drain_events(&rx);
    let export_terminal = export_events
        .iter()
        .filter_map(|e| match e {
            BackendEvent::JobProgressUpdated(p) if p.job_id == export_job_id => Some(p),
            _ => None,
        })
        .next_back()
        .expect("export terminal progress");
    assert_eq!(export_terminal.kind, JobKind::Export);
    assert_eq!(export_terminal.status, JobStatus::Completed);

    backend
        .send_command(ProjectCommand::CancelJob {
            job_id: export_job_id,
        })
        .expect("late cancel after export completion is benign no-op");
    let post_export_cancel_events = drain_events(&rx);
    assert!(
        post_export_cancel_events
            .iter()
            .all(|e| !matches!(e, BackendEvent::JobProgressUpdated(_))),
        "late CancelJob after ExportMedia completion must emit zero extra JobProgressUpdated events, got: {post_export_cancel_events:?}"
    );
}

#[test]
fn failing_audio_import_unregisters_active_job_and_emits_terminal_failed() {
    let tmp = TempDirGuard::new("failing_audio_import");
    let sr = 48_000;
    let backend = SessionBackend::new(SessionState::default());

    let midi_track_id = TrackId::new("trk_midi_only").expect("midi id");
    let audio_track_id = TrackId::new("trk_audio_target").expect("audio id");
    backend
        .send_command(ProjectCommand::AddTrack {
            track_id: midi_track_id.clone(),
            name: "Synth".to_owned(),
            kind: TrackKind::Midi,
            register_hint: None,
        })
        .expect("add midi track");
    backend
        .send_command(ProjectCommand::AddTrack {
            track_id: audio_track_id.clone(),
            name: "Audio".to_owned(),
            kind: TrackKind::Audio,
            register_hint: None,
        })
        .expect("add audio track");

    // Persist project so `SessionStore::project_path` is set and `persist_audio_asset_to_project` runs.
    let proj_dir = tmp.path().join("fail_import.isor");
    backend
        .send_command(ProjectCommand::SaveProject {
            path: proj_dir.clone(),
        })
        .expect("save project");

    let wav_buf = synth_stereo_offline_buf(sr, 4_800, 330.0, 440.0, 0.5);
    let wav_bytes = encode_wav_stereo(&wav_buf, WavBitDepth::Pcm24).expect("encode wav");
    let wav_path = tmp.path().join("valid_take.wav");
    fs::write(&wav_path, &wav_bytes).expect("write wav");

    let rx = backend.subscribe_events();
    let _ = drain_events(&rx);

    let assert_terminal_failed = |job_id: JobId, expected_kind: JobKind| {
        let events = drain_events(&rx);
        let terminal = events
            .iter()
            .filter_map(|e| match e {
                BackendEvent::JobProgressUpdated(p) if p.job_id == job_id => Some(p),
                _ => None,
            })
            .next_back()
            .expect("terminal JobProgressUpdated event must be emitted on failure");
        assert_eq!(terminal.kind, expected_kind);
        assert_eq!(terminal.status, JobStatus::Failed);
        assert_eq!(terminal.stage, JobStage::Failed);
        assert_eq!(
            backend.active_job_count(),
            0,
            "failed job {job_id} must be unregistered from active_jobs"
        );
    };

    // (a) Audio import targeting a MIDI track fails cleanly with terminal Failed event & unregistered job.
    let midi_target_job =
        ImportJob::new(JobId::new(201), &wav_path, Some(midi_track_id), Tick::ZERO).expect("job");
    assert!(matches!(
        backend.send_command(ProjectCommand::ImportMedia(midi_target_job)),
        Err(ProtocolError::Format(
            FormatError::NonAudioTrackClips { .. }
        ))
    ));
    assert_terminal_failed(JobId::new(201), JobKind::Import);

    // (b) Audio import targeting a nonexistent TrackId fails cleanly with terminal Failed event.
    let missing_track_id = TrackId::new("trk_nonexistent").expect("missing id");
    let missing_target_job = ImportJob::new(
        JobId::new(202),
        &wav_path,
        Some(missing_track_id),
        Tick::ZERO,
    )
    .expect("job");
    assert!(matches!(
        backend.send_command(ProjectCommand::ImportMedia(missing_target_job)),
        Err(ProtocolError::NotFound {
            kind: "TrackId",
            ..
        })
    ));
    assert_terminal_failed(JobId::new(202), JobKind::Import);

    // (c) Corrupt `assets/manifest.toml` fails inside `persist_audio_asset_to_project` after decode/mipmap.
    let manifest_path = proj_dir.join(ASSETS_DIR).join(ASSETS_MANIFEST_FILE);
    fs::write(&manifest_path, "[[[corrupt manifest toml").expect("corrupt manifest");
    let corrupt_manifest_job = ImportJob::new(
        JobId::new(203),
        &wav_path,
        Some(audio_track_id.clone()),
        Tick::ZERO,
    )
    .expect("job");
    assert!(matches!(
        backend.send_command(ProjectCommand::ImportMedia(corrupt_manifest_job)),
        Err(ProtocolError::Persistence(_))
    ));
    assert_terminal_failed(JobId::new(203), JobKind::Import);

    // (d) Obstructed/unwritable `assets/` directory fails I/O inside `persist_audio_asset_to_project`.
    let assets_path = proj_dir.join(ASSETS_DIR);
    fs::remove_dir_all(&assets_path).expect("remove assets dir");
    fs::write(&assets_path, b"not a directory").expect("obstruct assets dir with file");
    let unwritable_assets_job = ImportJob::new(
        JobId::new(204),
        &wav_path,
        Some(audio_track_id.clone()),
        Tick::ZERO,
    )
    .expect("job");
    assert!(matches!(
        backend.send_command(ProjectCommand::ImportMedia(unwritable_assets_job)),
        Err(ProtocolError::Persistence(_))
    ));
    assert_terminal_failed(JobId::new(204), JobKind::Import);

    // (e) Repair `assets/` and verify the failed JobId(203) was truly unregistered and can be reused cleanly.
    fs::remove_file(&assets_path).expect("remove obstructing file");
    let retry_job = ImportJob::new(JobId::new(203), &wav_path, Some(audio_track_id), Tick::ZERO)
        .expect("retry job");
    backend
        .send_command(ProjectCommand::ImportMedia(retry_job))
        .expect("reusing previously failed JobId succeeds when active_jobs has zero leak");
    assert_eq!(backend.active_job_count(), 0);
    let retry_events = drain_events(&rx);
    let retry_terminal = retry_events
        .iter()
        .filter_map(|e| match e {
            BackendEvent::JobProgressUpdated(p) if p.job_id == JobId::new(203) => Some(p),
            _ => None,
        })
        .next_back()
        .expect("retry terminal event");
    assert_eq!(retry_terminal.status, JobStatus::Completed);

    // (f) Failing ExportMedia (no EngineBridge attached) also unregisters active_jobs and emits Failed.
    let export_out = tmp.path().join("no_bridge.wav");
    let fail_export = ExportJob::new(
        JobId::new(205),
        ExportFormat::MasterWav {
            bit_depth: WavBitDepth::Pcm24,
        },
        &export_out,
        sr,
        None,
    )
    .expect("export job");
    assert!(matches!(
        backend.send_command(ProjectCommand::ExportMedia(fail_export)),
        Err(ProtocolError::BackendUnavailable(_))
    ));
    assert_terminal_failed(JobId::new(205), JobKind::Export);
}
