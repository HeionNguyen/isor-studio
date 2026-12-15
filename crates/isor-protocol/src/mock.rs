use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use isor_core::{
    AssetId, ClipId, DEFAULT_SAMPLE_RATE, MAX_BPM, MAX_SAMPLE_RATE, MIN_BPM, MIN_SAMPLE_RATE,
    NoteId, Pitch, RevisionId, TempoMap, Tick, TimeSignature, TrackId,
};

use crate::StudioBackendHandle;
use crate::catalog::{
    CatalogIndexStatus, DRUM_PAD_COUNT, DrumPadBinding, SampleAuditionState, SampleCatalogQuery,
    SampleCatalogState, SampleCategory, SampleFolderSpec, SampleSearchResponse,
};
use crate::commands::{
    BackendEvent, CrewChatRequest, CrewRole, DEFAULT_EVENT_CHANNEL_CAPACITY,
    DEFAULT_MAX_UNDO_DEPTH, ProjectCommand, ProtocolError, TurnId,
};
use crate::crew::{AcpHarnessKind, CrewTurnEvent, QuickChoiceReply};
use crate::format::{
    FormatError, MAX_CEILING_DBTP, MAX_GAIN_DB, MAX_HPF_HZ, MAX_MACRO_SLOTS, MIN_CEILING_DBTP,
    MIN_GAIN_DB, MIN_HPF_HZ, RACKS_DIR, round_bpm, round_db_f32, round_norm_f64,
    validate_f32_range, validate_f64_range,
};
use crate::mcp::{AcousticMetricsReport, ActionPill, QuickChoicePrompt, SampleMatch};
use crate::media::{
    AudioClipSnapshot, DecodedAudioBuffer, ExportFormat, ExportJob, ImportJob, ImportMediaKind,
    JobId, JobKind, JobProgress, JobStage, JobStatus, WaveformMipmap, format_stem_filename,
};
use crate::midi::{LiveMidiMessage, LiveMidiRecord};
use crate::rack::{
    CoreInstrumentKind, CoreRackSpec, DEFAULT_CORE_MACRO_LABELS, MAX_RACK_PARAM_VALUE,
    MIN_RACK_PARAM_VALUE, MacroBinding, MacroTargetDevice, MacroTargetRef, RackFxSpec,
    RackInstrumentKind,
};
use crate::score::{
    CompiledMidiClip, CompiledMidiNote, GridResolution, HumanizeSpec, ISOR_SCORE_V1_HEADER,
    MAX_MIDI_VELOCITY, MIN_MIDI_VELOCITY, ScoreClipMode, ScoreDiagnostic, ScoreDiagnosticKind,
    ScoreDiagnosticSeverity, ScoreSpan,
};
use crate::snapshot::{
    AbSlot, ChordEvent, LoopRange, MasterBusSnapshot, MusicalDiffSummary, PreviewAcousticUpdate,
    SessionViewSnapshot, SongSection, TrackKind, TrackSnapshot, TransportMeta,
    topological_sidechain_order,
};
use crate::telemetry::{
    AtomicTelemetryBank, EngineTelemetrySnapshot, MAX_TELEMETRY_TRACKS, RealtimeTelemetryReader,
    StereoPeakRms,
};

/// Maximum pre-allocated meter slots in [`MockTelemetry`] (zero-alloc, wait-free atomic reads).
pub const MOCK_MAX_TRACK_METERS: usize = MAX_TELEMETRY_TRACKS;

/// Deterministic lock-free [`RealtimeTelemetryReader`] implementation for headless `#[gpui::test]` suites.
#[derive(Debug)]
pub struct MockTelemetry {
    bank: AtomicTelemetryBank,
}

impl MockTelemetry {
    #[must_use]
    pub fn new(sample_rate: u32) -> Self {
        Self {
            bank: AtomicTelemetryBank::new(sample_rate),
        }
    }

    pub fn set_playhead_samples(&self, samples: u64) {
        self.bank.set_playhead_samples(samples);
    }

    pub fn set_sample_rate(&self, sample_rate: u32) {
        self.bank.set_sample_rate(sample_rate);
    }

    pub fn set_rt_playing(&self, playing: bool) {
        self.bank.set_rt_playing(playing);
    }

    pub fn set_rt_cpu_load_permille(&self, permille: u16) {
        self.bank.set_rt_cpu_load_permille(permille);
    }

    pub fn set_master_meter(&self, meter: StereoPeakRms) {
        self.bank.set_master_meter(meter);
    }

    pub fn set_track_meter(&self, index: usize, meter: StereoPeakRms) {
        self.bank.set_track_meter(index, meter);
    }

    pub fn set_track_meters(&self, meters: &[StereoPeakRms]) {
        self.bank.set_track_meters(meters);
    }

    pub fn record_midi_message(&self, message: LiveMidiMessage) {
        self.bank.record_midi_message(message);
    }

    pub fn set_midi_in_active(&self, active: bool) {
        self.bank.set_midi_in_active(active);
    }

    pub fn clear_midi_activity(&self) {
        self.bank.clear_midi_activity();
    }

    pub fn increment_xrun_count(&self) {
        self.bank.increment_xrun_count();
    }

    pub fn set_xrun_count(&self, count: u32) {
        self.bank.set_xrun_count(count);
    }

    #[must_use]
    pub fn active_live_note_count(&self) -> u32 {
        self.bank.active_live_note_count()
    }
}

impl Default for MockTelemetry {
    fn default() -> Self {
        Self::new(DEFAULT_SAMPLE_RATE)
    }
}

impl RealtimeTelemetryReader for MockTelemetry {
    fn playhead_samples(&self) -> u64 {
        self.bank.playhead_samples()
    }

    fn sample_rate(&self) -> u32 {
        self.bank.sample_rate()
    }

    fn read_track_meters(&self, out: &mut [StereoPeakRms]) {
        self.bank.read_track_meters(out);
    }

    fn rt_cpu_load_permille(&self) -> u16 {
        self.bank.rt_cpu_load_permille()
    }

    fn master_meter(&self) -> StereoPeakRms {
        self.bank.master_meter()
    }

    fn is_rt_playing(&self) -> bool {
        self.bank.is_rt_playing()
    }

    fn midi_in_active(&self) -> bool {
        self.bank.midi_in_active()
    }

    fn midi_in_event_count(&self) -> u64 {
        self.bank.midi_in_event_count()
    }

    fn last_midi_message(&self) -> Option<LiveMidiMessage> {
        self.bank.last_midi_message()
    }

    fn xrun_count(&self) -> u32 {
        self.bank.xrun_count()
    }

    fn snapshot(&self) -> EngineTelemetrySnapshot {
        self.bank.snapshot()
    }
}

#[derive(Clone)]
struct MockDocState {
    title: Arc<str>,
    bpm: f64,
    time_signature: TimeSignature,
    ppq: u32,
    scale: isor_core::Scale,
    master: MasterBusSnapshot,
    sections: Arc<[SongSection]>,
    chords: Arc<[ChordEvent]>,
    tracks: Arc<[Arc<TrackSnapshot>]>,
}

impl MockDocState {
    fn from_snapshot(snap: &SessionViewSnapshot) -> Self {
        Self {
            title: Arc::clone(&snap.transport.title),
            bpm: snap.transport.bpm,
            time_signature: snap.transport.time_signature,
            ppq: snap.transport.ppq,
            scale: snap.transport.scale,
            master: snap.master,
            sections: Arc::clone(&snap.sections),
            chords: Arc::clone(&snap.chords),
            tracks: Arc::clone(&snap.tracks),
        }
    }
}

enum PendingMockJob {
    Import(ImportJob),
    Export(ExportJob),
}

struct MockPreviewState {
    doc: MockDocState,
    summary: Arc<str>,
    base_revision: RevisionId,
    acoustic: PreviewAcousticUpdate,
}

struct MockInner {
    revision_id: RevisionId,
    is_playing: bool,
    loop_range: Option<LoopRange>,
    active_ab_slot: AbSlot,
    base_doc: MockDocState,
    preview_doc: Option<MockPreviewState>,
    undo_stack: VecDeque<MockDocState>,
    redo_stack: Vec<MockDocState>,
    commands: Vec<ProjectCommand>,
    live_midi_records: Vec<LiveMidiRecord>,
    chat_requests: Vec<(TurnId, CrewChatRequest)>,
    action_pills: Vec<ActionPill>,
    quick_choices: Vec<QuickChoicePrompt>,
    selected_harness: AcpHarnessKind,
    quick_choice_replies: Vec<QuickChoiceReply>,
    cancelled_turns: Vec<Option<TurnId>>,
    crew_turn_events: Vec<CrewTurnEvent>,
    manual_job_stepping: bool,
    import_jobs: Vec<ImportJob>,
    export_jobs: Vec<ExportJob>,
    cancelled_jobs: Vec<JobId>,
    pending_jobs: BTreeMap<JobId, PendingMockJob>,
    sample_folders: Vec<SampleFolderSpec>,
    catalog_status: CatalogIndexStatus,
    mock_samples: Vec<SampleMatch>,
    audition_state: SampleAuditionState,
    next_folder_seq: u64,
    subscribers: Vec<async_channel::Sender<BackendEvent>>,
    event_capacity: usize,
}

impl MockInner {
    fn active_doc(&self) -> &MockDocState {
        if self.active_ab_slot == AbSlot::PreviewB
            && let Some(ref preview) = self.preview_doc
        {
            return &preview.doc;
        }
        &self.base_doc
    }

    fn build_snapshot(&self) -> SessionViewSnapshot {
        let doc = self.active_doc();
        let pending_diff = self.preview_doc.as_ref().map(|preview| {
            Arc::new(MusicalDiffSummary {
                base_revision: preview.base_revision,
                preview_revision: self.revision_id,
                summary: Arc::clone(&preview.summary),
                integrated_lufs: preview.acoustic.integrated_lufs,
                true_peak_dbtp: preview.acoustic.true_peak_dbtp,
                clipped_samples: preview.acoustic.clipped_samples,
                base_integrated_lufs: preview.acoustic.base_integrated_lufs,
                base_true_peak_dbtp: preview.acoustic.base_true_peak_dbtp,
                low_end_masking_count: preview.acoustic.low_end_masking_count,
                low_end_masking_summary: preview.acoustic.low_end_masking_summary.clone(),
                clipping_tracks: preview.acoustic.clipping_tracks.clone(),
                masking_tracks: preview.acoustic.masking_tracks.clone(),
            })
        });
        let has_pending_preview = self.preview_doc.is_some();
        SessionViewSnapshot {
            revision_id: self.revision_id,
            active_ab_slot: self.active_ab_slot,
            has_pending_preview,
            can_undo: !has_pending_preview && !self.undo_stack.is_empty(),
            can_redo: !has_pending_preview && !self.redo_stack.is_empty(),
            transport: TransportMeta {
                title: Arc::clone(&doc.title),
                bpm: doc.bpm,
                time_signature: doc.time_signature,
                ppq: doc.ppq,
                scale: doc.scale,
                is_playing: self.is_playing,
                loop_range: self.loop_range,
            },
            master: doc.master,
            sections: Arc::clone(&doc.sections),
            chords: Arc::clone(&doc.chords),
            tracks: Arc::clone(&doc.tracks),
            pending_diff,
        }
    }

    fn record_undo(&mut self) {
        if self.undo_stack.len() >= DEFAULT_MAX_UNDO_DEPTH {
            let _ = self.undo_stack.pop_front();
        }
        self.undo_stack.push_back(self.base_doc.clone());
        self.redo_stack.clear();
    }

