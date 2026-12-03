use std::collections::VecDeque;
use std::sync::atomic::{AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use isor_core::{DEFAULT_SAMPLE_RATE, MAX_BPM, MIN_BPM, RevisionId, TimeSignature};

use crate::StudioBackendHandle;
use crate::commands::{
    BackendEvent, CrewChatRequest, CrewRole, DEFAULT_EVENT_CHANNEL_CAPACITY,
    DEFAULT_MAX_UNDO_DEPTH, ProjectCommand, ProtocolError, TurnId,
};
use crate::format::{
    FormatError, MAX_CEILING_DBTP, MAX_GAIN_DB, MAX_HPF_HZ, MIN_CEILING_DBTP, MIN_GAIN_DB,
    MIN_HPF_HZ, round_bpm, round_db_f32, validate_f32_range,
};
use crate::snapshot::{
    AbSlot, ChordEvent, LoopRange, MasterBusSnapshot, MusicalDiffSummary, SessionViewSnapshot,
    SongSection, TrackSnapshot, TransportMeta,
};
use crate::telemetry::{RealtimeTelemetryReader, StereoPeakRms};

/// Maximum pre-allocated meter slots in [`MockTelemetry`] (zero-alloc, wait-free atomic reads).
pub const MOCK_MAX_TRACK_METERS: usize = 64;

struct AtomicMeterSlot {
    peak_l_bits: AtomicU32,
    peak_r_bits: AtomicU32,
    rms_l_bits: AtomicU32,
    rms_r_bits: AtomicU32,
}

impl AtomicMeterSlot {
    const fn zero() -> Self {
        Self {
            peak_l_bits: AtomicU32::new(0),
            peak_r_bits: AtomicU32::new(0),
            rms_l_bits: AtomicU32::new(0),
            rms_r_bits: AtomicU32::new(0),
        }
    }

    fn store(&self, meter: StereoPeakRms) {
        self.peak_l_bits
            .store(meter.peak_l.to_bits(), Ordering::Relaxed);
        self.peak_r_bits
            .store(meter.peak_r.to_bits(), Ordering::Relaxed);
        self.rms_l_bits
            .store(meter.rms_l.to_bits(), Ordering::Relaxed);
        self.rms_r_bits
            .store(meter.rms_r.to_bits(), Ordering::Relaxed);
    }

    fn load(&self) -> StereoPeakRms {
        StereoPeakRms {
            peak_l: f32::from_bits(self.peak_l_bits.load(Ordering::Relaxed)),
            peak_r: f32::from_bits(self.peak_r_bits.load(Ordering::Relaxed)),
            rms_l: f32::from_bits(self.rms_l_bits.load(Ordering::Relaxed)),
            rms_r: f32::from_bits(self.rms_r_bits.load(Ordering::Relaxed)),
        }
    }
}

/// Deterministic lock-free [`RealtimeTelemetryReader`] implementation for headless `#[gpui::test]` suites.
pub struct MockTelemetry {
    playhead_samples: AtomicU64,
    sample_rate: AtomicU32,
    rt_cpu_load_permille: AtomicU16,
    meters: [AtomicMeterSlot; MOCK_MAX_TRACK_METERS],
}

impl MockTelemetry {
    #[must_use]
    pub fn new(sample_rate: u32) -> Self {
        Self {
            playhead_samples: AtomicU64::new(0),
            sample_rate: AtomicU32::new(sample_rate.max(1)),
            rt_cpu_load_permille: AtomicU16::new(0),
            meters: std::array::from_fn(|_| AtomicMeterSlot::zero()),
        }
    }

    pub fn set_playhead_samples(&self, samples: u64) {
        self.playhead_samples.store(samples, Ordering::Relaxed);
    }

    pub fn set_sample_rate(&self, sample_rate: u32) {
        self.sample_rate
            .store(sample_rate.max(1), Ordering::Relaxed);
    }

    pub fn set_rt_cpu_load_permille(&self, permille: u16) {
        self.rt_cpu_load_permille.store(permille, Ordering::Relaxed);
    }

    pub fn set_track_meters(&self, meters: &[StereoPeakRms]) {
        for (idx, slot) in self.meters.iter().enumerate() {
            let value = meters.get(idx).copied().unwrap_or_default();
            slot.store(value);
        }
    }
}

impl Default for MockTelemetry {
    fn default() -> Self {
        Self::new(DEFAULT_SAMPLE_RATE)
    }
}

impl RealtimeTelemetryReader for MockTelemetry {
    fn playhead_samples(&self) -> u64 {
        self.playhead_samples.load(Ordering::Relaxed)
    }

    fn sample_rate(&self) -> u32 {
        self.sample_rate.load(Ordering::Relaxed)
    }

    fn read_track_meters(&self, out: &mut [StereoPeakRms]) {
        for (idx, dst) in out.iter_mut().enumerate() {
            *dst = match self.meters.get(idx) {
                Some(slot) => slot.load(),
                None => StereoPeakRms::default(),
            };
        }
    }

    fn rt_cpu_load_permille(&self) -> u16 {
        self.rt_cpu_load_permille.load(Ordering::Relaxed)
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

struct MockInner {
    revision_id: RevisionId,
    is_playing: bool,
    loop_range: Option<LoopRange>,
    active_ab_slot: AbSlot,
    base_doc: MockDocState,
    preview_doc: Option<(MockDocState, Arc<str>, RevisionId)>,
    undo_stack: VecDeque<MockDocState>,
    redo_stack: Vec<MockDocState>,
    commands: Vec<ProjectCommand>,
    chat_requests: Vec<(TurnId, CrewChatRequest)>,
    subscribers: Vec<async_channel::Sender<BackendEvent>>,
    event_capacity: usize,
}

impl MockInner {
    fn active_doc(&self) -> &MockDocState {
        if self.active_ab_slot == AbSlot::PreviewB
            && let Some((ref preview, _, _)) = self.preview_doc
        {
            return preview;
        }
        &self.base_doc
    }

    fn build_snapshot(&self) -> SessionViewSnapshot {
        let doc = self.active_doc();
        let pending_diff = self.preview_doc.as_ref().map(|(_, summary, base_rev)| {
            Arc::new(MusicalDiffSummary {
                base_revision: *base_rev,
                preview_revision: self.revision_id,
                summary: Arc::clone(summary),
                integrated_lufs: None,
                true_peak_dbtp: None,
                clipped_samples: 0,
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
            && let Some((ref mut preview, _, _)) = self.preview_doc
        {
            let mut next = preview.clone();
            f(&mut next)?;
            *preview = next;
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
            let summary = initial_snapshot
                .pending_diff
                .as_ref()
                .map_or_else(|| Arc::from("Pending preview"), |d| Arc::clone(&d.summary));
            Some((
                base_doc.clone(),
                summary,
                initial_snapshot.revision_id,
            ))
        } else {
            None
        };
        Self {
            telemetry: Arc::new(MockTelemetry::default()),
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
                chat_requests: Vec::new(),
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
    pub fn recorded_chat_turns(&self) -> Vec<(TurnId, CrewChatRequest)> {
        lock_unpoisoned(&self.inner).chat_requests.clone()
    }

    pub fn push_snapshot(&self, next: SessionViewSnapshot) {
        let mut guard = lock_unpoisoned(&self.inner);
        guard.revision_id = next.revision_id;
        guard.is_playing = next.transport.is_playing;
        guard.loop_range = next.transport.loop_range;
        guard.active_ab_slot = next.active_ab_slot;
        guard.base_doc = MockDocState::from_snapshot(&next);
        guard.preview_doc = next.has_pending_preview.then(|| {
            let summary = next
                .pending_diff
                .as_ref()
                .map_or_else(|| Arc::from("Pending preview"), |d| Arc::clone(&d.summary));
            (guard.base_doc.clone(), summary, next.revision_id)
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
            }
            ProjectCommand::Seek(pos) => {
                self.telemetry.set_playhead_samples(pos.as_u64());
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
                    let slot = list
                        .iter_mut()
                        .find(|t| t.id == *track_id)
                        .ok_or_else(|| ProtocolError::NotFound {
                            kind: "TrackId",
                            id: track_id.to_string(),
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
                    let from_idx = list
                        .iter()
                        .position(|t| t.id == *track_id)
                        .ok_or_else(|| ProtocolError::NotFound {
                            kind: "TrackId",
                            id: track_id.to_string(),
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
                        if t.sidechain
                            .as_ref()
                            .is_some_and(|sc| sc.source_track_id == *track_id)
                        {
                            let mut cleaned = (**t).clone();
                            cleaned.sidechain = None;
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
                    let slot = list
                        .iter_mut()
                        .find(|t| t.id == *track_id)
                        .ok_or_else(|| ProtocolError::NotFound {
                            kind: "TrackId",
                            id: track_id.to_string(),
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
                    let slot = list
                        .iter_mut()
                        .find(|t| t.id == *track_id)
                        .ok_or_else(|| ProtocolError::NotFound {
                            kind: "TrackId",
                            id: track_id.to_string(),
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
                    let slot = list
                        .iter_mut()
                        .find(|t| t.id == *track_id)
                        .ok_or_else(|| ProtocolError::NotFound {
                            kind: "TrackId",
                            id: track_id.to_string(),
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
                    let slot = list
                        .iter_mut()
                        .find(|t| t.id == *track_id)
                        .ok_or_else(|| ProtocolError::NotFound {
                            kind: "TrackId",
                            id: track_id.to_string(),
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
                    let slot = list
                        .iter_mut()
                        .find(|t| t.id == *track_id)
                        .ok_or_else(|| ProtocolError::NotFound {
                            kind: "TrackId",
                            id: track_id.to_string(),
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
                    let slot = list
                        .iter_mut()
                        .find(|t| t.id == *track_id)
                        .ok_or_else(|| ProtocolError::NotFound {
                            kind: "TrackId",
                            id: track_id.to_string(),
                        })?;
                    let mut updated = (**slot).clone();
                    updated.sidechain = sidechain.clone();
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
                    if chord.position.beat > ts.numerator()
                        || chord.position.tick >= ticks_per_beat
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
            ProjectCommand::BeginPreview { summary } => {
                let label: Arc<str> = if summary.trim().is_empty() {
                    Arc::from("Studio Crew Preview")
                } else {
                    Arc::from(summary.trim())
                };
                if guard.preview_doc.is_none() {
                    let fork = guard.base_doc.clone();
                    let base_rev = guard.revision_id;
                    guard.preview_doc = Some((fork, label, base_rev));
                } else if let Some((_, ref mut existing_label, _)) = guard.preview_doc {
                    *existing_label = label;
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
                if let Some((preview, _, _)) = guard.preview_doc.take() {
                    guard.record_undo();
                    guard.base_doc = preview;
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
        }

        guard.revision_id = guard.revision_id.next();
        guard.commands.push(cmd);
        let updated = guard.build_snapshot();
        Self::broadcast(&mut guard, BackendEvent::SnapshotUpdated(updated));
        Ok(())
    }

    fn submit_chat_turn(&self, req: CrewChatRequest) -> Result<TurnId, ProtocolError> {
        if req.prompt.trim().is_empty() {
            return Err(ProtocolError::InvalidCommand(
                "chat prompt must not be empty".to_owned(),
            ));
        }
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