    fn mutate_target_doc<F>(&mut self, f: F) -> Result<(), ProtocolError>
    where
        F: FnOnce(&mut MockDocState) -> Result<(), ProtocolError>,
    {
        if self.active_ab_slot == AbSlot::PreviewB
            && let Some(ref mut preview) = self.preview_doc
        {
            let mut next = preview.doc.clone();
            f(&mut next)?;
            preview.doc = next;
            return Ok(());
        }
        let mut next = self.base_doc.clone();
        f(&mut next)?;
        self.record_undo();
        self.base_doc = next;
        Ok(())
    }
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn validate_non_overlapping(sections: &[SongSection]) -> Result<(), ProtocolError> {
    for pair in sections.windows(2) {
        if pair[0].end_bar_exclusive() > u64::from(pair[1].bar_start) {
            return Err(ProtocolError::Format(FormatError::OverlappingSections {
                first: pair[0].id.to_string(),
                second: pair[1].id.to_string(),
                bar: pair[1].bar_start,
            }));
        }
    }
    Ok(())
}

fn validate_non_overlapping_clips(
    track_id: &TrackId,
    clips: &[Arc<CompiledMidiClip>],
) -> Result<(), ProtocolError> {
    for pair in clips.windows(2) {
        if pair[0].end_bar_exclusive() > u64::from(pair[1].bar_start) {
            return Err(ProtocolError::Format(FormatError::OverlappingClips {
                track_id: track_id.to_string(),
                first: pair[0].id.to_string(),
                second: pair[1].id.to_string(),
                bar: pair[1].bar_start,
            }));
        }
    }
    Ok(())
}

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

fn synthesize_mock_asset_id(job_id: JobId, source_path: &Path) -> Result<AssetId, ProtocolError> {
    let mut h0: u64 = 0x243F_6A88_85A3_08D3 ^ job_id.as_u64();
    let mut h1: u64 = 0x1319_8A2E_0370_7344;
    let mut h2: u64 = 0xA409_3822_299F_31D0;
    let mut h3: u64 = 0x082E_FA98_EC4E_6C89;
    for byte in source_path.to_string_lossy().as_bytes() {
        h0 = splitmix64(h0 ^ u64::from(*byte));
        h1 = splitmix64(h1.wrapping_add(h0));
        h2 = splitmix64(h2 ^ h1);
        h3 = splitmix64(h3.wrapping_add(h2));
    }
    let raw = format!("sha256-{h0:016x}{h1:016x}{h2:016x}{h3:016x}");
    Ok(AssetId::new(raw)?)
}

fn file_stem_or_default(path: &Path, fallback: &str) -> String {
    let candidate = path
        .file_stem()
        .and_then(|s| s.to_str())
        .map(str::trim)
        .unwrap_or("");
    if candidate.is_empty() {
        fallback.to_owned()
    } else {
        candidate.to_owned()
    }
}

fn allocate_unique_track_id(
    tracks: &[Arc<TrackSnapshot>],
    base: &str,
) -> Result<TrackId, ProtocolError> {
    let mut candidate = base.to_owned();
    let mut suffix = 2_u32;
    while tracks.iter().any(|t| t.id.as_str() == candidate) {
        candidate = format!("{base}_{suffix}");
        suffix = suffix.saturating_add(1);
    }
    Ok(TrackId::new(candidate)?)
}

fn allocate_unique_audio_clip_id(
    clips: &[Arc<AudioClipSnapshot>],
    base: &str,
) -> Result<ClipId, ProtocolError> {
    let mut candidate = base.to_owned();
    let mut suffix = 2_u32;
    while clips.iter().any(|c| c.id.as_str() == candidate) {
        candidate = format!("{base}_{suffix}");
        suffix = suffix.saturating_add(1);
    }
    Ok(ClipId::new(candidate)?)
}

fn allocate_unique_midi_clip_id(
    clips: &[Arc<CompiledMidiClip>],
    base: &str,
) -> Result<ClipId, ProtocolError> {
    let mut candidate = base.to_owned();
    let mut suffix = 2_u32;
    while clips.iter().any(|c| c.id.as_str() == candidate) {
        candidate = format!("{base}_{suffix}");
        suffix = suffix.saturating_add(1);
    }
    Ok(ClipId::new(candidate)?)
}

fn mock_export_output_paths(doc: &MockDocState, job: &ExportJob) -> Vec<PathBuf> {
    match job.format {
        ExportFormat::MasterWav { .. }
        | ExportFormat::MasterFlac24
        | ExportFormat::StandardMidiFormat1 => vec![job.output_path.clone()],
        ExportFormat::StemsWav { .. } => {
            if doc.tracks.is_empty() {
                vec![job.output_path.join(format_stem_filename(1, "master"))]
            } else {
                doc.tracks
                    .iter()
                    .enumerate()
                    .map(|(idx, trk)| {
                        job.output_path
                            .join(format_stem_filename(idx + 1, trk.name.as_ref()))
                    })
                    .collect()
            }
        }
    }
}

fn validate_import_target_track(
    doc: &MockDocState,
    job: &ImportJob,
    media_kind: ImportMediaKind,
) -> Result<(), ProtocolError> {
    if let Some(ref target_id) = job.target_track_id {
        let trk = doc
            .tracks
            .iter()
            .find(|t| t.id == *target_id)
            .ok_or_else(|| ProtocolError::NotFound {
                kind: "TrackId",
                id: target_id.to_string(),
            })?;
        if media_kind.is_audio() && trk.kind != TrackKind::Audio {
            return Err(ProtocolError::Format(FormatError::NonAudioTrackClips {
                track_id: target_id.to_string(),
                kind: trk.kind,
            }));
        }
        if media_kind.is_midi() && trk.kind != TrackKind::Midi {
            return Err(ProtocolError::Format(FormatError::NonMidiTrackClips {
                track_id: target_id.to_string(),
                kind: trk.kind,
            }));
        }
    }
    Ok(())
}

fn apply_mock_import_to_doc(
    doc: &mut MockDocState,
    job: &ImportJob,
    media_kind: ImportMediaKind,
    sample_rate: u32,
) -> Result<(), ProtocolError> {
    validate_import_target_track(doc, job, media_kind)?;
    let safe_sr = sample_rate.clamp(MIN_SAMPLE_RATE, MAX_SAMPLE_RATE);
    let tempo_map = TempoMap::new(doc.bpm, doc.time_signature, doc.ppq, safe_sr)?;
    let clip_label = file_stem_or_default(&job.source_path, "Imported Media");

    if media_kind.is_audio() {
        let asset_id = synthesize_mock_asset_id(job.job_id, &job.source_path)?;
        let bar_ticks = doc.time_signature.ticks_per_bar(doc.ppq);
        let frame_count = tempo_map
            .tick_to_sample(Tick::new(bar_ticks))
            .as_u64()
            .clamp(256, u64::from(safe_sr).saturating_mul(8)) as usize;
        let mut left = Vec::with_capacity(frame_count);
        let mut right = Vec::with_capacity(frame_count);
        let sr_f = f64::from(safe_sr);
        let denom = frame_count.max(1) as f64;
        for idx in 0..frame_count {
            let t = idx as f64 / sr_f;
            let env = (1.0 - (idx as f64 / denom) * 0.35) as f32;
            left.push(((std::f64::consts::TAU * 220.0 * t).sin() as f32) * 0.65 * env);
            right.push(((std::f64::consts::TAU * 330.0 * t).sin() as f32) * 0.55 * env);
        }
        let waveform = Arc::new(WaveformMipmap::from_planar_f32(
            asset_id.clone(),
            safe_sr,
            &left,
            Some(&right),
        )?);
        let audio_buffer = Arc::new(DecodedAudioBuffer::new_stereo(safe_sr, left, right)?);

        let mut track_list = doc.tracks.to_vec();
        let target_idx = match job.target_track_id {
            Some(ref tid) => track_list
                .iter()
                .position(|t| t.id == *tid)
                .ok_or_else(|| ProtocolError::NotFound {
                    kind: "TrackId",
                    id: tid.to_string(),
                })?,
            None => {
                let new_id = allocate_unique_track_id(
                    &track_list,
                    &format!("trk_audio_import_{}", job.job_id.as_u64()),
                )?;
                let new_track = TrackSnapshot::new(new_id, clip_label.as_str(), TrackKind::Audio)?;
                track_list.push(Arc::new(new_track));
                track_list.len() - 1
            }
        };

        let clip_id = allocate_unique_audio_clip_id(
            &track_list[target_idx].audio_clips,
            &format!("clip_audio_{}", job.job_id.as_u64()),
        )?;
        let clip = AudioClipSnapshot::new(
            clip_id,
            clip_label.as_str(),
            asset_id,
            job.place_at_tick,
            frame_count as u64,
            0,
            safe_sr,
            0.0,
            0,
            0,
        )?
        .with_waveform(waveform)
        .with_audio_buffer(audio_buffer);

        let mut next_clips = track_list[target_idx].audio_clips.to_vec();
        next_clips.push(Arc::new(clip));
        next_clips.sort_by(|a, b| {
            a.start_tick
                .cmp(&b.start_tick)
                .then_with(|| a.id.cmp(&b.id))
        });
        let mut updated_track = (*track_list[target_idx]).clone();
        updated_track.audio_clips = Arc::from(next_clips);
        updated_track.validate()?;
        track_list[target_idx] = Arc::new(updated_track);
        doc.tracks = Arc::from(track_list);
        Ok(())
    } else {
        let mut track_list = doc.tracks.to_vec();
        let target_idx = match job.target_track_id {
            Some(ref tid) => track_list
                .iter()
                .position(|t| t.id == *tid)
                .ok_or_else(|| ProtocolError::NotFound {
                    kind: "TrackId",
                    id: tid.to_string(),
                })?,
            None => {
                let new_id = allocate_unique_track_id(
                    &track_list,
                    &format!("trk_midi_import_{}", job.job_id.as_u64()),
                )?;
                let new_track = TrackSnapshot::new(new_id, clip_label.as_str(), TrackKind::Midi)?;
                track_list.push(Arc::new(new_track));
                track_list.len() - 1
            }
        };

        let desired_bar = tempo_map.tick_to_bar_beat(job.place_at_tick).bar.max(1);
        let existing_clips = &track_list[target_idx].clips;
        let overlaps = existing_clips.iter().any(|c| {
            u64::from(desired_bar) < c.end_bar_exclusive()
                && u64::from(c.bar_start) < u64::from(desired_bar).saturating_add(1)
        });
        let bar_start = if overlaps {
            existing_clips
                .iter()
                .map(|c| c.end_bar_exclusive())
                .max()
                .unwrap_or(1)
                .min(u64::from(u32::MAX)) as u32
        } else {
            desired_bar
        };

        let clip_id = allocate_unique_midi_clip_id(
            existing_clips,
            &format!("clip_midi_{}", job.job_id.as_u64()),
        )?;
        let beat_ticks = u64::from(doc.time_signature.ticks_per_beat(doc.ppq));
        let clip_ticks = doc.time_signature.ticks_per_bar(doc.ppq);
        let note_dur = (beat_ticks / 2).max(1);
        let pitches = [60_u8, 64, 67, 71];
        let mut notes = Vec::new();
        for (idx, &midi_num) in pitches.iter().enumerate() {
            let start = (idx as u64).saturating_mul(beat_ticks);
            if start >= clip_ticks {
                break;
            }
            notes.push(CompiledMidiNote::new_authored(
                NoteId::new((idx as u64) + 1),
                Pitch::from_midi(midi_num)?,
                Tick::new(start),
                note_dur.min(clip_ticks - start).max(1),
                100,
            )?);
        }

        let clip = CompiledMidiClip::new(
            clip_id,
            clip_label.as_str(),
            bar_start,
            1,
            None,
            ScoreClipMode::Notes,
            GridResolution::Sixteenth,
            None,
            doc.ppq,
            HumanizeSpec::default(),
            notes,
        )?;
        let mut next_clips = existing_clips.to_vec();
        next_clips.push(Arc::new(clip));
        next_clips.sort_by(|a, b| a.bar_start.cmp(&b.bar_start).then_with(|| a.id.cmp(&b.id)));
        validate_non_overlapping_clips(&track_list[target_idx].id, &next_clips)?;
        let mut updated_track = (*track_list[target_idx]).clone();
        updated_track.clips = Arc::from(next_clips);
        updated_track.validate()?;
        track_list[target_idx] = Arc::new(updated_track);
        doc.tracks = Arc::from(track_list);
        Ok(())
    }
}

fn mock_rehumanize_note(
    note: &CompiledMidiNote,
    humanize: HumanizeSpec,
    bpm: f64,
    ppq: u32,
    clip_ticks: u64,
) -> CompiledMidiNote {
    let base_tick = note.authored_start_tick;
    let base_vel = note.authored_velocity;
    if humanize.amount <= 0.0 || (humanize.timing_ms <= 0.0 && humanize.velocity_pct <= 0.0) {
        return CompiledMidiNote {
            id: note.id,
            pitch: note.pitch,
            start_tick: base_tick,
            duration_ticks: note.duration_ticks,
            velocity: base_vel,
            authored_start_tick: base_tick,
            authored_velocity: base_vel,
        };
    }

    let mix = humanize
        .seed
        .wrapping_mul(0x517C_C1B7_2722_0A95)
        .wrapping_add(note.id.as_u64().wrapping_mul(0x2545_F491_4F6C_DD1D))
        .wrapping_add(base_tick.as_u64());
    let h1 = splitmix64(mix);
    let h2 = splitmix64(h1);

    let unit_t = ((h1 >> 40) as f64 / ((1_u64 << 24) - 1) as f64) * 2.0 - 1.0;
    let unit_v = ((h2 >> 40) as f64 / ((1_u64 << 24) - 1) as f64) * 2.0 - 1.0;

    let ticks_per_ms = (bpm.max(1.0) * f64::from(ppq.max(8))) / 60_000.0;
    let delta_ticks = (unit_t
        * f64::from(humanize.timing_ms)
        * f64::from(humanize.amount)
        * ticks_per_ms)
        .round() as i64;
    let max_tick = clip_ticks.saturating_sub(1);
    let target_tick = if delta_ticks >= 0 {
        base_tick.as_u64().saturating_add(delta_ticks as u64)
    } else {
        base_tick
            .as_u64()
            .saturating_sub(delta_ticks.unsigned_abs())
    }
    .min(max_tick);

    let vel_span = 127.0 * (f64::from(humanize.velocity_pct) / 100.0) * f64::from(humanize.amount);
    let target_vel = (f64::from(base_vel) + unit_v * vel_span)
        .round()
        .clamp(f64::from(MIN_MIDI_VELOCITY), f64::from(MAX_MIDI_VELOCITY))
        as u8;

    CompiledMidiNote {
        id: note.id,
        pitch: note.pitch,
        start_tick: Tick(target_tick),
        duration_ticks: note.duration_ticks,
        velocity: target_vel,
        authored_start_tick: base_tick,
        authored_velocity: base_vel,
    }
}

fn mutate_mock_midi_clip<F>(
    doc: &mut MockDocState,
    track_id: &TrackId,
    clip_id: &ClipId,
    f: F,
) -> Result<(), ProtocolError>
where
    F: FnOnce(
        &TrackSnapshot,
        &mut CompiledMidiClip,
        TimeSignature,
        isor_core::Scale,
        f64,
    ) -> Result<(), ProtocolError>,
{
    let ts = doc.time_signature;
    let scale = doc.scale;
    let bpm = doc.bpm;
    let mut track_list = doc.tracks.to_vec();
    let track_slot = track_list
        .iter_mut()
        .find(|t| t.id == *track_id)
        .ok_or_else(|| ProtocolError::NotFound {
            kind: "TrackId",
            id: track_id.to_string(),
        })?;
    if track_slot.kind != TrackKind::Midi {
        return Err(ProtocolError::Format(FormatError::NonMidiTrackClips {
            track_id: track_id.to_string(),
            kind: track_slot.kind,
        }));
    }

    let mut clip_list = track_slot.clips.to_vec();
    let clip_slot = clip_list
        .iter_mut()
        .find(|c| c.id == *clip_id)
        .ok_or_else(|| ProtocolError::NotFound {
            kind: "ClipId",
            id: clip_id.to_string(),
        })?;

    let mut next_clip = (**clip_slot).clone();
    f(track_slot, &mut next_clip, ts, scale, bpm)?;
    next_clip.validate()?;
    *clip_slot = Arc::new(next_clip);

    let mut next_track = (**track_slot).clone();
    next_track.clips = Arc::from(clip_list);
    *track_slot = Arc::new(next_track);
    doc.tracks = Arc::from(track_list);
    Ok(())
}

fn mutate_mock_track_rack<F>(
    doc: &mut MockDocState,
    track_id: &TrackId,
    f: F,
) -> Result<(), ProtocolError>
where
    F: FnOnce(&mut CoreRackSpec) -> Result<(), ProtocolError>,
{
    let mut track_list = doc.tracks.to_vec();
    let track_slot = track_list
        .iter_mut()
        .find(|t| t.id == *track_id)
        .ok_or_else(|| ProtocolError::NotFound {
            kind: "TrackId",
            id: track_id.to_string(),
        })?;

    let mut next_rack = (*track_slot.resolved_rack()).clone();
    f(&mut next_rack)?;
    next_rack.validate()?;

    let mut next_track = (**track_slot).clone();
    if next_track.rack_file.is_none() {
        next_track.rack_file = Some(Arc::from(format!("{RACKS_DIR}/{track_id}.rack.toml")));
    }
    next_track.rack = Some(Arc::new(next_rack));
    next_track.validate()?;
    *track_slot = Arc::new(next_track);
    doc.tracks = Arc::from(track_list);
    Ok(())
}

/// Deterministic in-memory [`StudioBackendHandle`] for headless UI (`#[gpui::test]`) and contract testing.
#[derive(Clone)]
pub struct MockStudioBackend {
    telemetry: Arc<MockTelemetry>,
    next_turn_id: Arc<AtomicU64>,
    inner: Arc<Mutex<MockInner>>,
}

impl MockStudioBackend {
    #[must_use]
    pub fn new(initial_snapshot: SessionViewSnapshot) -> Self {
        Self::with_capacity(initial_snapshot, DEFAULT_EVENT_CHANNEL_CAPACITY)
    }

    #[must_use]
    pub fn with_capacity(initial_snapshot: SessionViewSnapshot, event_capacity: usize) -> Self {
        let cap = event_capacity.max(1);
        let base_doc = MockDocState::from_snapshot(&initial_snapshot);
        let preview_doc = if initial_snapshot.has_pending_preview {
            let (summary, base_revision, acoustic) = match initial_snapshot.pending_diff {
                Some(ref d) => (
                    Arc::clone(&d.summary),
                    d.base_revision,
                    PreviewAcousticUpdate::from_diff_summary(d),
                ),
                None => (
                    Arc::from("Pending preview"),
                    initial_snapshot.revision_id,
                    PreviewAcousticUpdate::default(),
                ),
            };
            Some(MockPreviewState {
                doc: base_doc.clone(),
                summary,
                base_revision,
                acoustic,
            })
        } else {
            None
        };
        let telemetry = MockTelemetry::default();
        telemetry.set_rt_playing(initial_snapshot.transport.is_playing);
        Self {
            telemetry: Arc::new(telemetry),
            next_turn_id: Arc::new(AtomicU64::new(1)),
            inner: Arc::new(Mutex::new(MockInner {
                revision_id: initial_snapshot.revision_id,
                is_playing: initial_snapshot.transport.is_playing,
                loop_range: initial_snapshot.transport.loop_range,
                active_ab_slot: initial_snapshot.active_ab_slot,
                base_doc,
                preview_doc,
                undo_stack: VecDeque::new(),
                redo_stack: Vec::new(),
                commands: Vec::new(),
                live_midi_records: Vec::new(),
                chat_requests: Vec::new(),
                action_pills: Vec::new(),
                quick_choices: Vec::new(),
                selected_harness: AcpHarnessKind::default(),
                quick_choice_replies: Vec::new(),
                cancelled_turns: Vec::new(),
                crew_turn_events: Vec::new(),
                manual_job_stepping: false,
                import_jobs: Vec::new(),
                export_jobs: Vec::new(),
                cancelled_jobs: Vec::new(),
                pending_jobs: BTreeMap::new(),
                sample_folders: Vec::new(),
                catalog_status: CatalogIndexStatus::default(),
                mock_samples: default_mock_catalog_samples(),
                audition_state: SampleAuditionState::stopped(),
                next_folder_seq: 1,
                subscribers: Vec::new(),
                event_capacity: cap,
            })),
        }
    }

    #[must_use]
    pub fn mock_telemetry(&self) -> &Arc<MockTelemetry> {
        &self.telemetry
    }

    #[must_use]
    pub fn snapshot(&self) -> SessionViewSnapshot {
        lock_unpoisoned(&self.inner).build_snapshot()
    }

    #[must_use]
    pub fn recorded_commands(&self) -> Vec<ProjectCommand> {
        lock_unpoisoned(&self.inner).commands.clone()
    }

    #[must_use]
    pub fn recorded_live_midi(&self) -> Vec<LiveMidiRecord> {
        lock_unpoisoned(&self.inner).live_midi_records.clone()
    }

    #[must_use]
    pub fn recorded_chat_turns(&self) -> Vec<(TurnId, CrewChatRequest)> {
        lock_unpoisoned(&self.inner).chat_requests.clone()
    }

    pub fn set_manual_job_stepping(&self, enabled: bool) {
        lock_unpoisoned(&self.inner).manual_job_stepping = enabled;
    }

    pub fn emit_job_progress(&self, progress: JobProgress) -> Result<(), ProtocolError> {
        progress.validate()?;
        let mut guard = lock_unpoisoned(&self.inner);
        if progress.is_terminal() {
            let _ = guard.pending_jobs.remove(&progress.job_id);
        }
        Self::broadcast(&mut guard, BackendEvent::JobProgressUpdated(progress));
        Ok(())
    }

    pub fn complete_pending_job(&self, job_id: JobId) -> Result<(), ProtocolError> {
        let mut guard = lock_unpoisoned(&self.inner);
        let Some(pending) = guard.pending_jobs.remove(&job_id) else {
            return Err(ProtocolError::NotFound {
                kind: "JobId",
                id: job_id.to_string(),
            });
        };
        match pending {
            PendingMockJob::Import(job) => {
                let media_kind = job.media_kind()?;
                let sr = self.telemetry.sample_rate();
                guard
                    .mutate_target_doc(|doc| apply_mock_import_to_doc(doc, &job, media_kind, sr))?;
                guard.revision_id = guard.revision_id.next();
                let updated = guard.build_snapshot();
                Self::broadcast(&mut guard, BackendEvent::SnapshotUpdated(updated));
                let done = JobProgress::new(
                    job.job_id,
                    JobKind::Import,
                    JobStatus::Completed,
                    JobStage::Completed,
                    100,
                    100,
                    1.0,
                    format!(
                        "Imported {}",
                        file_stem_or_default(&job.source_path, "media")
                    ),
                    Vec::new(),
                )?;
                Self::broadcast(&mut guard, BackendEvent::JobProgressUpdated(done));
            }
            PendingMockJob::Export(job) => {
                let paths = mock_export_output_paths(guard.active_doc(), &job);
                let done = JobProgress::new(
                    job.job_id,
                    JobKind::Export,
                    JobStatus::Completed,
                    JobStage::Completed,
                    100,
                    100,
                    1.0,
                    format!("Exported {} artifact(s)", paths.len()),
                    paths,
                )?;
                Self::broadcast(&mut guard, BackendEvent::JobProgressUpdated(done));
            }
        }
        Ok(())
    }

    #[must_use]
    pub fn recorded_import_jobs(&self) -> Vec<ImportJob> {
        lock_unpoisoned(&self.inner).import_jobs.clone()
    }

    #[must_use]
    pub fn recorded_export_jobs(&self) -> Vec<ExportJob> {
        lock_unpoisoned(&self.inner).export_jobs.clone()
    }

    #[must_use]
    pub fn cancelled_job_ids(&self) -> Vec<JobId> {
        lock_unpoisoned(&self.inner).cancelled_jobs.clone()
    }

    pub fn emit_action_pill(&self, pill: ActionPill) {
        let mut guard = lock_unpoisoned(&self.inner);
        guard.action_pills.push(pill.clone());
        Self::broadcast(&mut guard, BackendEvent::ActionPillAdded(pill));
    }

    pub fn emit_quick_choices(&self, prompt: QuickChoicePrompt) {
        let mut guard = lock_unpoisoned(&self.inner);
        guard.quick_choices.push(prompt.clone());
        Self::broadcast(&mut guard, BackendEvent::QuickChoicesReported(prompt));
    }

    pub fn set_preview_acoustic_metrics(
        &self,
        integrated_lufs: Option<f32>,
        true_peak_dbtp: Option<f32>,
        clipped_samples: u64,
    ) -> Result<(), ProtocolError> {
        self.set_preview_acoustic_update(PreviewAcousticUpdate {
            integrated_lufs,
            true_peak_dbtp,
            clipped_samples,
            ..PreviewAcousticUpdate::default()
        })
    }

    /// Applies a full A/B [`PreviewAcousticUpdate`] (baseline comparison, masking summary,
    /// per-track clipping/masking flags) to the active preview branch and broadcasts a new snapshot.
    pub fn set_preview_acoustic_update(
        &self,
        update: PreviewAcousticUpdate,
    ) -> Result<(), ProtocolError> {
        let normalized = update.normalized()?;
        let mut guard = lock_unpoisoned(&self.inner);
        let Some(ref mut preview) = guard.preview_doc else {
            return Err(ProtocolError::InvalidCommand(
                "cannot update preview acoustic metrics when no preview branch is active"
                    .to_owned(),
            ));
        };
        preview.acoustic = normalized;
        guard.revision_id = guard.revision_id.next();
        let updated = guard.build_snapshot();
        Self::broadcast(&mut guard, BackendEvent::SnapshotUpdated(updated));
        Ok(())
    }

    /// Derives and applies a [`PreviewAcousticUpdate`] directly from Preview B and optional
    /// Original A [`AcousticMetricsReport`]s.
    pub fn set_preview_acoustic_reports(
        &self,
        preview: &AcousticMetricsReport,
        base: Option<&AcousticMetricsReport>,
    ) -> Result<(), ProtocolError> {
        let update = PreviewAcousticUpdate::from_reports(preview, base)?;
        self.set_preview_acoustic_update(update)
    }

    #[must_use]
    pub fn recorded_action_pills(&self) -> Vec<ActionPill> {
        lock_unpoisoned(&self.inner).action_pills.clone()
    }

    #[must_use]
    pub fn recorded_quick_choices(&self) -> Vec<QuickChoicePrompt> {
        lock_unpoisoned(&self.inner).quick_choices.clone()
    }

    #[must_use]
    pub fn selected_harness(&self) -> AcpHarnessKind {
        lock_unpoisoned(&self.inner).selected_harness
    }

    #[must_use]
    pub fn recorded_quick_choice_replies(&self) -> Vec<QuickChoiceReply> {
        lock_unpoisoned(&self.inner).quick_choice_replies.clone()
    }

    #[must_use]
    pub fn cancelled_turn_ids(&self) -> Vec<Option<TurnId>> {
        lock_unpoisoned(&self.inner).cancelled_turns.clone()
    }

    #[must_use]
    pub fn recorded_crew_turn_events(&self) -> Vec<CrewTurnEvent> {
        lock_unpoisoned(&self.inner).crew_turn_events.clone()
    }

    pub fn emit_crew_turn_event(&self, event: CrewTurnEvent) {
        let mut guard = lock_unpoisoned(&self.inner);
        guard.crew_turn_events.push(event.clone());
        Self::broadcast(&mut guard, BackendEvent::CrewTurn(event));
    }

    pub fn emit_harness_selected(&self, harness: AcpHarnessKind) {
        let mut guard = lock_unpoisoned(&self.inner);
        guard.selected_harness = harness;
        Self::broadcast(&mut guard, BackendEvent::HarnessSelected(harness));
    }

    /// Replaces the deterministic sample fixture list queried by `ProjectCommand::QuerySampleCatalog`.
    pub fn set_mock_catalog_samples(&self, samples: Vec<SampleMatch>) {
        let mut guard = lock_unpoisoned(&self.inner);
        guard.catalog_status.indexed_samples = samples.len() as u64;
        guard.mock_samples = samples;
    }

    /// Installs a [`SampleCatalogState`] snapshot and broadcasts [`BackendEvent::SampleCatalogUpdated`].
    pub fn set_mock_catalog_state(&self, state: SampleCatalogState) {
        let mut guard = lock_unpoisoned(&self.inner);
        guard.sample_folders = state.folders.clone();
        guard.catalog_status = state.status.clone();
        Self::broadcast(&mut guard, BackendEvent::SampleCatalogUpdated(state));
    }

    /// Returns the current mock [`SampleCatalogState`].
    #[must_use]
    pub fn sample_catalog_state(&self) -> SampleCatalogState {
        let guard = lock_unpoisoned(&self.inner);
        SampleCatalogState {
            folders: guard.sample_folders.clone(),
            status: guard.catalog_status.clone(),
        }
    }

    /// Returns the current mock [`SampleAuditionState`].
    #[must_use]
    pub fn sample_audition_state(&self) -> SampleAuditionState {
        lock_unpoisoned(&self.inner).audition_state.clone()
    }

    /// Directly broadcasts [`BackendEvent::SampleCatalogUpdated`] to subscribers.
    pub fn emit_sample_catalog_updated(&self, state: SampleCatalogState) {
        self.set_mock_catalog_state(state);
    }

    /// Directly broadcasts [`BackendEvent::SampleSearchResults`] to subscribers.
    pub fn emit_sample_search_results(&self, response: SampleSearchResponse) {
        let mut guard = lock_unpoisoned(&self.inner);
        Self::broadcast(&mut guard, BackendEvent::SampleSearchResults(response));
    }

    /// Directly broadcasts [`BackendEvent::SampleAuditionStateChanged`] to subscribers.
    pub fn emit_sample_audition_state(&self, state: SampleAuditionState) {
        let mut guard = lock_unpoisoned(&self.inner);
        guard.audition_state = state.clone();
        Self::broadcast(&mut guard, BackendEvent::SampleAuditionStateChanged(state));
    }

    pub fn push_snapshot(&self, next: SessionViewSnapshot) {
        if topological_sidechain_order(&next.tracks).is_err() {
            return;
        }
        let mut guard = lock_unpoisoned(&self.inner);
        guard.revision_id = next.revision_id;
        guard.is_playing = next.transport.is_playing;
        self.telemetry.set_rt_playing(next.transport.is_playing);
        guard.loop_range = next.transport.loop_range;
        guard.active_ab_slot = next.active_ab_slot;
        guard.base_doc = MockDocState::from_snapshot(&next);
        guard.preview_doc = next.has_pending_preview.then(|| {
            let (summary, base_revision, acoustic) = match next.pending_diff {
                Some(ref d) => (
                    Arc::clone(&d.summary),
                    d.base_revision,
                    PreviewAcousticUpdate::from_diff_summary(d),
                ),
                None => (
                    Arc::from("Pending preview"),
                    next.revision_id,
                    PreviewAcousticUpdate::default(),
                ),
            };
            MockPreviewState {
                doc: guard.base_doc.clone(),
                summary,
                base_revision,
                acoustic,
            }
        });
        Self::broadcast(&mut guard, BackendEvent::SnapshotUpdated(next));
    }

    fn broadcast(inner: &mut MockInner, event: BackendEvent) {
        inner
            .subscribers
            .retain(|tx| tx.force_send(event.clone()).is_ok());
    }
}

impl Default for MockStudioBackend {
    fn default() -> Self {
        Self::new(SessionViewSnapshot::default())
    }
}

impl StudioBackendHandle for MockStudioBackend {
    fn telemetry(&self) -> Arc<dyn RealtimeTelemetryReader> {
        Arc::clone(&self.telemetry) as Arc<dyn RealtimeTelemetryReader>
    }

    #[allow(clippy::too_many_lines)]
    fn send_command(&self, cmd: ProjectCommand) -> Result<(), ProtocolError> {
        let mut guard = lock_unpoisoned(&self.inner);
        match &cmd {
            ProjectCommand::SetPlaying(playing) => {
                guard.is_playing = *playing;
                self.telemetry.set_rt_playing(*playing);
            }
            ProjectCommand::Seek(pos) => {
                self.telemetry.set_playhead_samples(pos.as_u64());
            }
            ProjectCommand::SendLiveMidi {
                target_track_id,
                message,
                source,
            } => {
                message.validate()?;
                if let Some(id) = target_track_id {
                    let active = guard.active_doc();
                    if !active.tracks.iter().any(|t| t.id == *id) {
                        return Err(ProtocolError::NotFound {
                            kind: "track",
                            id: id.as_str().to_owned(),
                        });
                    }
                }
                let record = LiveMidiRecord {
                    target_track_id: target_track_id.clone(),
                    message: *message,
                    source: *source,
                };
                self.telemetry.record_midi_message(*message);
                guard.commands.push(cmd);
                guard.live_midi_records.push(record);
                return Ok(());
            }
            ProjectCommand::SetTitle(title) => {
                let trimmed = title.trim();
                if trimmed.is_empty() {
                    return Err(ProtocolError::InvalidCommand(
                        "session title must not be empty".to_owned(),
                    ));
                }
                let next_title: Arc<str> = Arc::from(trimmed);
                guard.mutate_target_doc(|doc| {
                    doc.title = next_title;
                    Ok(())
                })?;
            }
            ProjectCommand::SetBpm(bpm) => {
                if !bpm.is_finite() || !(*bpm >= MIN_BPM && *bpm <= MAX_BPM) {
                    return Err(ProtocolError::InvalidCommand(format!("invalid BPM: {bpm}")));
                }
                let rounded = round_bpm(*bpm);
                guard.mutate_target_doc(|doc| {
                    doc.bpm = rounded;
                    Ok(())
                })?;
            }
            ProjectCommand::SetTimeSignature(ts) => {
                TimeSignature::new(ts.numerator(), ts.denominator())?;
                guard.mutate_target_doc(|doc| {
                    doc.time_signature = *ts;
                    Ok(())
                })?;
            }
            ProjectCommand::SetScale(scale) => {
                guard.mutate_target_doc(|doc| {
                    doc.scale = *scale;
                    Ok(())
                })?;
            }
            ProjectCommand::SetLoopRange(loop_range) => {
                if let Some(lr) = loop_range {
                    lr.validate().map_err(|_| {
                        ProtocolError::InvalidCommand(format!(
                            "invalid loop range {}..{}",
                            lr.start_bar, lr.end_bar
                        ))
                    })?;
                }
                guard.loop_range = *loop_range;
            }
            ProjectCommand::AddTrack {
                track_id,
                name,
                kind,
                register_hint,
            } => {
                let mut trk = TrackSnapshot::new(track_id.clone(), name.as_str(), *kind)?;
                if let Some(hint) = register_hint {
                    if hint.trim().is_empty() {
                        return Err(ProtocolError::Format(FormatError::EmptyField {
                            field: "register_hint",
                        }));
                    }
                    trk.register_hint = Some(Arc::from(hint.trim()));
                }
                guard.mutate_target_doc(|doc| {
                    if doc.tracks.iter().any(|t| t.id == *track_id) {
                        return Err(ProtocolError::Format(FormatError::DuplicateId {
                            kind: "TrackId",
                            id: track_id.to_string(),
                        }));
                    }
                    let mut list: Vec<Arc<TrackSnapshot>> = doc.tracks.to_vec();
                    list.push(Arc::new(trk));
                    doc.tracks = Arc::from(list);
                    Ok(())
                })?;
            }
            ProjectCommand::RenameTrack { track_id, name } => {
                if name.trim().is_empty() {
                    return Err(ProtocolError::Format(FormatError::EmptyField {
                        field: "track.name",
                    }));
                }
                let next_name: Arc<str> = Arc::from(name.trim());
                guard.mutate_target_doc(|doc| {
                    let mut list: Vec<Arc<TrackSnapshot>> = doc.tracks.to_vec();
                    let slot = list.iter_mut().find(|t| t.id == *track_id).ok_or_else(|| {
                        ProtocolError::NotFound {
                            kind: "TrackId",
                            id: track_id.to_string(),
                        }
                    })?;
                    let mut updated = (**slot).clone();
                    updated.name = next_name;
                    *slot = Arc::new(updated);
                    doc.tracks = Arc::from(list);
                    Ok(())
                })?;
            }
            ProjectCommand::ReorderTrack {
                track_id,
                target_index,
            } => {
                guard.mutate_target_doc(|doc| {
                    let mut list: Vec<Arc<TrackSnapshot>> = doc.tracks.to_vec();
                    let from_idx =
                        list.iter().position(|t| t.id == *track_id).ok_or_else(|| {
                            ProtocolError::NotFound {
                                kind: "TrackId",
                                id: track_id.to_string(),
                            }
                        })?;
                    if *target_index >= list.len() {
                        return Err(ProtocolError::InvalidCommand(format!(
                            "reorder index {target_index} out of bounds ({})",
                            list.len()
                        )));
                    }
                    let item = list.remove(from_idx);
                    list.insert(*target_index, item);
                    doc.tracks = Arc::from(list);
                    Ok(())
                })?;
            }
            ProjectCommand::RemoveTrack { track_id } => {
                guard.mutate_target_doc(|doc| {
                    if !doc.tracks.iter().any(|t| t.id == *track_id) {
                        return Err(ProtocolError::NotFound {
                            kind: "TrackId",
                            id: track_id.to_string(),
                        });
                    }
                    let mut list: Vec<Arc<TrackSnapshot>> = Vec::with_capacity(doc.tracks.len());
                    for t in doc.tracks.iter() {
                        if t.id == *track_id {
                            continue;
                        }
                        let had_dangling_sc = t
                            .sidechain
                            .as_ref()
                            .is_some_and(|sc| sc.source_track_id == *track_id);
                        let had_dangling_send = t.sends.iter().any(|s| s.bus_track_id == *track_id);
                        if had_dangling_sc || had_dangling_send {
                            let mut cleaned = (**t).clone();
                            if had_dangling_sc {
                                cleaned.sidechain = None;
                            }
                            if had_dangling_send {
                                let kept: Vec<_> = cleaned
                                    .sends
                                    .iter()
                                    .filter(|s| s.bus_track_id != *track_id)
                                    .cloned()
                                    .collect();
                                cleaned.sends = Arc::from(kept);
                            }
                            list.push(Arc::new(cleaned));
                        } else {
                            list.push(Arc::clone(t));
                        }
                    }
                    doc.tracks = Arc::from(list);
                    Ok(())
                })?;
            }
            ProjectCommand::SetTrackMute { track_id, mute } => {
                guard.mutate_target_doc(|doc| {
                    let mut list = doc.tracks.to_vec();
                    let slot = list.iter_mut().find(|t| t.id == *track_id).ok_or_else(|| {
                        ProtocolError::NotFound {
                            kind: "TrackId",
                            id: track_id.to_string(),
                        }
                    })?;
                    let mut updated = (**slot).clone();
                    updated.mute = *mute;
                    *slot = Arc::new(updated);
                    doc.tracks = Arc::from(list);
                    Ok(())
                })?;
            }
            ProjectCommand::SetTrackSolo { track_id, solo } => {
                guard.mutate_target_doc(|doc| {
                    let mut list = doc.tracks.to_vec();
                    let slot = list.iter_mut().find(|t| t.id == *track_id).ok_or_else(|| {
                        ProtocolError::NotFound {
                            kind: "TrackId",
                            id: track_id.to_string(),
                        }
                    })?;
                    let mut updated = (**slot).clone();
                    updated.solo = *solo;
                    *slot = Arc::new(updated);
                    doc.tracks = Arc::from(list);
                    Ok(())
                })?;
            }
            ProjectCommand::SetTrackGainDb { track_id, gain_db } => {
                validate_f32_range("track.gain_db", *gain_db, MIN_GAIN_DB, MAX_GAIN_DB)?;
                let rounded = round_db_f32(*gain_db);
                guard.mutate_target_doc(|doc| {
                    let mut list = doc.tracks.to_vec();
                    let slot = list.iter_mut().find(|t| t.id == *track_id).ok_or_else(|| {
                        ProtocolError::NotFound {
                            kind: "TrackId",
                            id: track_id.to_string(),
                        }
                    })?;
                    let mut updated = (**slot).clone();
                    updated.gain_db = rounded;
                    *slot = Arc::new(updated);
                    doc.tracks = Arc::from(list);
                    Ok(())
                })?;
            }
            ProjectCommand::SetTrackPan { track_id, pan } => {
                validate_f32_range("track.pan", *pan, -1.0, 1.0)?;
                let rounded = round_db_f32(*pan);
                guard.mutate_target_doc(|doc| {
                    let mut list = doc.tracks.to_vec();
                    let slot = list.iter_mut().find(|t| t.id == *track_id).ok_or_else(|| {
                        ProtocolError::NotFound {
                            kind: "TrackId",
                            id: track_id.to_string(),
                        }
                    })?;
                    let mut updated = (**slot).clone();
                    updated.pan = rounded;
                    *slot = Arc::new(updated);
                    doc.tracks = Arc::from(list);
                    Ok(())
                })?;
            }
            ProjectCommand::SetTrackHpfHz { track_id, hpf_hz } => {
                let normalized = match hpf_hz {
                    Some(hz) => {
                        validate_f32_range("track.hpf_hz", *hz, MIN_HPF_HZ, MAX_HPF_HZ)?;
                        Some(round_db_f32(*hz))
                    }
                    None => None,
                };
                guard.mutate_target_doc(|doc| {
                    let mut list = doc.tracks.to_vec();
                    let slot = list.iter_mut().find(|t| t.id == *track_id).ok_or_else(|| {
                        ProtocolError::NotFound {
                            kind: "TrackId",
                            id: track_id.to_string(),
                        }
                    })?;
                    let mut updated = (**slot).clone();
                    updated.hpf_hz = normalized;
                    *slot = Arc::new(updated);
                    doc.tracks = Arc::from(list);
                    Ok(())
                })?;
            }
            ProjectCommand::SetTrackSidechain {
                track_id,
                sidechain,
            } => {
                if let Some(sc) = sidechain {
                    sc.validate()?;
                    if sc.source_track_id == *track_id {
                        return Err(ProtocolError::Format(FormatError::SelfSidechain(
                            track_id.to_string(),
                        )));
                    }
                }
                guard.mutate_target_doc(|doc| {
                    if let Some(sc) = sidechain
                        && !doc.tracks.iter().any(|t| t.id == sc.source_track_id)
                    {
                        return Err(ProtocolError::NotFound {
                            kind: "SidechainSourceTrackId",
                            id: sc.source_track_id.to_string(),
                        });
                    }
                    let mut list = doc.tracks.to_vec();
                    let slot = list.iter_mut().find(|t| t.id == *track_id).ok_or_else(|| {
                        ProtocolError::NotFound {
                            kind: "TrackId",
                            id: track_id.to_string(),
                        }
                    })?;
                    let mut updated = (**slot).clone();
                    updated.sidechain = sidechain.clone();
                    *slot = Arc::new(updated);
                    let _ = topological_sidechain_order(&list)?;
                    doc.tracks = Arc::from(list);
                    Ok(())
                })?;
            }
            ProjectCommand::SetTrackRegisterHint {
                track_id,
                register_hint,
            } => {
                let normalized_hint: Option<Arc<str>> = match register_hint {
                    Some(raw) => {
                        let trimmed = raw.trim();
                        if trimmed.is_empty() {
                            return Err(ProtocolError::Format(FormatError::EmptyField {
                                field: "track.register_hint",
                            }));
                        }
                        Some(Arc::from(trimmed))
                    }
                    None => None,
                };
                guard.mutate_target_doc(|doc| {
                    let mut list = doc.tracks.to_vec();
                    let slot = list.iter_mut().find(|t| t.id == *track_id).ok_or_else(|| {
                        ProtocolError::NotFound {
                            kind: "TrackId",
                            id: track_id.to_string(),
                        }
                    })?;
                    let mut updated = (**slot).clone();
                    updated.register_hint = normalized_hint;
                    updated.validate()?;
                    *slot = Arc::new(updated);
                    doc.tracks = Arc::from(list);
                    Ok(())
                })?;
            }
            ProjectCommand::SetTrackSends { track_id, sends } => {
                let mut seen_buses = BTreeSet::new();
                for send in sends {
                    send.validate_for_track(track_id)?;
                    if !seen_buses.insert(send.bus_track_id.clone()) {
                        return Err(ProtocolError::Format(FormatError::DuplicateId {
                            kind: "SendRoute.bus_track_id",
                            id: send.bus_track_id.to_string(),
                        }));
                    }
                }
                guard.mutate_target_doc(|doc| {
                    for send in sends {
                        if !doc.tracks.iter().any(|t| t.id == send.bus_track_id) {
                            return Err(ProtocolError::NotFound {
                                kind: "SendBusTrackId",
                                id: send.bus_track_id.to_string(),
                            });
                        }
                    }
                    let mut list = doc.tracks.to_vec();
                    let slot = list.iter_mut().find(|t| t.id == *track_id).ok_or_else(|| {
                        ProtocolError::NotFound {
                            kind: "TrackId",
                            id: track_id.to_string(),
                        }
                    })?;
                    let mut updated = (**slot).clone();
                    updated.sends = Arc::from(sends.clone());
                    updated.validate()?;
                    *slot = Arc::new(updated);
                    doc.tracks = Arc::from(list);
                    Ok(())
                })?;
            }
            ProjectCommand::UpsertTrackAutomation { track_id, lane } => {
                lane.validate()?;
                guard.mutate_target_doc(|doc| {
                    let mut list = doc.tracks.to_vec();
                    let slot = list.iter_mut().find(|t| t.id == *track_id).ok_or_else(|| {
                        ProtocolError::NotFound {
                            kind: "TrackId",
                            id: track_id.to_string(),
                        }
                    })?;
                    let mut updated = (**slot).clone();
                    let mut lanes = updated.automation_lanes.to_vec();
                    if let Some(existing) = lanes
                        .iter_mut()
                        .find(|l| l.target_param == lane.target_param)
                    {
                        *existing = lane.clone();
                    } else {
                        lanes.push(lane.clone());
                    }
                    updated.automation_lanes = Arc::from(lanes);
                    updated.validate()?;
                    *slot = Arc::new(updated);
                    doc.tracks = Arc::from(list);
                    Ok(())
                })?;
            }
            ProjectCommand::SetMasterGainDb(gain_db) => {
                validate_f32_range("master.gain_db", *gain_db, MIN_GAIN_DB, MAX_GAIN_DB)?;
                let rounded = round_db_f32(*gain_db);
                guard.mutate_target_doc(|doc| {
                    doc.master.gain_db = rounded;
                    Ok(())
                })?;
            }
            ProjectCommand::SetMasterLimiterCeilingDbtp(ceiling) => {
                validate_f32_range(
                    "master.limiter_ceiling_dbtp",
                    *ceiling,
                    MIN_CEILING_DBTP,
                    MAX_CEILING_DBTP,
                )?;
                let rounded = round_db_f32(*ceiling);
                guard.mutate_target_doc(|doc| {
                    doc.master.limiter_ceiling_dbtp = rounded;
                    Ok(())
                })?;
            }
            ProjectCommand::AddSection(section) => {
                section.validate()?;
                guard.mutate_target_doc(|doc| {
                    if doc.sections.iter().any(|s| s.id == section.id) {
                        return Err(ProtocolError::Format(FormatError::DuplicateId {
                            kind: "SectionId",
                            id: section.id.to_string(),
                        }));
                    }
                    let mut list = doc.sections.to_vec();
                    list.push(section.clone());
                    list.sort_by_key(|s| s.bar_start);
                    validate_non_overlapping(&list)?;
                    doc.sections = Arc::from(list);
                    Ok(())
                })?;
            }
            ProjectCommand::UpdateSection(section) => {
                section.validate()?;
                guard.mutate_target_doc(|doc| {
                    let mut list = doc.sections.to_vec();
                    let slot = list
                        .iter_mut()
                        .find(|s| s.id == section.id)
                        .ok_or_else(|| ProtocolError::NotFound {
                            kind: "SectionId",
                            id: section.id.to_string(),
                        })?;
                    *slot = section.clone();
                    list.sort_by_key(|s| s.bar_start);
                    validate_non_overlapping(&list)?;
                    doc.sections = Arc::from(list);
                    Ok(())
                })?;
            }
            ProjectCommand::RemoveSection { section_id } => {
                guard.mutate_target_doc(|doc| {
                    let prev_len = doc.sections.len();
                    let list: Vec<SongSection> = doc
                        .sections
                        .iter()
                        .filter(|s| s.id != *section_id)
                        .cloned()
                        .collect();
                    if list.len() == prev_len {
                        return Err(ProtocolError::NotFound {
                            kind: "SectionId",
                            id: section_id.to_string(),
                        });
                    }
                    doc.sections = Arc::from(list);
                    Ok(())
                })?;
            }
            ProjectCommand::SetChordEvent(chord) => {
                chord.validate()?;
                guard.mutate_target_doc(|doc| {
                    let ts = doc.time_signature;
                    let ticks_per_beat = ts.ticks_per_beat(doc.ppq);
                    if chord.position.beat > ts.numerator() || chord.position.tick >= ticks_per_beat
                    {
                        return Err(ProtocolError::Core(isor_core::CoreError::InvalidBarBeat {
                            bar: chord.position.bar,
                            beat: chord.position.beat,
                            sub_tick: chord.position.tick,
                            max_beat: ts.numerator(),
                            ticks_per_beat,
                        }));
                    }
                    let mut list = doc.chords.to_vec();
                    if let Some(existing) = list.iter_mut().find(|c| c.position == chord.position) {
                        *existing = chord.clone();
                    } else {
                        list.push(chord.clone());
                        list.sort_by_key(|c| c.position);
                    }
                    doc.chords = Arc::from(list);
                    Ok(())
                })?;
            }
            ProjectCommand::RemoveChordEvent { position } => {
                guard.mutate_target_doc(|doc| {
                    let prev_len = doc.chords.len();
                    let list: Vec<ChordEvent> = doc
                        .chords
                        .iter()
                        .filter(|c| c.position != *position)
                        .cloned()
                        .collect();
                    if list.len() == prev_len {
                        return Err(ProtocolError::NotFound {
                            kind: "ChordPosition",
                            id: position.to_string(),
                        });
                    }
                    doc.chords = Arc::from(list);
                    Ok(())
                })?;
            }
            ProjectCommand::SetTrackScoreDsl {
                track_id,
                score_dsl,
            } => {
                let first_meaningful = score_dsl.lines().enumerate().find(|(_, line)| {
                    let t = line.trim();
                    !t.is_empty() && !t.starts_with('#')
                });
                match first_meaningful {
                    Some((_, line)) if line.trim() == ISOR_SCORE_V1_HEADER => {}
                    Some((idx, line)) => {
                        let col = line.find(|c: char| !c.is_whitespace()).unwrap_or(0) as u32 + 1;
                        let span =
                            ScoreSpan::new(idx as u32 + 1, col, line.trim().len().max(1) as u32)?;
                        let diag = ScoreDiagnostic::new(
                            ScoreDiagnosticSeverity::Error,
                            ScoreDiagnosticKind::UnsupportedHeader,
                            span,
                            None,
                            format!("expected '{ISOR_SCORE_V1_HEADER}' header"),
                            None,
                        )?;
                        return Err(ProtocolError::ScoreCompilation {
                            diagnostics: Arc::from([diag]),
                        });
                    }
                    None => {
                        let span = ScoreSpan::point(1, 1)?;
                        let diag = ScoreDiagnostic::new(
                            ScoreDiagnosticSeverity::Error,
                            ScoreDiagnosticKind::UnsupportedHeader,
                            span,
                            None,
                            format!("score file is empty; expected '{ISOR_SCORE_V1_HEADER}'"),
                            None,
                        )?;
                        return Err(ProtocolError::ScoreCompilation {
                            diagnostics: Arc::from([diag]),
                        });
                    }
                }
                guard.mutate_target_doc(|doc| {
                    let trk = doc
                        .tracks
                        .iter()
                        .find(|t| t.id == *track_id)
                        .ok_or_else(|| ProtocolError::NotFound {
                            kind: "TrackId",
                            id: track_id.to_string(),
                        })?;
                    if trk.kind != TrackKind::Midi {
                        return Err(ProtocolError::Format(FormatError::NonMidiTrackClips {
                            track_id: track_id.to_string(),
                            kind: trk.kind,
                        }));
                    }
                    Ok(())
                })?;
            }
            ProjectCommand::UpsertMidiClip { track_id, clip } => {
                clip.validate()?;
                guard.mutate_target_doc(|doc| {
                    let clip_ticks = clip.clip_duration_ticks(doc.time_signature);
                    for note in clip.notes.iter() {
                        if note.authored_start_tick.as_u64() >= clip_ticks
                            || note.start_tick.as_u64() >= clip_ticks
                        {
                            return Err(ProtocolError::InvalidCommand(format!(
                                "note {} start_tick exceeds clip '{}' duration ({clip_ticks} ticks)",
                                note.id, clip.id
                            )));
                        }
                    }
                    let mut track_list = doc.tracks.to_vec();
                    let track_slot = track_list
                        .iter_mut()
                        .find(|t| t.id == *track_id)
                        .ok_or_else(|| ProtocolError::NotFound {
                            kind: "TrackId",
                            id: track_id.to_string(),
                        })?;
                    if track_slot.kind != TrackKind::Midi {
                        return Err(ProtocolError::Format(FormatError::NonMidiTrackClips {
                            track_id: track_id.to_string(),
                            kind: track_slot.kind,
                        }));
                    }
                    let mut clips = track_slot.clips.to_vec();
                    if let Some(existing) = clips.iter_mut().find(|c| c.id == clip.id) {
                        *existing = Arc::new(clip.clone());
                    } else {
                        clips.push(Arc::new(clip.clone()));
                    }
                    clips.sort_by(|a, b| a.bar_start.cmp(&b.bar_start).then_with(|| a.id.cmp(&b.id)));
                    validate_non_overlapping_clips(track_id, &clips)?;

                    let mut updated_track = (**track_slot).clone();
                    updated_track.clips = Arc::from(clips);
                    *track_slot = Arc::new(updated_track);
                    doc.tracks = Arc::from(track_list);
                    Ok(())
                })?;
            }
            ProjectCommand::RemoveMidiClip { track_id, clip_id } => {
                guard.mutate_target_doc(|doc| {
                    let mut track_list = doc.tracks.to_vec();
                    let track_slot = track_list
                        .iter_mut()
                        .find(|t| t.id == *track_id)
                        .ok_or_else(|| ProtocolError::NotFound {
                            kind: "TrackId",
                            id: track_id.to_string(),
                        })?;
                    let prev_len = track_slot.clips.len();
                    let filtered: Vec<Arc<CompiledMidiClip>> = track_slot
                        .clips
                        .iter()
                        .filter(|c| c.id != *clip_id)
                        .cloned()
                        .collect();
                    if filtered.len() == prev_len {
                        return Err(ProtocolError::NotFound {
                            kind: "ClipId",
                            id: clip_id.to_string(),
                        });
                    }
                    let mut updated_track = (**track_slot).clone();
                    updated_track.clips = Arc::from(filtered);
                    *track_slot = Arc::new(updated_track);
                    doc.tracks = Arc::from(track_list);
                    Ok(())
                })?;
            }
            ProjectCommand::AddMidiNote {
                track_id,
                clip_id,
                note,
            } => {
                note.validate()?;
                guard.mutate_target_doc(|doc| {
                    mutate_mock_midi_clip(doc, track_id, clip_id, |track, clip, ts, scale, bpm| {
                        let clip_ticks = clip.clip_duration_ticks(ts);
                        if note.start_tick.as_u64() >= clip_ticks {
                            return Err(ProtocolError::InvalidCommand(format!(
                                "note start_tick {} out of bounds for clip '{}' ({clip_ticks} ticks)",
                                note.start_tick.as_u64(),
                                clip.id
                            )));
                        }
                        let note_id = match note.id {
                            Some(explicit_id) => {
                                if clip.notes.iter().any(|n| n.id == explicit_id) {
                                    return Err(ProtocolError::Format(FormatError::DuplicateId {
                                        kind: "NoteId",
                                        id: explicit_id.to_string(),
                                    }));
                                }
                                explicit_id
                            }
                            None => clip.next_note_id(),
                        };
                        let resolved_pitch: Pitch =
                            if scale.scale_lock && !track.is_percussion() && clip.mode != ScoreClipMode::Grid {
                                scale.snap_nearest(note.pitch)
                            } else {
                                note.pitch
                            };
                        let authored = CompiledMidiNote::new_authored(
                            note_id,
                            resolved_pitch,
                            note.start_tick,
                            note.duration_ticks,
                            note.velocity,
                        )?;
                        let compiled =
                            mock_rehumanize_note(&authored, clip.humanize, bpm, clip.ppq, clip_ticks);
                        let mut notes = clip.notes.to_vec();
                        notes.push(compiled);
                        notes.sort_by_key(|n| (n.start_tick, n.pitch, n.id));
                        clip.notes = Arc::from(notes);
                        Ok(())
                    })
                })?;
            }
            ProjectCommand::UpdateMidiNote {
                track_id,
                clip_id,
                note_id,
                patch,
            } => {
                patch.validate()?;
                guard.mutate_target_doc(|doc| {
                    mutate_mock_midi_clip(doc, track_id, clip_id, |track, clip, ts, scale, bpm| {
                        let clip_ticks = clip.clip_duration_ticks(ts);
                        let mut notes = clip.notes.to_vec();
                        let target = notes
                            .iter_mut()
                            .find(|n| n.id == *note_id)
                            .ok_or_else(|| ProtocolError::NotFound {
                                kind: "NoteId",
                                id: note_id.to_string(),
                            })?;
                        if let Some(new_tick) = patch.start_tick {
                            if new_tick.as_u64() >= clip_ticks {
                                return Err(ProtocolError::InvalidCommand(format!(
                                    "updated start_tick {} out of bounds for clip '{}' ({clip_ticks} ticks)",
                                    new_tick.as_u64(),
                                    clip.id
                                )));
                            }
                            target.authored_start_tick = new_tick;
                        }
                        if let Some(new_pitch) = patch.pitch {
                            target.pitch = if scale.scale_lock
                                && !track.is_percussion()
                                && clip.mode != ScoreClipMode::Grid
                            {
                                scale.snap_nearest(new_pitch)
                            } else {
                                new_pitch
                            };
                        }
                        if let Some(new_dur) = patch.duration_ticks {
                            target.duration_ticks = new_dur;
                        }
                        if let Some(new_vel) = patch.velocity {
                            target.authored_velocity = new_vel;
                        }
                        *target =
                            mock_rehumanize_note(target, clip.humanize, bpm, clip.ppq, clip_ticks);
                        notes.sort_by_key(|n| (n.start_tick, n.pitch, n.id));
                        clip.notes = Arc::from(notes);
                        Ok(())
                    })
                })?;
            }
            ProjectCommand::DeleteMidiNote {
                track_id,
                clip_id,
                note_id,
            } => {
                guard.mutate_target_doc(|doc| {
                    mutate_mock_midi_clip(
                        doc,
                        track_id,
                        clip_id,
                        |_track, clip, _ts, _scale, _bpm| {
                            let prev_len = clip.notes.len();
                            let filtered: Vec<CompiledMidiNote> = clip
                                .notes
                                .iter()
                                .filter(|n| n.id != *note_id)
                                .copied()
                                .collect();
                            if filtered.len() == prev_len {
                                return Err(ProtocolError::NotFound {
                                    kind: "NoteId",
                                    id: note_id.to_string(),
                                });
                            }
                            clip.notes = Arc::from(filtered);
                            Ok(())
                        },
                    )
                })?;
            }
            ProjectCommand::SetClipGrooveHumanize {
                track_id,
                clip_id,
                groove,
                humanize,
            } => {
                humanize.validate()?;
                let normalized_groove: Option<Arc<str>> = match groove {
                    Some(g) => {
                        let tg = g.trim();
                        if tg.is_empty() {
                            return Err(ProtocolError::Format(FormatError::EmptyField {
                                field: "clip.groove",
                            }));
                        }
                        Some(Arc::from(tg))
                    }
                    None => None,
                };
                guard.mutate_target_doc(|doc| {
                    mutate_mock_midi_clip(
                        doc,
                        track_id,
                        clip_id,
                        |_track, clip, ts, _scale, bpm| {
                            let clip_ticks = clip.clip_duration_ticks(ts);
                            clip.groove = normalized_groove;
                            clip.humanize = *humanize;
                            let mut notes: Vec<CompiledMidiNote> = clip
                                .notes
                                .iter()
                                .map(|n| {
                                    mock_rehumanize_note(n, *humanize, bpm, clip.ppq, clip_ticks)
                                })
                                .collect();
                            notes.sort_by_key(|n| (n.start_tick, n.pitch, n.id));
                            clip.notes = Arc::from(notes);
                            Ok(())
                        },
                    )
                })?;
            }
            ProjectCommand::SetTrackRack { track_id, rack } => {
                if let Some(spec) = rack {
                    spec.validate()?;
                }
                guard.mutate_target_doc(|doc| {
                    let mut track_list = doc.tracks.to_vec();
                    let track_slot = track_list
                        .iter_mut()
                        .find(|t| t.id == *track_id)
                        .ok_or_else(|| ProtocolError::NotFound {
                            kind: "TrackId",
                            id: track_id.to_string(),
                        })?;
                    let mut next_track = (**track_slot).clone();
                    match rack {
                        Some(spec) => {
                            if next_track.rack_file.is_none() {
                                next_track.rack_file =
                                    Some(Arc::from(format!("{RACKS_DIR}/{track_id}.rack.toml")));
                            }
                            next_track.rack = Some(Arc::new(spec.clone()));
                        }
                        None => {
                            next_track.rack = None;
                        }
                    }
                    next_track.validate()?;
                    *track_slot = Arc::new(next_track);
                    doc.tracks = Arc::from(track_list);
                    Ok(())
                })?;
            }
            ProjectCommand::SetRackInstrument {
                track_id,
                instrument,
            } => {
                instrument.validate()?;
                guard.mutate_target_doc(|doc| {
                    mutate_mock_track_rack(doc, track_id, |rack| {
                        let mut next_macros = rack.macros.to_vec();
                        for binding in &mut next_macros {
                            let kept: Vec<MacroTargetRef> = binding
                                .targets
                                .iter()
                                .filter(|t| match t.device {
                                    MacroTargetDevice::Fx(_) => true,
                                    MacroTargetDevice::Instrument => match instrument.kind {
                                        RackInstrumentKind::Core(core_kind) => {
                                            core_kind.param_descriptor(&t.param).is_some()
                                                || instrument.params.contains_key(t.param.as_ref())
                                        }
                                        RackInstrumentKind::ExternalPlugin(_) => {
                                            !t.param.trim().is_empty()
                                        }
                                    },
                                })
                                .cloned()
                                .collect();
                            binding.targets = Arc::from(kept);
                        }
                        *rack = CoreRackSpec::new(
                            instrument.clone(),
                            rack.fx_chain.to_vec(),
                            next_macros,
                        )?;
                        Ok(())
                    })
                })?;
            }
            ProjectCommand::SetRackInstrumentParam {
                track_id,
                param,
                value,
            } => {
                let trimmed = param.trim();
                if trimmed.is_empty() {
                    return Err(ProtocolError::Format(FormatError::EmptyField {
                        field: "instrument.params.key",
                    }));
                }
                validate_f64_range(
                    "instrument.params",
                    *value,
                    MIN_RACK_PARAM_VALUE,
                    MAX_RACK_PARAM_VALUE,
                )?;
                let rounded = round_norm_f64(*value);
                let key = trimmed.to_owned();
                guard.mutate_target_doc(|doc| {
                    mutate_mock_track_rack(doc, track_id, |rack| {
                        rack.instrument.params.insert(key, rounded);
                        Ok(())
                    })
                })?;
            }
            ProjectCommand::AddRackFx {
                track_id,
                fx,
                index,
            } => {
                fx.validate()?;
                guard.mutate_target_doc(|doc| {
                    mutate_mock_track_rack(doc, track_id, |rack| {
                        if rack.fx_chain.iter().any(|existing| existing.id == fx.id) {
                            return Err(ProtocolError::Format(FormatError::DuplicateId {
                                kind: "DeviceId",
                                id: fx.id.to_string(),
                            }));
                        }
                        let mut chain = rack.fx_chain.to_vec();
                        match index {
                            Some(idx) => {
                                if *idx > chain.len() {
                                    return Err(ProtocolError::InvalidCommand(format!(
                                        "FX insert index {idx} out of bounds ({})",
                                        chain.len()
                                    )));
                                }
                                chain.insert(*idx, fx.clone());
                            }
                            None => chain.push(fx.clone()),
                        }
                        *rack = CoreRackSpec::new(
                            rack.instrument.clone(),
                            chain,
                            rack.macros.to_vec(),
                        )?;
                        Ok(())
                    })
                })?;
            }
            ProjectCommand::RemoveRackFx {
                track_id,
                device_id,
            } => {
                guard.mutate_target_doc(|doc| {
                    mutate_mock_track_rack(doc, track_id, |rack| {
                        let prev_len = rack.fx_chain.len();
                        let next_chain: Vec<RackFxSpec> = rack
                            .fx_chain
                            .iter()
                            .filter(|f| f.id != *device_id)
                            .cloned()
                            .collect();
                        if next_chain.len() == prev_len {
                            return Err(ProtocolError::NotFound {
                                kind: "DeviceId",
                                id: device_id.to_string(),
                            });
                        }
                        let removed_target = MacroTargetDevice::Fx(device_id.clone());
                        let mut next_macros = rack.macros.to_vec();
                        for binding in &mut next_macros {
                            let kept: Vec<MacroTargetRef> = binding
                                .targets
                                .iter()
                                .filter(|t| t.device != removed_target)
                                .cloned()
                                .collect();
                            binding.targets = Arc::from(kept);
                        }
                        *rack =
                            CoreRackSpec::new(rack.instrument.clone(), next_chain, next_macros)?;
                        Ok(())
                    })
                })?;
            }
            ProjectCommand::ReorderRackFx {
                track_id,
                device_id,
                target_index,
            } => {
                guard.mutate_target_doc(|doc| {
                    mutate_mock_track_rack(doc, track_id, |rack| {
                        let mut chain = rack.fx_chain.to_vec();
                        let from_idx =
                            chain
                                .iter()
                                .position(|f| f.id == *device_id)
                                .ok_or_else(|| ProtocolError::NotFound {
                                    kind: "DeviceId",
                                    id: device_id.to_string(),
                                })?;
                        if *target_index >= chain.len() {
                            return Err(ProtocolError::InvalidCommand(format!(
                                "FX reorder index {target_index} out of bounds ({})",
                                chain.len()
                            )));
                        }
                        let item = chain.remove(from_idx);
                        chain.insert(*target_index, item);
                        *rack = CoreRackSpec::new(
                            rack.instrument.clone(),
                            chain,
                            rack.macros.to_vec(),
                        )?;
                        Ok(())
                    })
                })?;
            }
            ProjectCommand::SetRackFxEnabled {
                track_id,
                device_id,
                enabled,
            } => {
                guard.mutate_target_doc(|doc| {
                    mutate_mock_track_rack(doc, track_id, |rack| {
                        let mut chain = rack.fx_chain.to_vec();
                        let fx_slot =
                            chain
                                .iter_mut()
                                .find(|f| f.id == *device_id)
                                .ok_or_else(|| ProtocolError::NotFound {
                                    kind: "DeviceId",
                                    id: device_id.to_string(),
                                })?;
                        fx_slot.enabled = *enabled;
                        rack.fx_chain = Arc::from(chain);
                        Ok(())
                    })
                })?;
            }
            ProjectCommand::SetRackFxParam {
                track_id,
                device_id,
                param,
                value,
            } => {
                let trimmed = param.trim();
                if trimmed.is_empty() {
                    return Err(ProtocolError::Format(FormatError::EmptyField {
                        field: "fx_chain.params.key",
                    }));
                }
                validate_f64_range(
                    "fx_chain.params",
                    *value,
                    MIN_RACK_PARAM_VALUE,
                    MAX_RACK_PARAM_VALUE,
                )?;
                let rounded = round_norm_f64(*value);
                let key = trimmed.to_owned();
                guard.mutate_target_doc(|doc| {
                    mutate_mock_track_rack(doc, track_id, |rack| {
                        let mut chain = rack.fx_chain.to_vec();
                        let fx_slot =
                            chain
                                .iter_mut()
                                .find(|f| f.id == *device_id)
                                .ok_or_else(|| ProtocolError::NotFound {
                                    kind: "DeviceId",
                                    id: device_id.to_string(),
                                })?;
                        fx_slot.params.insert(key, rounded);
                        rack.fx_chain = Arc::from(chain);
                        Ok(())
                    })
                })?;
            }
            ProjectCommand::SetMacroValue {
                track_id,
                slot,
                value,
            } => {
                if *slot == 0 || *slot > MAX_MACRO_SLOTS {
                    return Err(ProtocolError::Format(FormatError::InvalidMacroSlot(*slot)));
                }
                validate_f64_range("macros.value", *value, 0.0, 1.0)?;
                let rounded = round_norm_f64(*value);
                guard.mutate_target_doc(|doc| {
                    mutate_mock_track_rack(doc, track_id, |rack| {
                        let mut macros = rack.macros.to_vec();
                        if let Some(existing) = macros.iter_mut().find(|m| m.slot == *slot) {
                            existing.value = rounded;
                        } else {
                            let label = DEFAULT_CORE_MACRO_LABELS
                                .get(usize::from(slot.saturating_sub(1)))
                                .copied()
                                .unwrap_or("Macro");
                            macros.push(MacroBinding::new(*slot, label, rounded, Vec::new())?);
                            macros.sort_by_key(|m| m.slot);
                        }
                        *rack = CoreRackSpec::new(
                            rack.instrument.clone(),
                            rack.fx_chain.to_vec(),
                            macros,
                        )?;
                        Ok(())
                    })
                })?;
            }
            ProjectCommand::SetMacroBinding { track_id, binding } => {
                binding.validate()?;
                guard.mutate_target_doc(|doc| {
                    mutate_mock_track_rack(doc, track_id, |rack| {
                        let mut macros = rack.macros.to_vec();
                        if let Some(existing) = macros.iter_mut().find(|m| m.slot == binding.slot) {
                            *existing = binding.clone();
                        } else {
                            macros.push(binding.clone());
                        }
                        *rack = CoreRackSpec::new(
                            rack.instrument.clone(),
                            rack.fx_chain.to_vec(),
                            macros,
                        )?;
                        Ok(())
                    })
                })?;
            }
            ProjectCommand::RemoveMacroBinding { track_id, slot } => {
                if *slot == 0 || *slot > MAX_MACRO_SLOTS {
                    return Err(ProtocolError::Format(FormatError::InvalidMacroSlot(*slot)));
                }
                guard.mutate_target_doc(|doc| {
                    mutate_mock_track_rack(doc, track_id, |rack| {
                        let prev_len = rack.macros.len();
                        let filtered: Vec<MacroBinding> = rack
                            .macros
                            .iter()
                            .filter(|m| m.slot != *slot)
                            .cloned()
                            .collect();
                        if filtered.len() == prev_len {
                            return Err(ProtocolError::NotFound {
                                kind: "MacroSlot",
                                id: slot.to_string(),
                            });
                        }
                        *rack = CoreRackSpec::new(
                            rack.instrument.clone(),
                            rack.fx_chain.to_vec(),
                            filtered,
                        )?;
                        Ok(())
                    })
                })?;
            }
            ProjectCommand::ImportMedia(job) => {
                job.validate()?;
                let media_kind = job.media_kind()?;
                validate_import_target_track(guard.active_doc(), job, media_kind)?;
                let job_owned = job.clone();
                guard.import_jobs.push(job_owned.clone());
                guard.commands.push(cmd);
                let label = file_stem_or_default(&job_owned.source_path, "media");
                let active_stage = if media_kind.is_audio() {
                    JobStage::Decoding
                } else {
                    JobStage::CompilingMidi
                };

                if guard.manual_job_stepping {
                    guard
                        .pending_jobs
                        .insert(job_owned.job_id, PendingMockJob::Import(job_owned.clone()));
                    let initial = JobProgress::new(
                        job_owned.job_id,
                        JobKind::Import,
                        JobStatus::Running,
                        active_stage,
                        25,
                        100,
                        0.25,
                        format!("Importing {label}"),
                        Vec::new(),
                    )?;
                    Self::broadcast(&mut guard, BackendEvent::JobProgressUpdated(initial));
                    return Ok(());
                }

                let mid = JobProgress::new(
                    job_owned.job_id,
                    JobKind::Import,
                    JobStatus::Running,
                    active_stage,
                    50,
                    100,
                    0.5,
                    format!("Importing {label}"),
                    Vec::new(),
                )?;
                Self::broadcast(&mut guard, BackendEvent::JobProgressUpdated(mid));

                let sr = self.telemetry.sample_rate();
                guard.mutate_target_doc(|doc| {
                    apply_mock_import_to_doc(doc, &job_owned, media_kind, sr)
                })?;
                guard.revision_id = guard.revision_id.next();
                let updated = guard.build_snapshot();
                Self::broadcast(&mut guard, BackendEvent::SnapshotUpdated(updated));

                let done = JobProgress::new(
                    job_owned.job_id,
                    JobKind::Import,
                    JobStatus::Completed,
                    JobStage::Completed,
                    100,
                    100,
                    1.0,
                    format!("Imported {label}"),
                    Vec::new(),
                )?;
                Self::broadcast(&mut guard, BackendEvent::JobProgressUpdated(done));
                return Ok(());
            }
            ProjectCommand::UpsertAudioClip { track_id, clip } => {
                clip.validate()?;
                guard.mutate_target_doc(|doc| {
                    let mut track_list = doc.tracks.to_vec();
                    let track_slot = track_list
                        .iter_mut()
                        .find(|t| t.id == *track_id)
                        .ok_or_else(|| ProtocolError::NotFound {
                            kind: "TrackId",
                            id: track_id.to_string(),
                        })?;
                    if track_slot.kind != TrackKind::Audio {
                        return Err(ProtocolError::Format(FormatError::NonAudioTrackClips {
                            track_id: track_id.to_string(),
                            kind: track_slot.kind,
                        }));
                    }
                    let mut clips = track_slot.audio_clips.to_vec();
                    if let Some(existing) = clips.iter_mut().find(|c| c.id == clip.id) {
                        *existing = Arc::new(clip.clone());
                    } else {
                        clips.push(Arc::new(clip.clone()));
                    }
                    clips.sort_by(|a, b| {
                        a.start_tick
                            .cmp(&b.start_tick)
                            .then_with(|| a.id.cmp(&b.id))
                    });
                    let mut updated_track = (**track_slot).clone();
                    updated_track.audio_clips = Arc::from(clips);
                    updated_track.validate()?;
                    *track_slot = Arc::new(updated_track);
                    doc.tracks = Arc::from(track_list);
                    Ok(())
                })?;
            }
            ProjectCommand::RemoveAudioClip { track_id, clip_id } => {
                guard.mutate_target_doc(|doc| {
                    let mut track_list = doc.tracks.to_vec();
                    let track_slot = track_list
                        .iter_mut()
                        .find(|t| t.id == *track_id)
                        .ok_or_else(|| ProtocolError::NotFound {
                            kind: "TrackId",
                            id: track_id.to_string(),
                        })?;
                    if track_slot.kind != TrackKind::Audio {
                        return Err(ProtocolError::Format(FormatError::NonAudioTrackClips {
                            track_id: track_id.to_string(),
                            kind: track_slot.kind,
                        }));
                    }
                    let prev_len = track_slot.audio_clips.len();
                    let filtered: Vec<Arc<AudioClipSnapshot>> = track_slot
                        .audio_clips
                        .iter()
                        .filter(|c| c.id != *clip_id)
                        .cloned()
                        .collect();
                    if filtered.len() == prev_len {
                        return Err(ProtocolError::NotFound {
                            kind: "ClipId",
                            id: clip_id.to_string(),
                        });
                    }
                    let mut updated_track = (**track_slot).clone();
                    updated_track.audio_clips = Arc::from(filtered);
                    *track_slot = Arc::new(updated_track);
                    doc.tracks = Arc::from(track_list);
                    Ok(())
                })?;
            }
            ProjectCommand::ExportMedia(job) => {
                job.validate()?;
                let job_owned = job.clone();
                guard.export_jobs.push(job_owned.clone());
                guard.commands.push(cmd);

                if guard.manual_job_stepping {
                    guard
                        .pending_jobs
                        .insert(job_owned.job_id, PendingMockJob::Export(job_owned.clone()));
                    let initial = JobProgress::new(
                        job_owned.job_id,
                        JobKind::Export,
                        JobStatus::Running,
                        JobStage::RenderingAudio,
                        25,
                        100,
                        0.25,
                        "Rendering offline export",
                        Vec::new(),
                    )?;
                    Self::broadcast(&mut guard, BackendEvent::JobProgressUpdated(initial));
                    return Ok(());
                }

                let mid = JobProgress::new(
                    job_owned.job_id,
                    JobKind::Export,
                    JobStatus::Running,
                    JobStage::RenderingAudio,
                    50,
                    100,
                    0.5,
                    "Rendering offline export",
                    Vec::new(),
                )?;
                Self::broadcast(&mut guard, BackendEvent::JobProgressUpdated(mid));

                let paths = mock_export_output_paths(guard.active_doc(), &job_owned);
                let done = JobProgress::new(
                    job_owned.job_id,
                    JobKind::Export,
                    JobStatus::Completed,
                    JobStage::Completed,
                    100,
                    100,
                    1.0,
                    format!("Exported {} artifact(s)", paths.len()),
                    paths,
                )?;
                Self::broadcast(&mut guard, BackendEvent::JobProgressUpdated(done));
                return Ok(());
            }
            ProjectCommand::CancelJob { job_id } => {
                if job_id.as_u64() == 0 {
                    return Err(ProtocolError::Format(FormatError::InvalidJobSpec(
                        "cancel job_id must be >= 1",
                    )));
                }
                let target_job_id = *job_id;
                guard.cancelled_jobs.push(target_job_id);
                guard.commands.push(cmd);
                let kind = match guard.pending_jobs.remove(&target_job_id) {
                    Some(PendingMockJob::Import(_)) => JobKind::Import,
                    Some(PendingMockJob::Export(_)) => JobKind::Export,
                    None => {
                        if guard.import_jobs.iter().any(|j| j.job_id == target_job_id) {
                            JobKind::Import
                        } else {
                            JobKind::Export
                        }
                    }
                };
                let cancelled = JobProgress::new(
                    target_job_id,
                    kind,
                    JobStatus::Cancelled,
                    JobStage::Cancelled,
                    0,
                    100,
                    0.0,
                    format!("Cancelled {target_job_id}"),
                    Vec::new(),
                )?;
                Self::broadcast(&mut guard, BackendEvent::JobProgressUpdated(cancelled));
                return Ok(());
            }
            ProjectCommand::BeginPreview { summary } => {
                let label: Arc<str> = if summary.trim().is_empty() {
                    Arc::from("Studio Crew Preview")
                } else {
                    Arc::from(summary.trim())
                };
                if guard.preview_doc.is_none() {
                    let fork = guard.base_doc.clone();
                    let base_rev = guard.revision_id;
                    guard.preview_doc = Some(MockPreviewState {
                        doc: fork,
                        summary: label,
                        base_revision: base_rev,
                        acoustic: PreviewAcousticUpdate::default(),
                    });
                } else if let Some(ref mut preview) = guard.preview_doc {
                    preview.summary = label;
                }
                guard.active_ab_slot = AbSlot::PreviewB;
            }
            ProjectCommand::SetAbSlot(slot) => {
                guard.active_ab_slot = *slot;
            }
            ProjectCommand::ToggleAbSlot => {
                guard.active_ab_slot = guard.active_ab_slot.toggle();
            }
            ProjectCommand::AcceptPreview => {
                if let Some(preview) = guard.preview_doc.take() {
                    guard.record_undo();
                    guard.base_doc = preview.doc;
                }
                guard.active_ab_slot = AbSlot::OriginalA;
            }
            ProjectCommand::RevertPreview => {
                guard.preview_doc = None;
                guard.active_ab_slot = AbSlot::OriginalA;
            }
            ProjectCommand::Undo => {
                if guard.preview_doc.is_some() {
                    return Err(ProtocolError::InvalidCommand(
                        "cannot Undo while a preview branch is pending; AcceptPreview or RevertPreview first"
                            .to_owned(),
                    ));
                }
                if let Some(prev) = guard.undo_stack.pop_back() {
                    let current = guard.base_doc.clone();
                    guard.redo_stack.push(current);
                    guard.base_doc = prev;
                }
            }
            ProjectCommand::Redo => {
                if guard.preview_doc.is_some() {
                    return Err(ProtocolError::InvalidCommand(
                        "cannot Redo while a preview branch is pending; AcceptPreview or RevertPreview first"
                            .to_owned(),
                    ));
                }
                if let Some(next) = guard.redo_stack.pop() {
                    if guard.undo_stack.len() >= DEFAULT_MAX_UNDO_DEPTH {
                        let _ = guard.undo_stack.pop_front();
                    }
                    let current = guard.base_doc.clone();
                    guard.undo_stack.push_back(current);
                    guard.base_doc = next;
                }
            }
            ProjectCommand::OpenProject { path } | ProjectCommand::SaveProject { path } => {
                if path.as_os_str().is_empty() {
                    return Err(ProtocolError::InvalidCommand(
                        "project folder path must not be empty".to_owned(),
                    ));
                }
            }
            ProjectCommand::SetAcpHarness(kind) => {
                let next_kind = *kind;
                guard.selected_harness = next_kind;
                guard.commands.push(cmd);
                Self::broadcast(&mut guard, BackendEvent::HarnessSelected(next_kind));
                return Ok(());
            }
            ProjectCommand::SelectQuickChoice(reply) => {
                reply.validate()?;
                guard.quick_choice_replies.push(reply.clone());
                guard.commands.push(cmd);
                return Ok(());
            }
            ProjectCommand::CancelCrewTurn { turn_id } => {
                let target_turn = *turn_id;
                guard.cancelled_turns.push(target_turn);
                guard.commands.push(cmd);
                return Ok(());
            }
            ProjectCommand::AddSampleFolder { path } => {
                if path.as_os_str().is_empty() || path.to_str().is_some_and(|s| s.trim().is_empty())
                {
                    return Err(ProtocolError::Format(FormatError::EmptyField {
                        field: "sample_folder.path",
                    }));
                }
                let mut next_folders = guard.sample_folders.clone();
                let mut next_seq = guard.next_folder_seq;
                if !next_folders.iter().any(|f| f.path == *path) {
                    let (seq, folder_id) = loop {
                        let seq = next_seq;
                        next_seq = next_seq.saturating_add(1);
                        let candidate = format!("folder-{seq:03}");
                        if !next_folders.iter().any(|f| f.folder_id == candidate) {
                            break (seq, candidate);
                        }
                    };
                    let folder = SampleFolderSpec::new(
                        folder_id,
                        path.clone(),
                        true,
                        guard.mock_samples.len() as u64,
                        Some(1_700_000_000_000 + seq),
                    )?;
                    next_folders.push(folder);
                }
                let total = guard.mock_samples.len() as u64;
                let mut next_status = guard.catalog_status.clone();
                next_status.is_scanning = false;
                next_status.active_job_id = None;
                next_status.scanned_files = total;
                next_status.total_files = total;
                next_status.indexed_samples = total;
                let state = SampleCatalogState::new(next_folders, next_status)?;
                guard.sample_folders = state.folders.clone();
                guard.catalog_status = state.status.clone();
                guard.next_folder_seq = next_seq;
                guard.commands.push(cmd);
                Self::broadcast(&mut guard, BackendEvent::SampleCatalogUpdated(state));
                return Ok(());
            }
            ProjectCommand::RemoveSampleFolder { folder_id } => {
                if folder_id.trim().is_empty() {
                    return Err(ProtocolError::Format(FormatError::EmptyField {
                        field: "sample_folder.folder_id",
                    }));
                }
                let target = folder_id.trim();
                let mut next_folders = guard.sample_folders.clone();
                next_folders.retain(|f| f.folder_id != target);
                let state = SampleCatalogState::new(next_folders, guard.catalog_status.clone())?;
                guard.sample_folders = state.folders.clone();
                guard.catalog_status = state.status.clone();
                guard.commands.push(cmd);
                Self::broadcast(&mut guard, BackendEvent::SampleCatalogUpdated(state));
                return Ok(());
            }
            ProjectCommand::RescanSampleCatalog { job_id } => {
                if job_id.is_some_and(|id| id.as_u64() == 0) {
                    return Err(ProtocolError::Format(FormatError::InvalidJobSpec(
                        "rescan job_id must be >= 1",
                    )));
                }
                let total = guard.mock_samples.len() as u64;
                let mut next_folders = guard.sample_folders.clone();
                for folder in &mut next_folders {
                    if folder.enabled {
                        folder.indexed_count = total;
                        folder.last_scanned_epoch_ms = Some(1_700_000_100_000);
                    }
                }
                let mut next_status = guard.catalog_status.clone();
                next_status.is_scanning = false;
                next_status.active_job_id = None;
                next_status.scanned_files = total;
                next_status.total_files = total;
                next_status.indexed_samples = total;
                let state = SampleCatalogState::new(next_folders, next_status)?;
                guard.sample_folders = state.folders.clone();
                guard.catalog_status = state.status.clone();
                guard.commands.push(cmd);
                Self::broadcast(&mut guard, BackendEvent::SampleCatalogUpdated(state));
                return Ok(());
            }
            ProjectCommand::QuerySampleCatalog(query) => {
                query.validate()?;
                let matches = run_mock_sample_query(&guard.mock_samples, query);
                let response = SampleSearchResponse::new(query.clone(), matches, 250)?;
                guard.commands.push(cmd);
                Self::broadcast(&mut guard, BackendEvent::SampleSearchResults(response));
                return Ok(());
            }
            ProjectCommand::AuditionSample {
                sample_id,
                path,
                gain_db,
            } => {
                let state =
                    SampleAuditionState::playing(sample_id.clone(), path.clone(), None, *gain_db)?;
                guard.audition_state = state.clone();
                guard.commands.push(cmd);
                Self::broadcast(&mut guard, BackendEvent::SampleAuditionStateChanged(state));
                return Ok(());
            }
            ProjectCommand::StopSampleAudition => {
                let state = SampleAuditionState::stopped();
                guard.audition_state = state.clone();
                guard.commands.push(cmd);
                Self::broadcast(&mut guard, BackendEvent::SampleAuditionStateChanged(state));
                return Ok(());
            }
            ProjectCommand::SetDrumPadSample {
                track_id,
                pad_index,
                sample_path,
                sample_name,
                sample_sha256,
            } => {
                if usize::from(*pad_index) >= DRUM_PAD_COUNT {
                    return Err(ProtocolError::Format(FormatError::OutOfRange {
                        field: "drum_pad.pad_index",
                        value: f64::from(*pad_index),
                        min: 0.0,
                        max: (DRUM_PAD_COUNT - 1) as f64,
                    }));
                }
                let path_str = sample_path.to_str().unwrap_or_default().trim();
                if path_str.is_empty() {
                    return Err(ProtocolError::Format(FormatError::EmptyField {
                        field: "drum_pad.sample_path",
                    }));
                }
                let binding = DrumPadBinding::new(
                    *pad_index,
                    Arc::<str>::from(path_str),
                    sample_name.as_deref().map(Arc::from),
                    sample_sha256.as_deref().map(Arc::from),
                )?;
                let track_id = track_id.clone();
                guard.mutate_target_doc(|doc| {
                    mutate_mock_track_rack(doc, &track_id, |rack| {
                        if rack.instrument.kind
                            != RackInstrumentKind::Core(CoreInstrumentKind::Drum)
                        {
                            return Err(ProtocolError::InvalidCommand(format!(
                                "track '{track_id}' instrument is not IsorDrum"
                            )));
                        }
                        rack.instrument.set_drum_pad_sample(binding)?;
                        Ok(())
                    })
                })?;
            }
            ProjectCommand::ClearDrumPadSample {
                track_id,
                pad_index,
            } => {
                if usize::from(*pad_index) >= DRUM_PAD_COUNT {
                    return Err(ProtocolError::Format(FormatError::OutOfRange {
                        field: "drum_pad.pad_index",
                        value: f64::from(*pad_index),
                        min: 0.0,
                        max: (DRUM_PAD_COUNT - 1) as f64,
                    }));
                }
                let pad_index = *pad_index;
                let track_id = track_id.clone();
                guard.mutate_target_doc(|doc| {
                    mutate_mock_track_rack(doc, &track_id, |rack| {
                        if rack.instrument.kind
                            != RackInstrumentKind::Core(CoreInstrumentKind::Drum)
                        {
                            return Err(ProtocolError::InvalidCommand(format!(
                                "track '{track_id}' instrument is not IsorDrum"
                            )));
                        }
                        let _ = rack.instrument.clear_drum_pad_sample(pad_index)?;
                        Ok(())
                    })
                })?;
            }
        }

        guard.revision_id = guard.revision_id.next();
        guard.commands.push(cmd);
        let updated = guard.build_snapshot();
        Self::broadcast(&mut guard, BackendEvent::SnapshotUpdated(updated));
        Ok(())
    }

    fn submit_chat_turn(&self, req: CrewChatRequest) -> Result<TurnId, ProtocolError> {
        req.validate()?;
        let turn_id = TurnId(self.next_turn_id.fetch_add(1, Ordering::Relaxed));
        let role = req.explicit_target.unwrap_or(CrewRole::Producer);
        let mut guard = lock_unpoisoned(&self.inner);
        guard.chat_requests.push((turn_id, req));
        Self::broadcast(&mut guard, BackendEvent::TurnStarted { turn_id, role });
        Ok(turn_id)
    }

    fn subscribe_events(&self) -> async_channel::Receiver<BackendEvent> {
        let mut guard = lock_unpoisoned(&self.inner);
        let (tx, rx) = async_channel::bounded(guard.event_capacity);
        let _ = tx.force_send(BackendEvent::SnapshotUpdated(guard.build_snapshot()));
        guard.subscribers.push(tx);
        rx
    }
}

fn default_mock_catalog_samples() -> Vec<SampleMatch> {
    let entries = [
        SampleMatch::with_acoustics(
            "mock-kick-808",
            "808 Deep Sub Kick",
            "/samples/drums/808_deep_sub_kick.wav",
            Some(SampleCategory::Kick.as_str().to_owned()),
            Some(120.0),
            Some("C".to_owned()),
            1.0,
            Some("a".repeat(64)),
            Some(420),
            Some(48_000),
            Some(-8.4),
            Some(420.0),
            Some(11.8),
            Some(36),
            vec![
                "kick".to_owned(),
                "808".to_owned(),
                "sub".to_owned(),
                "dark".to_owned(),
            ],
        ),
        SampleMatch::with_acoustics(
            "mock-snare-crisp",
            "Crisp Studio Snare",
            "/samples/drums/crisp_studio_snare.wav",
            Some(SampleCategory::Snare.as_str().to_owned()),
            Some(124.0),
            Some("D".to_owned()),
            1.0,
            Some("b".repeat(64)),
            Some(310),
            Some(48_000),
            Some(-10.2),
            Some(2_150.0),
            Some(14.5),
            Some(38),
            vec!["snare".to_owned(), "crisp".to_owned(), "warm".to_owned()],
        ),
        SampleMatch::with_acoustics(
            "mock-hihat-bright",
            "Bright Closed Hat",
            "/samples/drums/bright_closed_hat.wav",
            Some(SampleCategory::HiHat.as_str().to_owned()),
            None,
            None,
            1.0,
            Some("c".repeat(64)),
            Some(95),
            Some(48_000),
            Some(-14.0),
            Some(6_400.0),
            Some(15.2),
            None,
            vec!["hihat".to_owned(), "bright".to_owned(), "tight".to_owned()],
        ),
        SampleMatch::with_acoustics(
            "mock-clap-tight",
            "Tight Analog Clap",
            "/samples/drums/tight_analog_clap.wav",
            Some(SampleCategory::Clap.as_str().to_owned()),
            None,
            None,
            1.0,
            Some("d".repeat(64)),
            Some(260),
            Some(48_000),
            Some(-11.5),
            Some(2_680.0),
            Some(13.1),
            None,
            vec!["clap".to_owned(), "analog".to_owned(), "warm".to_owned()],
        ),
        SampleMatch::with_acoustics(
            "mock-loop-120",
            "Dusty Break Loop 120",
            "/samples/loops/dusty_break_120.wav",
            Some(SampleCategory::Loop.as_str().to_owned()),
            Some(120.0),
            Some("Am".to_owned()),
            1.0,
            Some("e".repeat(64)),
            Some(4_000),
            Some(48_000),
            Some(-12.6),
            Some(1_850.0),
            Some(8.4),
            Some(57),
            vec![
                "loop".to_owned(),
                "break".to_owned(),
                "120bpm".to_owned(),
                "warm".to_owned(),
            ],
        ),
    ];
    entries.into_iter().flatten().collect()
}

fn run_mock_sample_query(samples: &[SampleMatch], query: &SampleCatalogQuery) -> Vec<SampleMatch> {
    let q_trimmed = query.query.trim().to_ascii_lowercase();
    let match_all = q_trimmed.is_empty() || q_trimmed == "*";
    let terms: Vec<&str> = q_trimmed.split_whitespace().collect();
    let key_filter = query
        .target_key
        .as_deref()
        .map(|k| k.trim().to_ascii_lowercase());

    let mut scored: Vec<(f32, &SampleMatch)> = Vec::new();
    for sample in samples {
        if let Some(cat) = query.category
            && sample.parsed_category() != cat
        {
            continue;
        }
        let hay_name = sample.name.to_ascii_lowercase();
        let hay_path = sample.path.to_ascii_lowercase();
        let hay_cat = sample
            .category
            .as_deref()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let hay_tags = sample.tags.join(" ").to_ascii_lowercase();

        let mut score = if match_all { 1.0_f32 } else { 0.0_f32 };
        if !match_all {
            for term in &terms {
                if hay_name.contains(term) {
                    score += 3.0;
                }
                if hay_tags.contains(term) {
                    score += 2.0;
                }
                if hay_cat.contains(term) {
                    score += 1.5;
                }
                if hay_path.contains(term) {
                    score += 1.0;
                }
            }
        }
        if score <= 0.0 {
            continue;
        }
        if let (Some(target_bpm), Some(rec_bpm)) = (query.target_bpm, sample.bpm) {
            let best_diff = (target_bpm - rec_bpm)
                .abs()
                .min((target_bpm - rec_bpm * 2.0).abs())
                .min((target_bpm - rec_bpm * 0.5).abs()) as f32;
            score += (2.0 - (best_diff / 10.0)).max(0.0);
        }
        if let (Some(target_k), Some(rec_k)) = (key_filter.as_deref(), sample.key.as_deref())
            && rec_k.to_ascii_lowercase().starts_with(target_k)
        {
            score += 1.5;
        }
        scored.push((score, sample));
    }

    scored.sort_by(|a, b| {
        b.0.total_cmp(&a.0)
            .then_with(|| a.1.sample_id.cmp(&b.1.sample_id))
    });

    scored
        .into_iter()
        .take(query.limit)
        .map(|(score, sample)| {
            let mut m = sample.clone();
            m.score = (score * 1000.0).round() / 1000.0;
            m
        })
        .collect()
}
