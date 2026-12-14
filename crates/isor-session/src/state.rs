use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use isor_core::{
    BarBeat, ClipId, CoreError, DEFAULT_BPM, DEFAULT_PPQ, DEFAULT_SAMPLE_RATE, DeviceId, MAX_BPM,
    MAX_PPQ, MIN_BPM, NoteId, Pitch, RevisionId, SamplePos, Scale, SectionId, TempoMap, Tick,
    TimeSignature, TrackId,
};
use isor_protocol::{
    AbSlot, AcpHarnessKind, AudioClipSnapshot, AudioClipTomlDto, AutomationLaneSnapshot,
    ChordEvent, ChordTrackTomlDto, CompiledMidiClip, CoreInstrumentKind, CoreRackSpec,
    DEFAULT_CORE_MACRO_LABELS, DEFAULT_MAX_UNDO_DEPTH, DRUM_PAD_COUNT, DrumPadBinding, FormatError,
    HumanizeSpec, ISOR_SCHEMA_VERSION, ImportJob, ImportMediaKind, KeySignatureTomlDto,
    LiveMidiMessage, LoopRange, MAX_GAIN_DB, MAX_HPF_HZ, MAX_MACRO_SLOTS, MAX_RACK_PARAM_VALUE,
    MIN_GAIN_DB, MIN_HPF_HZ, MIN_RACK_PARAM_VALUE, MacroBinding, MacroTargetDevice, MacroTargetRef,
    MasterBusSnapshot, MasterBusTomlDto, MidiNotePatch, MidiNoteSpec, MixerStripTomlDto,
    MixerTomlDto, MusicalDiffSummary, PreviewAcousticUpdate, ProjectCommand, ProtocolError,
    RACKS_DIR, RackFxSpec, RackInstrumentKind, RackInstrumentSpec, SCORES_DIR, SampleAuditionState,
    ScoreClipMode, ScoreDiagnostic, SectionTomlDto, SectionUpsertSpec, SendRoute, SessionTomlDto,
    SessionViewSnapshot, SidechainRoute, SidechainSourceTomlDto, SongSection, TrackKind,
    TrackSnapshot, TrackTomlDto, TransportMeta, round_bpm, round_db_f32, round_norm_f64,
    topological_sidechain_order,
};
use isor_score::{
    AuthoredNoteInput, CANONICAL_GROOVES, ScoreCompileContext, compile_score,
    humanize_authored_notes, is_clip_loop_periodic, rehumanize_clip, validate_clip_scale_lock,
    validate_clips_scale_lock, validate_groove_name,
};
use serde::{Deserialize, Serialize};

use crate::error::SessionError;
use crate::media::{import_audio_file, import_smf_bytes_to_clip};
use crate::persistence::{clean_preview_staging_dir, load_isor_folder, save_isor_folder};

/// Structural-sharing per-track state stored in [`SessionState`] and shared `O(1)` with [`SessionViewSnapshot`].
pub type TrackState = TrackSnapshot;

fn default_sample_rate() -> u32 {
    DEFAULT_SAMPLE_RATE
}

#[derive(Clone, Debug, Deserialize)]
struct RawSessionState {
    title: Arc<str>,
    bpm: f64,
    time_signature: TimeSignature,
    ppq: u32,
    #[serde(default = "default_sample_rate")]
    sample_rate: u32,
    scale: Scale,
    master: MasterBusSnapshot,
    #[serde(default)]
    sections: Vec<SongSection>,
    #[serde(default)]
    chords: Vec<ChordEvent>,
    #[serde(default)]
    tracks: Vec<TrackState>,
}

#[derive(Clone, Debug, Serialize)]
struct SerializableSessionState<'a> {
    title: &'a str,
    bpm: f64,
    time_signature: TimeSignature,
    ppq: u32,
    sample_rate: u32,
    scale: Scale,
    master: MasterBusSnapshot,
    sections: &'a [SongSection],
    chords: &'a [ChordEvent],
    tracks: Vec<&'a TrackState>,
}

/// Immutable, `Arc`-backed musical document state supporting `O(1)` cloning, Undo/Redo, and A/B Preview forks.
#[derive(Clone, Debug, Deserialize)]
#[serde(try_from = "RawSessionState")]
pub struct SessionState {
    title: Arc<str>,
    bpm: f64,
    time_signature: TimeSignature,
    ppq: u32,
    scale: Scale,
    tempo_map: Arc<TempoMap>,
    master: MasterBusSnapshot,
    sections: Arc<[SongSection]>,
    chords: Arc<[ChordEvent]>,
    tracks: Arc<[Arc<TrackState>]>,
    default_loop_range: Option<LoopRange>,
}

impl PartialEq for SessionState {
    fn eq(&self, other: &Self) -> bool {
        self.title == other.title
            && self.bpm == other.bpm
            && self.time_signature == other.time_signature
            && self.ppq == other.ppq
            && self.scale == other.scale
            && self.tempo_map == other.tempo_map
            && self.master == other.master
            && self.sections == other.sections
            && self.chords == other.chords
            && self.tracks == other.tracks
    }
}

impl Serialize for SessionState {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let tracks: Vec<&TrackState> = self.tracks.iter().map(AsRef::as_ref).collect();
        let dto = SerializableSessionState {
            title: &self.title,
            bpm: self.bpm,
            time_signature: self.time_signature,
            ppq: self.ppq,
            sample_rate: self.tempo_map.sample_rate(),
            scale: self.scale,
            master: self.master,
            sections: &self.sections,
            chords: &self.chords,
            tracks,
        };
        dto.serialize(serializer)
    }
}

impl TryFrom<RawSessionState> for SessionState {
    type Error = SessionError;

    fn try_from(raw: RawSessionState) -> Result<Self, Self::Error> {
        let arc_tracks: Vec<Arc<TrackState>> = raw.tracks.into_iter().map(Arc::new).collect();
        Self::build_validated(
            raw.title,
            raw.bpm,
            raw.time_signature,
            raw.ppq,
            raw.sample_rate,
            raw.scale,
            raw.master,
            raw.sections,
            raw.chords,
            arc_tracks,
        )
    }
}

impl Default for SessionState {
    fn default() -> Self {
        Self {
            title: Arc::from("Untitled Session"),
            bpm: DEFAULT_BPM,
            time_signature: TimeSignature::COMMON_4_4,
            ppq: DEFAULT_PPQ,
            scale: Scale::default(),
            tempo_map: Arc::new(TempoMap::default()),
            master: MasterBusSnapshot::default(),
            sections: Arc::from([]),
            chords: Arc::from([]),
            tracks: Arc::from([]),
            default_loop_range: None,
        }
    }
}

fn validate_f32_range(
    field: &'static str,
    value: f32,
    min: f32,
    max: f32,
) -> Result<(), FormatError> {
    if !value.is_finite() || !(min..=max).contains(&value) {
        return Err(FormatError::OutOfRange {
            field,
            value: f64::from(value),
            min: f64::from(min),
            max: f64::from(max),
        });
    }
    Ok(())
}

fn validate_f64_range(
    field: &'static str,
    value: f64,
    min: f64,
    max: f64,
) -> Result<(), FormatError> {
    if !value.is_finite() || !(min..=max).contains(&value) {
        return Err(FormatError::OutOfRange {
            field,
            value,
            min,
            max,
        });
    }
    Ok(())
}

fn validate_and_sort_sections(
    mut sections: Vec<SongSection>,
) -> Result<Vec<SongSection>, FormatError> {
    let mut seen_ids = BTreeSet::new();
    for sec in &sections {
        sec.validate()?;
        if !seen_ids.insert(sec.id.clone()) {
            return Err(FormatError::DuplicateId {
                kind: "SectionId",
                id: sec.id.to_string(),
            });
        }
    }
    sections.sort_by_key(|s| s.bar_start);
    for pair in sections.windows(2) {
        let first_end = u64::from(pair[0].bar_start).saturating_add(u64::from(pair[0].length_bars));
        if first_end > u64::from(pair[1].bar_start) {
            return Err(FormatError::OverlappingSections {
                first: pair[0].id.to_string(),
                second: pair[1].id.to_string(),
                bar: pair[1].bar_start,
            });
        }
    }
    Ok(sections)
}

fn validate_and_sort_chords(
    mut chords: Vec<ChordEvent>,
    time_signature: TimeSignature,
    ppq: u32,
) -> Result<Vec<ChordEvent>, FormatError> {
    let ticks_per_beat = time_signature.ticks_per_beat(ppq);
    let mut seen_positions = BTreeSet::new();
    for chord in &mut chords {
        *chord = ChordEvent::new(chord.position, Arc::clone(&chord.symbol))?;
        if chord.position.beat > time_signature.numerator() || chord.position.tick >= ticks_per_beat
        {
            return Err(FormatError::Core(CoreError::InvalidBarBeat {
                bar: chord.position.bar,
                beat: chord.position.beat,
                sub_tick: chord.position.tick,
                max_beat: time_signature.numerator(),
                ticks_per_beat,
            }));
        }
        if !seen_positions.insert(chord.position) {
            return Err(FormatError::DuplicateChordPosition(chord.position));
        }
    }
    chords.sort_by_key(|c| c.position);
    Ok(chords)
}

fn validate_tracks(
    tracks: &mut [Arc<TrackState>],
    time_signature: TimeSignature,
    ppq: u32,
) -> Result<(), SessionError> {
    let mut seen_ids = BTreeSet::new();
    for trk_arc in tracks.iter_mut() {
        if trk_arc.kind == TrackKind::Midi
            && !trk_arc.clips.is_empty()
            && trk_arc.score_file.is_none()
        {
            let mut with_sf = (**trk_arc).clone();
            with_sf.score_file = Some(Arc::from(format!("{SCORES_DIR}/{}.score", with_sf.id)));
            *trk_arc = Arc::new(with_sf);
        }
        if trk_arc.rack.is_some() && trk_arc.rack_file.is_none() {
            let mut with_rf = (**trk_arc).clone();
            with_rf.rack_file = Some(Arc::from(format!("{RACKS_DIR}/{}.rack.toml", with_rf.id)));
            *trk_arc = Arc::new(with_rf);
        }
        trk_arc.validate()?;
        for clip in trk_arc.clips.iter() {
            if clip.ppq != ppq {
                return Err(SessionError::Protocol(ProtocolError::InvalidCommand(
                    format!(
                        "clip '{}' ppq ({}) does not match session ppq ({ppq})",
                        clip.id, clip.ppq
                    ),
                )));
            }
            let clip_ticks = clip.clip_duration_ticks(time_signature);
            for note in clip.notes.iter() {
                if note.authored_start_tick.as_u64() >= clip_ticks
                    || note.start_tick.as_u64() >= clip_ticks
                {
                    return Err(SessionError::Protocol(ProtocolError::InvalidCommand(
                        format!(
                            "note {} start_tick exceeds clip '{}' duration ({clip_ticks} ticks)",
                            note.id, clip.id
                        ),
                    )));
                }
            }
        }
        if !seen_ids.insert(trk_arc.id.clone()) {
            return Err(SessionError::Format(FormatError::DuplicateId {
                kind: "TrackId",
                id: trk_arc.id.to_string(),
            }));
        }
    }
    for trk in tracks.iter() {
        if let Some(ref sc) = trk.sidechain {
            if sc.source_track_id == trk.id {
                return Err(SessionError::Format(FormatError::SelfSidechain(
                    trk.id.to_string(),
                )));
            }
            if !seen_ids.contains(&sc.source_track_id) {
                return Err(SessionError::DanglingSidechainSource {
                    track_id: trk.id.clone(),
                    source_track_id: sc.source_track_id.clone(),
                });
            }
        }
        for send in trk.sends.iter() {
            if !seen_ids.contains(&send.bus_track_id) {
                return Err(SessionError::Protocol(ProtocolError::NotFound {
                    kind: "SendBusTrackId",
                    id: send.bus_track_id.to_string(),
                }));
            }
        }
    }
    let _ = topological_sidechain_order(tracks)?;
    Ok(())
}

impl SessionState {
    #[allow(clippy::too_many_arguments)]
    pub fn build_validated(
        title: impl Into<Arc<str>>,
        bpm: f64,
        time_signature: TimeSignature,
        ppq: u32,
        sample_rate: u32,
        scale: Scale,
        master: MasterBusSnapshot,
        sections: Vec<SongSection>,
        chords: Vec<ChordEvent>,
        mut tracks: Vec<Arc<TrackState>>,
    ) -> Result<Self, SessionError> {
        let raw_title = title.into();
        let trimmed = raw_title.trim();
        if trimmed.is_empty() {
            return Err(SessionError::Format(FormatError::EmptyField {
                field: "title",
            }));
        }
        let normalized_title: Arc<str> = if trimmed.len() == raw_title.len() {
            raw_title
        } else {
            Arc::from(trimmed)
        };

        validate_f64_range("bpm", bpm, MIN_BPM, MAX_BPM)?;
        let rounded_bpm = round_bpm(bpm);
        let validated_ts =
            TimeSignature::new(time_signature.numerator(), time_signature.denominator())?;
        if ppq == 0 || ppq > MAX_PPQ || !ppq.is_multiple_of(8) {
            return Err(SessionError::Core(CoreError::InvalidPpq(ppq)));
        }
        let tempo_map = Arc::new(TempoMap::new(rounded_bpm, validated_ts, ppq, sample_rate)?);
        let validated_master = MasterBusSnapshot::new(master.gain_db, master.limiter_ceiling_dbtp)?;
        let sorted_sections = validate_and_sort_sections(sections)?;
        let sorted_chords = validate_and_sort_chords(chords, validated_ts, ppq)?;
        validate_tracks(&mut tracks, validated_ts, ppq)?;

        Ok(Self {
            title: normalized_title,
            bpm: rounded_bpm,
            time_signature: validated_ts,
            ppq,
            scale,
            tempo_map,
            master: validated_master,
            sections: Arc::from(sorted_sections),
            chords: Arc::from(sorted_chords),
            tracks: Arc::from(tracks),
            default_loop_range: None,
        })
    }

    /// Reconstructs a validated [`SessionState`] from a [`SessionViewSnapshot`], preserving track `Arc` pointers.
    pub fn from_view_snapshot(
        snapshot: &SessionViewSnapshot,
        sample_rate: u32,
    ) -> Result<Self, SessionError> {
        Self::build_validated(
            Arc::clone(&snapshot.transport.title),
            snapshot.transport.bpm,
            snapshot.transport.time_signature,
            snapshot.transport.ppq,
            sample_rate,
            snapshot.transport.scale,
            snapshot.master,
            snapshot.sections.to_vec(),
            snapshot.chords.to_vec(),
            snapshot.tracks.to_vec(),
        )
    }

    /// Maps `(SessionTomlDto, MixerTomlDto)` from `<name>.isor/` into a canonical [`SessionState`].
    pub fn from_toml_dtos(
        mut session: SessionTomlDto,
        mut mixer: MixerTomlDto,
        sample_rate: u32,
    ) -> Result<Self, SessionError> {
        session.validate_and_normalize()?;
        mixer.validate_and_normalize()?;

        let time_signature = session.parsed_time_signature()?;
        let scale = session.key_signature.to_scale()?;
        let sections: Vec<SongSection> = session
            .sections
            .iter()
            .map(SectionTomlDto::to_song_section)
            .collect::<Result<Vec<_>, _>>()?;
        let chords = session.parsed_chords()?;

        let mut strips_by_id: BTreeMap<TrackId, MixerStripTomlDto> = BTreeMap::new();
        for strip in mixer.strips {
            strips_by_id.insert(strip.track_id.clone(), strip);
        }

        let mut tracks: Vec<Arc<TrackState>> = Vec::with_capacity(session.tracks.len());
        for trk_dto in session.tracks {
            let strip = strips_by_id.remove(&trk_dto.id);
            let (gain_db, pan, mute, solo, hpf_hz, sidechain, sends, automation_lanes) = match strip
            {
                Some(s) => (
                    round_db_f32(s.gain_db),
                    round_db_f32(s.pan),
                    s.mute,
                    s.solo,
                    s.hpf_hz.map(round_db_f32),
                    s.sidechain_source
                        .as_ref()
                        .map(SidechainSourceTomlDto::to_route),
                    Arc::from(s.sends),
                    Arc::from(s.automation_lanes),
                ),
                None => (
                    0.0,
                    0.0,
                    false,
                    false,
                    None,
                    None,
                    Arc::from([]),
                    Arc::from([]),
                ),
            };

            let audio_clips: Vec<Arc<AudioClipSnapshot>> = trk_dto
                .audio_clips
                .iter()
                .map(|dto| dto.to_snapshot().map(Arc::new))
                .collect::<Result<Vec<_>, _>>()?;

            let track_state = TrackState {
                id: trk_dto.id,
                name: Arc::from(trk_dto.name),
                kind: trk_dto.kind,
                gain_db,
                pan,
                mute,
                solo,
                hpf_hz,
                sidechain,
                sends,
                automation_lanes,
                register_hint: trk_dto.register_hint.map(Arc::from),
                score_file: trk_dto.score_file.map(Arc::from),
                rack_file: trk_dto.rack_file.map(Arc::from),
                rack: None,
                clips: Arc::from([]),
                audio_clips: Arc::from(audio_clips),
                score_diagnostics: Arc::from([]),
            };
            tracks.push(Arc::new(track_state));
        }

        if let Some((orphan_id, _)) = strips_by_id.into_iter().next() {
            return Err(SessionError::UnknownMixerStripTrack {
                track_id: orphan_id,
            });
        }

        Self::build_validated(
            session.title,
            session.bpm,
            time_signature,
            session.ppq,
            sample_rate,
            scale,
            mixer.master.to_snapshot(),
            sections,
            chords,
            tracks,
        )
    }

    /// Maps [`SessionState`] into canonical `(SessionTomlDto, MixerTomlDto)` for `0`-byte-drift persistence.
    pub fn to_toml_dtos(&self) -> Result<(SessionTomlDto, MixerTomlDto), SessionError> {
        let sections: Vec<SectionTomlDto> = self
            .sections
            .iter()
            .map(SectionTomlDto::from_song_section)
            .collect();
        let chords = ChordTrackTomlDto {
            events: self.chords.iter().map(ChordEvent::to_wire_string).collect(),
        };

        let mut track_dtos = Vec::with_capacity(self.tracks.len());
        let mut strip_dtos = Vec::with_capacity(self.tracks.len());
        for trk in self.tracks.iter() {
            let rack_file = match (&trk.rack_file, &trk.rack) {
                (Some(rf), _) => Some(rf.to_string()),
                (None, Some(_)) => Some(format!("{RACKS_DIR}/{}.rack.toml", trk.id)),
                (None, None) => None,
            };
            let audio_clip_dtos: Vec<AudioClipTomlDto> = trk
                .audio_clips
                .iter()
                .map(|clip| AudioClipTomlDto::from_snapshot(clip))
                .collect::<Result<Vec<_>, _>>()?;
            let mut trk_dto = TrackTomlDto::new(
                trk.id.clone(),
                trk.name.to_string(),
                trk.kind,
                trk.register_hint.as_ref().map(ToString::to_string),
                trk.score_file.as_ref().map(ToString::to_string),
                rack_file,
            )?;
            if !audio_clip_dtos.is_empty() {
                trk_dto = trk_dto.with_audio_clips(audio_clip_dtos)?;
            }
            track_dtos.push(trk_dto);

            let sidechain_source = match trk.sidechain {
                Some(ref sc) => Some(SidechainSourceTomlDto::from_route(sc)?),
                None => None,
            };
            let mut strip_dto = MixerStripTomlDto::new(
                trk.id.clone(),
                round_db_f32(trk.gain_db),
                round_db_f32(trk.pan),
                trk.mute,
                trk.solo,
                trk.hpf_hz.map(round_db_f32),
                sidechain_source,
            )?;
            if !trk.sends.is_empty() {
                strip_dto = strip_dto.with_sends(trk.sends.to_vec())?;
            }
            if !trk.automation_lanes.is_empty() {
                strip_dto = strip_dto.with_automation_lanes(trk.automation_lanes.to_vec())?;
            }
            strip_dtos.push(strip_dto);
        }

        let mut session_dto = SessionTomlDto {
            schema_version: ISOR_SCHEMA_VERSION,
            title: self.title.to_string(),
            bpm: round_bpm(self.bpm),
            time_signature: [
                self.time_signature.numerator(),
                self.time_signature.denominator(),
            ],
            ppq: self.ppq,
            key_signature: KeySignatureTomlDto::from_scale(self.scale),
            chords,
            sections,
            tracks: track_dtos,
        };
        session_dto.validate_and_normalize()?;

        let mut mixer_dto = MixerTomlDto {
            schema_version: ISOR_SCHEMA_VERSION,
            master: MasterBusTomlDto::from_snapshot(self.master)?,
            strips: strip_dtos,
        };
        mixer_dto.validate_and_normalize()?;

        Ok((session_dto, mixer_dto))
    }

    #[must_use]
    pub fn title(&self) -> &Arc<str> {
        &self.title
    }

    #[must_use]
    pub const fn bpm(&self) -> f64 {
        self.bpm
    }

    #[must_use]
    pub const fn time_signature(&self) -> TimeSignature {
        self.time_signature
    }

    #[must_use]
    pub const fn ppq(&self) -> u32 {
        self.ppq
    }

    #[must_use]
    pub const fn scale(&self) -> Scale {
        self.scale
    }

    #[must_use]
    pub fn tempo_map(&self) -> &Arc<TempoMap> {
        &self.tempo_map
    }

    #[must_use]
    pub const fn master(&self) -> MasterBusSnapshot {
        self.master
    }

    #[must_use]
    pub fn sections(&self) -> &Arc<[SongSection]> {
        &self.sections
    }

    #[must_use]
    pub fn chords(&self) -> &Arc<[ChordEvent]> {
        &self.chords
    }

    #[must_use]
    pub fn tracks(&self) -> &Arc<[Arc<TrackState>]> {
        &self.tracks
    }

    #[must_use]
    pub fn track(&self, track_id: &TrackId) -> Option<&Arc<TrackState>> {
        self.tracks.iter().find(|t| t.id == *track_id)
    }

    #[must_use]
    pub const fn default_loop_range(&self) -> Option<LoopRange> {
        self.default_loop_range
    }

    pub fn with_default_loop_range(
        &self,
        loop_range: Option<LoopRange>,
    ) -> Result<Self, ProtocolError> {
        if let Some(ref lr) = loop_range {
            lr.validate()?;
        }
        let mut next = self.clone();
        next.default_loop_range = loop_range;
        Ok(next)
    }

    #[must_use]
    pub fn current_bar_beat(&self, playhead_tick: Tick) -> BarBeat {
        self.tempo_map.tick_to_bar_beat(playhead_tick)
    }

    // --- Copy-on-Write Structural-Sharing Mutations ---

    pub fn with_title(&self, title: &str) -> Result<Self, ProtocolError> {
        let trimmed = title.trim();
        if trimmed.is_empty() {
            return Err(ProtocolError::Format(FormatError::EmptyField {
                field: "title",
            }));
        }
        let mut next = self.clone();
        next.title = Arc::from(trimmed);
        Ok(next)
    }

    pub fn with_bpm(&self, bpm: f64) -> Result<Self, ProtocolError> {
        validate_f64_range("bpm", bpm, MIN_BPM, MAX_BPM)?;
        let rounded = round_bpm(bpm);
        let next_tempo = TempoMap::new(
            rounded,
            self.time_signature,
            self.ppq,
            self.tempo_map.sample_rate(),
        )?;
        let mut next = self.clone();
        next.bpm = rounded;
        next.tempo_map = Arc::new(next_tempo);
        next.rehumanize_non_empty_tracks()?;
        Ok(next)
    }

    pub fn with_time_signature(&self, ts: TimeSignature) -> Result<Self, ProtocolError> {
        let validated_ts = TimeSignature::new(ts.numerator(), ts.denominator())?;
        let ticks_per_beat = validated_ts.ticks_per_beat(self.ppq);
        for chord in self.chords.iter() {
            if chord.position.beat > validated_ts.numerator()
                || chord.position.tick >= ticks_per_beat
            {
                return Err(ProtocolError::Core(CoreError::InvalidBarBeat {
                    bar: chord.position.bar,
                    beat: chord.position.beat,
                    sub_tick: chord.position.tick,
                    max_beat: validated_ts.numerator(),
                    ticks_per_beat,
                }));
            }
        }
        for trk in self.tracks.iter() {
            for clip in trk.clips.iter() {
                let clip_ticks = clip.clip_duration_ticks(validated_ts);
                for note in clip.notes.iter() {
                    if note.authored_start_tick.as_u64() >= clip_ticks {
                        return Err(ProtocolError::InvalidCommand(format!(
                            "note {} authored_start_tick {} exceeds clip '{}' duration under {validated_ts}",
                            note.id,
                            note.authored_start_tick.as_u64(),
                            clip.id
                        )));
                    }
                }
            }
        }
        let next_tempo = TempoMap::new(
            self.bpm,
            validated_ts,
            self.ppq,
            self.tempo_map.sample_rate(),
        )?;
        let mut next = self.clone();
        next.time_signature = validated_ts;
        next.tempo_map = Arc::new(next_tempo);
        next.rehumanize_non_empty_tracks()?;
        next.refresh_scale_lock_diagnostics();
        Ok(next)
    }

    #[must_use]
    pub fn with_scale(&self, scale: Scale) -> Self {
        let mut next = self.clone();
        if next.scale != scale {
            next.scale = scale;
            next.refresh_scale_lock_diagnostics();
        }
        next
    }

    pub fn with_added_track(
        &self,
        track_id: TrackId,
        name: &str,
        kind: TrackKind,
        register_hint: Option<&str>,
    ) -> Result<Self, ProtocolError> {
        let trimmed_name = name.trim();
        let mut trk = TrackState::new(track_id.clone(), trimmed_name, kind)?;
        if let Some(hint) = register_hint {
            let trimmed_hint = hint.trim();
            if trimmed_hint.is_empty() {
                return Err(ProtocolError::Format(FormatError::EmptyField {
                    field: "track.register_hint",
                }));
            }
            trk.register_hint = Some(Arc::from(trimmed_hint));
        }
        if self.tracks.iter().any(|t| t.id == track_id) {
            return Err(ProtocolError::Format(FormatError::DuplicateId {
                kind: "TrackId",
                id: track_id.to_string(),
            }));
        }

        let mut list: Vec<Arc<TrackState>> = Vec::with_capacity(self.tracks.len() + 1);
        list.extend(self.tracks.iter().cloned());
        list.push(Arc::new(trk));

        let mut next = self.clone();
        next.tracks = Arc::from(list);
        Ok(next)
    }

    fn map_single_track<F>(&self, track_id: &TrackId, f: F) -> Result<Self, ProtocolError>
    where
        F: FnOnce(&mut TrackState) -> Result<(), ProtocolError>,
    {
        let idx = self
            .tracks
            .iter()
            .position(|t| t.id == *track_id)
            .ok_or_else(|| ProtocolError::NotFound {
                kind: "TrackId",
                id: track_id.to_string(),
            })?;

        let mut updated: TrackState = (*self.tracks[idx]).clone();
        f(&mut updated)?;
        updated.validate()?;

        let mut list: Vec<Arc<TrackState>> = self.tracks.to_vec();
        list[idx] = Arc::new(updated);

        let mut next = self.clone();
        next.tracks = Arc::from(list);
        Ok(next)
    }

    pub fn with_renamed_track(
        &self,
        track_id: &TrackId,
        name: &str,
    ) -> Result<Self, ProtocolError> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(ProtocolError::Format(FormatError::EmptyField {
                field: "track.name",
            }));
        }
        let next_name: Arc<str> = Arc::from(trimmed);
        self.map_single_track(track_id, |trk| {
            trk.name = next_name;
            Ok(())
        })
    }

    pub fn with_reordered_track(
        &self,
        track_id: &TrackId,
        target_index: usize,
    ) -> Result<Self, ProtocolError> {
        let from_idx = self
            .tracks
            .iter()
            .position(|t| t.id == *track_id)
            .ok_or_else(|| ProtocolError::NotFound {
                kind: "TrackId",
                id: track_id.to_string(),
            })?;
        if target_index >= self.tracks.len() {
            return Err(ProtocolError::InvalidCommand(format!(
                "reorder target_index {target_index} out of bounds (len={})",
                self.tracks.len()
            )));
        }
        let mut list: Vec<Arc<TrackState>> = self.tracks.to_vec();
        let moved = list.remove(from_idx);
        list.insert(target_index, moved);

        let mut next = self.clone();
        next.tracks = Arc::from(list);
        Ok(next)
    }

    pub fn with_removed_track(&self, track_id: &TrackId) -> Result<Self, ProtocolError> {
        if !self.tracks.iter().any(|t| t.id == *track_id) {
            return Err(ProtocolError::NotFound {
                kind: "TrackId",
                id: track_id.to_string(),
            });
        }

        let mut list: Vec<Arc<TrackState>> =
            Vec::with_capacity(self.tracks.len().saturating_sub(1));
        for trk in self.tracks.iter() {
            if trk.id == *track_id {
                continue;
            }
            let had_dangling_sc = trk
                .sidechain
                .as_ref()
                .is_some_and(|sc| sc.source_track_id == *track_id);
            let had_dangling_send = trk.sends.iter().any(|s| s.bus_track_id == *track_id);
            if had_dangling_sc || had_dangling_send {
                let mut cleaned = (**trk).clone();
                if had_dangling_sc {
                    cleaned.sidechain = None;
                }
                if had_dangling_send {
                    let kept: Vec<SendRoute> = cleaned
                        .sends
                        .iter()
                        .filter(|s| s.bus_track_id != *track_id)
                        .cloned()
                        .collect();
                    cleaned.sends = Arc::from(kept);
                }
                list.push(Arc::new(cleaned));
            } else {
                list.push(Arc::clone(trk));
            }
        }

        let mut next = self.clone();
        next.tracks = Arc::from(list);
        Ok(next)
    }

    pub fn with_track_mute(&self, track_id: &TrackId, mute: bool) -> Result<Self, ProtocolError> {
        self.map_single_track(track_id, |trk| {
            trk.mute = mute;
            Ok(())
        })
    }

    pub fn with_track_solo(&self, track_id: &TrackId, solo: bool) -> Result<Self, ProtocolError> {
        self.map_single_track(track_id, |trk| {
            trk.solo = solo;
            Ok(())
        })
    }

    pub fn with_track_gain_db(
        &self,
        track_id: &TrackId,
        gain_db: f32,
    ) -> Result<Self, ProtocolError> {
        validate_f32_range("track.gain_db", gain_db, MIN_GAIN_DB, MAX_GAIN_DB)?;
        let rounded = round_db_f32(gain_db);
        self.map_single_track(track_id, |trk| {
            trk.gain_db = rounded;
            Ok(())
        })
    }

    pub fn with_track_pan(&self, track_id: &TrackId, pan: f32) -> Result<Self, ProtocolError> {
        validate_f32_range("track.pan", pan, -1.0, 1.0)?;
        let rounded = round_db_f32(pan);
        self.map_single_track(track_id, |trk| {
            trk.pan = rounded;
            Ok(())
        })
    }

    pub fn with_track_hpf_hz(
        &self,
        track_id: &TrackId,
        hpf_hz: Option<f32>,
    ) -> Result<Self, ProtocolError> {
        let normalized = match hpf_hz {
            Some(hz) => {
                validate_f32_range("track.hpf_hz", hz, MIN_HPF_HZ, MAX_HPF_HZ)?;
                Some(round_db_f32(hz))
            }
            None => None,
        };
        self.map_single_track(track_id, |trk| {
            trk.hpf_hz = normalized;
            Ok(())
        })
    }

    pub fn with_track_sidechain(
        &self,
        track_id: &TrackId,
        sidechain: Option<SidechainRoute>,
    ) -> Result<Self, ProtocolError> {
        let normalized = match sidechain {
            Some(sc) => {
                let route =
                    SidechainRoute::new(sc.source_track_id.clone(), sc.amount_db, sc.release_ms)?;
                if route.source_track_id == *track_id {
                    return Err(ProtocolError::Format(FormatError::SelfSidechain(
                        track_id.to_string(),
                    )));
                }
                if !self.tracks.iter().any(|t| t.id == route.source_track_id) {
                    return Err(ProtocolError::NotFound {
                        kind: "SidechainSourceTrackId",
                        id: route.source_track_id.to_string(),
                    });
                }
                Some(route)
            }
            None => None,
        };

        let next = self.map_single_track(track_id, |trk| {
            trk.sidechain = normalized;
            Ok(())
        })?;
        let _ = topological_sidechain_order(&next.tracks)?;
        Ok(next)
    }

    pub fn with_track_register_hint(
        &self,
        track_id: &TrackId,
        register_hint: Option<&str>,
    ) -> Result<Self, ProtocolError> {
        let normalized = match register_hint {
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
        self.map_single_track(track_id, |trk| {
            trk.register_hint = normalized;
            Ok(())
        })
    }

    pub fn with_track_sends(
        &self,
        track_id: &TrackId,
        sends: Vec<SendRoute>,
    ) -> Result<Self, ProtocolError> {
        let mut seen_buses = BTreeSet::new();
        let mut normalized = Vec::with_capacity(sends.len());
        for send in sends {
            let clean = SendRoute::new_for_source(
                track_id,
                send.bus_track_id,
                send.level_db,
                send.pre_fader,
            )?;
            if !seen_buses.insert(clean.bus_track_id.clone()) {
                return Err(ProtocolError::Format(FormatError::DuplicateId {
                    kind: "SendRoute.bus_track_id",
                    id: clean.bus_track_id.to_string(),
                }));
            }
            if !self.tracks.iter().any(|t| t.id == clean.bus_track_id) {
                return Err(ProtocolError::NotFound {
                    kind: "SendBusTrackId",
                    id: clean.bus_track_id.to_string(),
                });
            }
            normalized.push(clean);
        }

        self.map_single_track(track_id, |trk| {
            trk.sends = Arc::from(normalized);
            Ok(())
        })
    }

    pub fn with_upserted_track_automation(
        &self,
        track_id: &TrackId,
        lane: AutomationLaneSnapshot,
    ) -> Result<Self, ProtocolError> {
        let clean =
            AutomationLaneSnapshot::new(Arc::clone(&lane.target_param), lane.points.to_vec())?;
        self.map_single_track(track_id, |trk| {
            let mut lanes = trk.automation_lanes.to_vec();
            if let Some(existing) = lanes
                .iter_mut()
                .find(|l| l.target_param == clean.target_param)
            {
                *existing = clean;
            } else {
                lanes.push(clean);
            }
            trk.automation_lanes = Arc::from(lanes);
            Ok(())
        })
    }

    pub fn with_master_gain_db(&self, gain_db: f32) -> Result<Self, ProtocolError> {
        let updated = MasterBusSnapshot::new(gain_db, self.master.limiter_ceiling_dbtp)?;
        let mut next = self.clone();
        next.master = updated;
        Ok(next)
    }

    pub fn with_master_limiter_ceiling_dbtp(&self, ceiling: f32) -> Result<Self, ProtocolError> {
        let updated = MasterBusSnapshot::new(self.master.gain_db, ceiling)?;
        let mut next = self.clone();
        next.master = updated;
        Ok(next)
    }

    pub fn with_added_section(&self, section: SongSection) -> Result<Self, ProtocolError> {
        section.validate()?;
        if self.sections.iter().any(|s| s.id == section.id) {
            return Err(ProtocolError::Format(FormatError::DuplicateId {
                kind: "SectionId",
                id: section.id.to_string(),
            }));
        }
        let mut list = self.sections.to_vec();
        list.push(section);
        let sorted = validate_and_sort_sections(list)?;

        let mut next = self.clone();
        next.sections = Arc::from(sorted);
        Ok(next)
    }

    pub fn with_updated_section(&self, section: SongSection) -> Result<Self, ProtocolError> {
        section.validate()?;
        let mut list = self.sections.to_vec();
        let slot = list
            .iter_mut()
            .find(|s| s.id == section.id)
            .ok_or_else(|| ProtocolError::NotFound {
                kind: "SectionId",
                id: section.id.to_string(),
            })?;
        *slot = section;
        let sorted = validate_and_sort_sections(list)?;

        let mut next = self.clone();
        next.sections = Arc::from(sorted);
        Ok(next)
    }

    pub fn with_removed_section(&self, section_id: &SectionId) -> Result<Self, ProtocolError> {
        let prev_len = self.sections.len();
        let list: Vec<SongSection> = self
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

        let mut next = self.clone();
        next.sections = Arc::from(list);
        Ok(next)
    }

    /// Replaces the entire arrangement section map with a validated, non-overlapping sorted list.
    pub fn with_section_map(&self, sections: Vec<SongSection>) -> Result<Self, ProtocolError> {
        let sorted = validate_and_sort_sections(sections)?;
        let mut next = self.clone();
        next.sections = Arc::from(sorted);
        Ok(next)
    }

    /// Upserts a batch of [`SectionUpsertSpec`] entries into the section map, preserving existing
    /// section colors when `spec.color` is omitted and evicting superseded overlapping spans.
    pub fn with_upserted_section_map(
        &self,
        specs: &[SectionUpsertSpec],
    ) -> Result<Self, ProtocolError> {
        const PALETTE: [&str; 6] = [
            "#4F6D7A", "#56A3A6", "#DB504A", "#E3B505", "#6B8F71", "#8E6C88",
        ];

        let mut incoming = Vec::with_capacity(specs.len());
        for (idx, spec) in specs.iter().enumerate() {
            let existing_color = self
                .sections
                .iter()
                .find(|s| s.id == spec.id)
                .map(|s| s.color.as_ref());
            let fallback_color = existing_color.unwrap_or(PALETTE[idx % PALETTE.len()]);
            incoming.push(spec.to_song_section(fallback_color)?);
        }

        let mut combined: Vec<SongSection> = self
            .sections
            .iter()
            .filter(|existing| {
                let ex_start = u64::from(existing.bar_start);
                let ex_end = ex_start.saturating_add(u64::from(existing.length_bars));
                !incoming.iter().any(|inc| {
                    let inc_start = u64::from(inc.bar_start);
                    let inc_end = inc_start.saturating_add(u64::from(inc.length_bars));
                    inc.id == existing.id || (ex_start < inc_end && inc_start < ex_end)
                })
            })
            .cloned()
            .collect();
        combined.extend(incoming);
        self.with_section_map(combined)
    }

    /// Splices `events` over `[bar_start, end_bar_exclusive)` on the global chord track,
    /// replacing any existing chords inside that bar range while preserving chords outside it.
    pub fn with_chord_progression_range(
        &self,
        bar_start: u32,
        end_bar_exclusive: u32,
        events: Vec<ChordEvent>,
    ) -> Result<Self, ProtocolError> {
        if bar_start == 0 || end_bar_exclusive <= bar_start {
            return Err(ProtocolError::Format(FormatError::OutOfRange {
                field: "chord.end_bar",
                value: f64::from(end_bar_exclusive),
                min: f64::from(bar_start).max(1.0) + 1.0,
                max: f64::from(u32::MAX),
            }));
        }
        let mut combined: Vec<ChordEvent> = self
            .chords
            .iter()
            .filter(|c| c.position.bar < bar_start || c.position.bar >= end_bar_exclusive)
            .cloned()
            .collect();
        combined.extend(events);
        let sorted = validate_and_sort_chords(combined, self.time_signature, self.ppq)?;

        let mut next = self.clone();
        next.chords = Arc::from(sorted);
        next.refresh_scale_lock_diagnostics();
        Ok(next)
    }

    pub fn with_chord_event(&self, chord: ChordEvent) -> Result<Self, ProtocolError> {
        let normalized = ChordEvent::new(chord.position, Arc::clone(&chord.symbol))?;
        let ticks_per_beat = self.time_signature.ticks_per_beat(self.ppq);
        if normalized.position.beat > self.time_signature.numerator()
            || normalized.position.tick >= ticks_per_beat
        {
            return Err(ProtocolError::Core(CoreError::InvalidBarBeat {
                bar: normalized.position.bar,
                beat: normalized.position.beat,
                sub_tick: normalized.position.tick,
                max_beat: self.time_signature.numerator(),
                ticks_per_beat,
            }));
        }

        let mut list = self.chords.to_vec();
        if let Some(slot) = list.iter_mut().find(|c| c.position == normalized.position) {
            *slot = normalized;
        } else {
            list.push(normalized);
            list.sort_by_key(|c| c.position);
        }

        let mut next = self.clone();
        next.chords = Arc::from(list);
        next.refresh_scale_lock_diagnostics();
        Ok(next)
    }

    pub fn with_removed_chord_event(&self, position: BarBeat) -> Result<Self, ProtocolError> {
        let prev_len = self.chords.len();
        let list: Vec<ChordEvent> = self
            .chords
            .iter()
            .filter(|c| c.position != position)
            .cloned()
            .collect();
        if list.len() == prev_len {
            return Err(ProtocolError::NotFound {
                kind: "ChordPosition",
                id: position.to_string(),
            });
        }

        let mut next = self.clone();
        next.chords = Arc::from(list);
        next.refresh_scale_lock_diagnostics();
        Ok(next)
    }

    fn rehumanize_non_empty_tracks(&mut self) -> Result<(), ProtocolError> {
        let mut any_track_changed = false;
        let mut next_tracks: Vec<Arc<TrackState>> = Vec::with_capacity(self.tracks.len());

        for trk in self.tracks.iter() {
            if trk.clips.is_empty() {
                next_tracks.push(Arc::clone(trk));
                continue;
            }
            let mut next_clips: Vec<Arc<CompiledMidiClip>> = Vec::with_capacity(trk.clips.len());
            let mut any_clip_changed = false;
            for clip in trk.clips.iter() {
                if clip.notes.is_empty() {
                    next_clips.push(Arc::clone(clip));
                    continue;
                }
                let rehum = rehumanize_clip(clip, self.bpm, self.time_signature)?;
                if rehum == **clip {
                    next_clips.push(Arc::clone(clip));
                } else {
                    next_clips.push(Arc::new(rehum));
                    any_clip_changed = true;
                }
            }
            if any_clip_changed {
                let mut cloned_trk = (**trk).clone();
                cloned_trk.clips = Arc::from(next_clips);
                next_tracks.push(Arc::new(cloned_trk));
                any_track_changed = true;
            } else {
                next_tracks.push(Arc::clone(trk));
            }
        }

        if any_track_changed {
            self.tracks = Arc::from(next_tracks);
        }
        Ok(())
    }

    fn refresh_scale_lock_diagnostics(&mut self) {
        let mut any_track_changed = false;
        let mut next_tracks: Vec<Arc<TrackState>> = Vec::with_capacity(self.tracks.len());

        for trk in self.tracks.iter() {
            if trk.clips.is_empty() {
                next_tracks.push(Arc::clone(trk));
                continue;
            }
            let fresh_diags = validate_clips_scale_lock(
                &trk.clips,
                self.scale,
                &self.chords,
                self.time_signature,
                trk.is_percussion(),
            );
            if fresh_diags.as_slice() == trk.score_diagnostics.as_ref() {
                next_tracks.push(Arc::clone(trk));
            } else {
                let mut cloned_trk = (**trk).clone();
                cloned_trk.score_diagnostics = Arc::from(fresh_diags);
                next_tracks.push(Arc::new(cloned_trk));
                any_track_changed = true;
            }
        }

        if any_track_changed {
            self.tracks = Arc::from(next_tracks);
        }
    }

    fn replace_clip_diagnostics(
        existing: &[ScoreDiagnostic],
        clip: &CompiledMidiClip,
        scale: Scale,
        chords: &[ChordEvent],
        time_signature: TimeSignature,
        is_percussion: bool,
    ) -> Arc<[ScoreDiagnostic]> {
        let mut kept: Vec<ScoreDiagnostic> = existing
            .iter()
            .filter(|d| d.clip_id.as_ref() != Some(&clip.id))
            .cloned()
            .collect();
        kept.extend(validate_clip_scale_lock(
            clip,
            scale,
            chords,
            time_signature,
            is_percussion,
        ));
        Arc::from(kept)
    }

    fn map_single_midi_clip<F>(
        &self,
        track_id: &TrackId,
        clip_id: &ClipId,
        f: F,
    ) -> Result<Self, ProtocolError>
    where
        F: FnOnce(&TrackState, &CompiledMidiClip) -> Result<CompiledMidiClip, ProtocolError>,
    {
        let bpm = self.bpm;
        let ts = self.time_signature;
        let ppq = self.ppq;
        let scale = self.scale;
        let chords = Arc::clone(&self.chords);

        self.map_single_track(track_id, |trk| {
            if trk.kind != TrackKind::Midi {
                return Err(ProtocolError::Format(FormatError::NonMidiTrackClips {
                    track_id: track_id.to_string(),
                    kind: trk.kind,
                }));
            }
            let clip_idx = trk
                .clips
                .iter()
                .position(|c| c.id == *clip_id)
                .ok_or_else(|| ProtocolError::NotFound {
                    kind: "ClipId",
                    id: clip_id.to_string(),
                })?;

            let mut updated_clip = f(trk, &trk.clips[clip_idx])?;
            if updated_clip.ppq != ppq {
                return Err(ProtocolError::InvalidCommand(format!(
                    "clip '{}' ppq ({}) does not match session ppq ({ppq})",
                    updated_clip.id, updated_clip.ppq
                )));
            }
            if updated_clip.loop_bars.is_some() && !is_clip_loop_periodic(&updated_clip, ts) {
                updated_clip.loop_bars = None;
            }
            let rehumanized = rehumanize_clip(&updated_clip, bpm, ts)?;

            let mut clips_list: Vec<Arc<CompiledMidiClip>> = trk.clips.to_vec();
            clips_list[clip_idx] = Arc::new(rehumanized.clone());
            trk.clips = Arc::from(clips_list);
            trk.score_diagnostics = Self::replace_clip_diagnostics(
                &trk.score_diagnostics,
                &rehumanized,
                scale,
                &chords,
                ts,
                trk.is_percussion(),
            );
            Ok(())
        })
    }

    pub fn with_track_score_dsl(
        &self,
        track_id: &TrackId,
        score_dsl: &str,
    ) -> Result<Self, ProtocolError> {
        let bpm = self.bpm;
        let time_signature = self.time_signature;
        let ppq = self.ppq;
        let scale = self.scale;
        let chords = Arc::clone(&self.chords);

        self.map_single_track(track_id, |trk| {
            if trk.kind != TrackKind::Midi {
                return Err(ProtocolError::Format(FormatError::NonMidiTrackClips {
                    track_id: track_id.to_string(),
                    kind: trk.kind,
                }));
            }
            let ctx = ScoreCompileContext {
                bpm,
                time_signature,
                ppq,
                scale,
                chords: &chords,
                is_percussion: trk.is_percussion(),
            };
            let output = compile_score(score_dsl, &ctx);
            if output.has_errors() {
                return Err(ProtocolError::ScoreCompilation {
                    diagnostics: Arc::from(output.diagnostics),
                });
            }
            let arc_clips: Vec<Arc<CompiledMidiClip>> =
                output.clips.into_iter().map(Arc::new).collect();
            if !arc_clips.is_empty() && trk.score_file.is_none() {
                trk.score_file = Some(Arc::from(format!("{SCORES_DIR}/{}.score", trk.id)));
            }
            trk.clips = Arc::from(arc_clips);
            trk.score_diagnostics = Arc::from(output.diagnostics);
            Ok(())
        })
    }

    pub fn with_upserted_midi_clip(
        &self,
        track_id: &TrackId,
        mut clip: CompiledMidiClip,
    ) -> Result<Self, ProtocolError> {
        clip.validate()?;
        if let Some(ref g) = clip.groove {
            let canonical = validate_groove_name(g).ok_or_else(|| {
                ProtocolError::InvalidCommand(format!(
                    "unknown groove template '{g}' (expected one of: {})",
                    CANONICAL_GROOVES.join(", ")
                ))
            })?;
            clip.groove = Some(Arc::from(canonical));
        }

        if clip.ppq != self.ppq {
            if clip.notes.is_empty() {
                clip.ppq = self.ppq;
            } else {
                return Err(ProtocolError::InvalidCommand(format!(
                    "clip '{}' ppq ({}) does not match session ppq ({})",
                    clip.id, clip.ppq, self.ppq
                )));
            }
        }

        let clip_ticks = clip.clip_duration_ticks(self.time_signature);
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

        let rehumanized = rehumanize_clip(&clip, self.bpm, self.time_signature)?;
        let ts = self.time_signature;
        let scale = self.scale;
        let chords = Arc::clone(&self.chords);

        self.map_single_track(track_id, |trk| {
            if trk.kind != TrackKind::Midi {
                return Err(ProtocolError::Format(FormatError::NonMidiTrackClips {
                    track_id: track_id.to_string(),
                    kind: trk.kind,
                }));
            }
            let mut clips_list: Vec<Arc<CompiledMidiClip>> = trk.clips.to_vec();
            if let Some(slot) = clips_list.iter_mut().find(|c| c.id == rehumanized.id) {
                *slot = Arc::new(rehumanized.clone());
            } else {
                clips_list.push(Arc::new(rehumanized.clone()));
            }
            clips_list.sort_by(|a, b| a.bar_start.cmp(&b.bar_start).then_with(|| a.id.cmp(&b.id)));
            if trk.score_file.is_none() {
                trk.score_file = Some(Arc::from(format!("{SCORES_DIR}/{}.score", trk.id)));
            }
            trk.clips = Arc::from(clips_list);
            trk.score_diagnostics = Self::replace_clip_diagnostics(
                &trk.score_diagnostics,
                &rehumanized,
                scale,
                &chords,
                ts,
                trk.is_percussion(),
            );
            Ok(())
        })
    }

    pub fn with_removed_midi_clip(
        &self,
        track_id: &TrackId,
        clip_id: &ClipId,
    ) -> Result<Self, ProtocolError> {
        self.map_single_track(track_id, |trk| {
            if trk.kind != TrackKind::Midi {
                return Err(ProtocolError::Format(FormatError::NonMidiTrackClips {
                    track_id: track_id.to_string(),
                    kind: trk.kind,
                }));
            }
            let prev_len = trk.clips.len();
            let filtered: Vec<Arc<CompiledMidiClip>> = trk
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
            let filtered_diags: Vec<ScoreDiagnostic> = trk
                .score_diagnostics
                .iter()
                .filter(|d| d.clip_id.as_ref() != Some(clip_id))
                .cloned()
                .collect();
            trk.clips = Arc::from(filtered);
            trk.score_diagnostics = Arc::from(filtered_diags);
            Ok(())
        })
    }

    pub fn with_added_midi_note(
        &self,
        track_id: &TrackId,
        clip_id: &ClipId,
        note: MidiNoteSpec,
    ) -> Result<Self, ProtocolError> {
        note.validate()?;
        let ts = self.time_signature;
        let scale = self.scale;
        let bpm = self.bpm;

        self.map_single_midi_clip(track_id, clip_id, |trk, clip| {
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
                if scale.scale_lock && !trk.is_percussion() && clip.mode != ScoreClipMode::Grid {
                    scale.snap_nearest(note.pitch)
                } else {
                    note.pitch
                };

            let mut inputs: Vec<AuthoredNoteInput> = clip
                .notes
                .iter()
                .map(|n| AuthoredNoteInput {
                    id: n.id,
                    pitch: n.pitch,
                    authored_start_tick: n.authored_start_tick,
                    duration_ticks: n.duration_ticks,
                    authored_velocity: n.authored_velocity,
                })
                .collect();
            inputs.push(AuthoredNoteInput {
                id: note_id,
                pitch: resolved_pitch,
                authored_start_tick: note.start_tick,
                duration_ticks: note.duration_ticks,
                authored_velocity: note.velocity,
            });

            let compiled_notes = humanize_authored_notes(
                inputs,
                clip.bar_start,
                clip.length_bars,
                clip.mode,
                clip.groove.as_deref(),
                clip.ppq,
                clip.humanize,
                bpm,
                ts,
            )?;

            Ok(CompiledMidiClip::new(
                clip.id.clone(),
                Arc::clone(&clip.name),
                clip.bar_start,
                clip.length_bars,
                clip.loop_bars,
                clip.mode,
                clip.grid_resolution,
                clip.groove.clone(),
                clip.ppq,
                clip.humanize,
                compiled_notes,
            )?)
        })
    }

    pub fn with_updated_midi_note(
        &self,
        track_id: &TrackId,
        clip_id: &ClipId,
        note_id: NoteId,
        patch: MidiNotePatch,
    ) -> Result<Self, ProtocolError> {
        patch.validate()?;
        let ts = self.time_signature;
        let scale = self.scale;
        let bpm = self.bpm;

        self.map_single_midi_clip(track_id, clip_id, |trk, clip| {
            let clip_ticks = clip.clip_duration_ticks(ts);
            let mut inputs: Vec<AuthoredNoteInput> = clip
                .notes
                .iter()
                .map(|n| AuthoredNoteInput {
                    id: n.id,
                    pitch: n.pitch,
                    authored_start_tick: n.authored_start_tick,
                    duration_ticks: n.duration_ticks,
                    authored_velocity: n.authored_velocity,
                })
                .collect();

            let target = inputs.iter_mut().find(|n| n.id == note_id).ok_or_else(|| {
                ProtocolError::NotFound {
                    kind: "NoteId",
                    id: note_id.to_string(),
                }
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
                target.pitch =
                    if scale.scale_lock && !trk.is_percussion() && clip.mode != ScoreClipMode::Grid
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

            let compiled_notes = humanize_authored_notes(
                inputs,
                clip.bar_start,
                clip.length_bars,
                clip.mode,
                clip.groove.as_deref(),
                clip.ppq,
                clip.humanize,
                bpm,
                ts,
            )?;

            Ok(CompiledMidiClip::new(
                clip.id.clone(),
                Arc::clone(&clip.name),
                clip.bar_start,
                clip.length_bars,
                clip.loop_bars,
                clip.mode,
                clip.grid_resolution,
                clip.groove.clone(),
                clip.ppq,
                clip.humanize,
                compiled_notes,
            )?)
        })
    }

    pub fn with_deleted_midi_note(
        &self,
        track_id: &TrackId,
        clip_id: &ClipId,
        note_id: NoteId,
    ) -> Result<Self, ProtocolError> {
        let ts = self.time_signature;
        let bpm = self.bpm;

        self.map_single_midi_clip(track_id, clip_id, |_trk, clip| {
            let prev_len = clip.notes.len();
            let inputs: Vec<AuthoredNoteInput> = clip
                .notes
                .iter()
                .filter(|n| n.id != note_id)
                .map(|n| AuthoredNoteInput {
                    id: n.id,
                    pitch: n.pitch,
                    authored_start_tick: n.authored_start_tick,
                    duration_ticks: n.duration_ticks,
                    authored_velocity: n.authored_velocity,
                })
                .collect();

            if inputs.len() == prev_len {
                return Err(ProtocolError::NotFound {
                    kind: "NoteId",
                    id: note_id.to_string(),
                });
            }

            let compiled_notes = humanize_authored_notes(
                inputs,
                clip.bar_start,
                clip.length_bars,
                clip.mode,
                clip.groove.as_deref(),
                clip.ppq,
                clip.humanize,
                bpm,
                ts,
            )?;

            Ok(CompiledMidiClip::new(
                clip.id.clone(),
                Arc::clone(&clip.name),
                clip.bar_start,
                clip.length_bars,
                clip.loop_bars,
                clip.mode,
                clip.grid_resolution,
                clip.groove.clone(),
                clip.ppq,
                clip.humanize,
                compiled_notes,
            )?)
        })
    }

    pub fn with_clip_groove_humanize(
        &self,
        track_id: &TrackId,
        clip_id: &ClipId,
        groove: Option<&str>,
        humanize: HumanizeSpec,
    ) -> Result<Self, ProtocolError> {
        let normalized_humanize = HumanizeSpec::new(
            humanize.timing_ms,
            humanize.velocity_pct,
            humanize.strum_ms,
            humanize.amount,
            humanize.seed,
        )?;
        let normalized_groove: Option<Arc<str>> = match groove {
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return Err(ProtocolError::Format(FormatError::EmptyField {
                        field: "clip.groove",
                    }));
                }
                let canonical = validate_groove_name(trimmed).ok_or_else(|| {
                    ProtocolError::InvalidCommand(format!(
                        "unknown groove template '{trimmed}' (expected one of: {})",
                        CANONICAL_GROOVES.join(", ")
                    ))
                })?;
                Some(Arc::from(canonical))
            }
            None => None,
        };

        self.map_single_midi_clip(track_id, clip_id, |_trk, clip| {
            let mut next_clip = clip.clone();
            next_clip.groove = normalized_groove;
            next_clip.humanize = normalized_humanize;
            Ok(next_clip)
        })
    }

    // --- Built-in Core Rack & 8-Knob Smart Macro Mutations (Slice 04) ---

    fn map_track_rack<F>(&self, track_id: &TrackId, f: F) -> Result<Self, ProtocolError>
    where
        F: FnOnce(&mut CoreRackSpec) -> Result<(), ProtocolError>,
    {
        self.map_single_track(track_id, |trk| {
            let mut next_rack = (*trk.resolved_rack()).clone();
            f(&mut next_rack)?;
            next_rack.validate()?;
            if trk.rack_file.is_none() {
                trk.rack_file = Some(Arc::from(format!("{RACKS_DIR}/{track_id}.rack.toml")));
            }
            trk.rack = Some(Arc::new(next_rack));
            Ok(())
        })
    }

    pub fn with_track_rack(
        &self,
        track_id: &TrackId,
        rack: Option<CoreRackSpec>,
    ) -> Result<Self, ProtocolError> {
        if let Some(ref spec) = rack {
            spec.validate()?;
        }
        self.map_single_track(track_id, |trk| {
            match rack {
                Some(spec) => {
                    if trk.rack_file.is_none() {
                        trk.rack_file =
                            Some(Arc::from(format!("{RACKS_DIR}/{track_id}.rack.toml")));
                    }
                    trk.rack = Some(Arc::new(spec));
                }
                None => {
                    trk.rack = None;
                }
            }
            Ok(())
        })
    }

    pub fn with_rack_instrument(
        &self,
        track_id: &TrackId,
        instrument: RackInstrumentSpec,
    ) -> Result<Self, ProtocolError> {
        instrument.validate()?;
        self.map_track_rack(track_id, |rack| {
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
                            RackInstrumentKind::ExternalPlugin(_) => !t.param.trim().is_empty(),
                        },
                    })
                    .cloned()
                    .collect();
                binding.targets = Arc::from(kept);
            }
            *rack = CoreRackSpec::new(instrument, rack.fx_chain.to_vec(), next_macros)?;
            Ok(())
        })
    }

    pub fn with_rack_instrument_param(
        &self,
        track_id: &TrackId,
        param: &str,
        value: f64,
    ) -> Result<Self, ProtocolError> {
        let trimmed = param.trim();
        if trimmed.is_empty() {
            return Err(ProtocolError::Format(FormatError::EmptyField {
                field: "instrument.params.key",
            }));
        }
        validate_f64_range(
            "instrument.params",
            value,
            MIN_RACK_PARAM_VALUE,
            MAX_RACK_PARAM_VALUE,
        )?;
        let rounded = round_norm_f64(value);
        let key = trimmed.to_owned();
        self.map_track_rack(track_id, |rack| {
            rack.instrument.params.insert(key, rounded);
            Ok(())
        })
    }

    /// Assigns a custom audio sample override onto one of `IsorDrum`'s 16 pads (`0..16`, MIDI `36..=51`).
    pub fn with_drum_pad_sample(
        &self,
        track_id: &TrackId,
        pad_index: u8,
        sample_path: &Path,
        sample_name: Option<&str>,
        sample_sha256: Option<&str>,
    ) -> Result<Self, ProtocolError> {
        if usize::from(pad_index) >= DRUM_PAD_COUNT {
            return Err(ProtocolError::Format(FormatError::OutOfRange {
                field: "drum_pad.pad_index",
                value: f64::from(pad_index),
                min: 0.0,
                max: (DRUM_PAD_COUNT - 1) as f64,
            }));
        }
        let raw_path = sample_path.to_str().ok_or_else(|| {
            ProtocolError::InvalidCommand("drum pad sample_path must be valid UTF-8".to_owned())
        })?;
        let trimmed_path = raw_path.trim();
        if trimmed_path.is_empty() {
            return Err(ProtocolError::Format(FormatError::EmptyField {
                field: "drum_pad.sample_path",
            }));
        }
        let binding = DrumPadBinding::new(
            pad_index,
            Arc::<str>::from(trimmed_path),
            sample_name.map(Arc::from),
            sample_sha256.map(Arc::from),
        )?;
        self.map_track_rack(track_id, |rack| {
            if rack.instrument.kind != RackInstrumentKind::Core(CoreInstrumentKind::Drum) {
                return Err(ProtocolError::InvalidCommand(format!(
                    "track '{track_id}' instrument is not IsorDrum"
                )));
            }
            rack.instrument.set_drum_pad_sample(binding)?;
            Ok(())
        })
    }

    /// Clears a custom audio sample override on one of `IsorDrum`'s 16 pads (`0..16`).
    pub fn with_cleared_drum_pad_sample(
        &self,
        track_id: &TrackId,
        pad_index: u8,
    ) -> Result<Self, ProtocolError> {
        if usize::from(pad_index) >= DRUM_PAD_COUNT {
            return Err(ProtocolError::Format(FormatError::OutOfRange {
                field: "drum_pad.pad_index",
                value: f64::from(pad_index),
                min: 0.0,
                max: (DRUM_PAD_COUNT - 1) as f64,
            }));
        }
        self.map_track_rack(track_id, |rack| {
            if rack.instrument.kind != RackInstrumentKind::Core(CoreInstrumentKind::Drum) {
                return Err(ProtocolError::InvalidCommand(format!(
                    "track '{track_id}' instrument is not IsorDrum"
                )));
            }
            let _ = rack.instrument.clear_drum_pad_sample(pad_index)?;
            Ok(())
        })
    }

    pub fn with_added_rack_fx(
        &self,
        track_id: &TrackId,
        fx: RackFxSpec,
        index: Option<usize>,
    ) -> Result<Self, ProtocolError> {
        fx.validate()?;
        self.map_track_rack(track_id, |rack| {
            if rack.fx_chain.iter().any(|existing| existing.id == fx.id) {
                return Err(ProtocolError::Format(FormatError::DuplicateId {
                    kind: "DeviceId",
                    id: fx.id.to_string(),
                }));
            }
            let mut chain = rack.fx_chain.to_vec();
            match index {
                Some(idx) => {
                    if idx > chain.len() {
                        return Err(ProtocolError::InvalidCommand(format!(
                            "FX insert index {idx} out of bounds ({})",
                            chain.len()
                        )));
                    }
                    chain.insert(idx, fx);
                }
                None => chain.push(fx),
            }
            *rack = CoreRackSpec::new(rack.instrument.clone(), chain, rack.macros.to_vec())?;
            Ok(())
        })
    }

    pub fn with_removed_rack_fx(
        &self,
        track_id: &TrackId,
        device_id: &DeviceId,
    ) -> Result<Self, ProtocolError> {
        self.map_track_rack(track_id, |rack| {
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
            *rack = CoreRackSpec::new(rack.instrument.clone(), next_chain, next_macros)?;
            Ok(())
        })
    }

    pub fn with_reordered_rack_fx(
        &self,
        track_id: &TrackId,
        device_id: &DeviceId,
        target_index: usize,
    ) -> Result<Self, ProtocolError> {
        self.map_track_rack(track_id, |rack| {
            let mut chain = rack.fx_chain.to_vec();
            let from_idx = chain
                .iter()
                .position(|f| f.id == *device_id)
                .ok_or_else(|| ProtocolError::NotFound {
                    kind: "DeviceId",
                    id: device_id.to_string(),
                })?;
            if target_index >= chain.len() {
                return Err(ProtocolError::InvalidCommand(format!(
                    "FX reorder index {target_index} out of bounds ({})",
                    chain.len()
                )));
            }
            let item = chain.remove(from_idx);
            chain.insert(target_index, item);
            *rack = CoreRackSpec::new(rack.instrument.clone(), chain, rack.macros.to_vec())?;
            Ok(())
        })
    }

    pub fn with_rack_fx_enabled(
        &self,
        track_id: &TrackId,
        device_id: &DeviceId,
        enabled: bool,
    ) -> Result<Self, ProtocolError> {
        self.map_track_rack(track_id, |rack| {
            let mut chain = rack.fx_chain.to_vec();
            let fx_slot = chain
                .iter_mut()
                .find(|f| f.id == *device_id)
                .ok_or_else(|| ProtocolError::NotFound {
                    kind: "DeviceId",
                    id: device_id.to_string(),
                })?;
            fx_slot.enabled = enabled;
            rack.fx_chain = Arc::from(chain);
            Ok(())
        })
    }

    pub fn with_rack_fx_param(
        &self,
        track_id: &TrackId,
        device_id: &DeviceId,
        param: &str,
        value: f64,
    ) -> Result<Self, ProtocolError> {
        let trimmed = param.trim();
        if trimmed.is_empty() {
            return Err(ProtocolError::Format(FormatError::EmptyField {
                field: "fx_chain.params.key",
            }));
        }
        validate_f64_range(
            "fx_chain.params",
            value,
            MIN_RACK_PARAM_VALUE,
            MAX_RACK_PARAM_VALUE,
        )?;
        let rounded = round_norm_f64(value);
        let key = trimmed.to_owned();
        self.map_track_rack(track_id, |rack| {
            let mut chain = rack.fx_chain.to_vec();
            let fx_slot = chain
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
    }

    pub fn with_macro_value(
        &self,
        track_id: &TrackId,
        slot: u8,
        value: f64,
    ) -> Result<Self, ProtocolError> {
        if slot == 0 || slot > MAX_MACRO_SLOTS {
            return Err(ProtocolError::Format(FormatError::InvalidMacroSlot(slot)));
        }
        validate_f64_range("macros.value", value, 0.0, 1.0)?;
        let rounded = round_norm_f64(value);
        self.map_track_rack(track_id, |rack| {
            let mut macros = rack.macros.to_vec();
            if let Some(existing) = macros.iter_mut().find(|m| m.slot == slot) {
                existing.value = rounded;
            } else {
                let label = DEFAULT_CORE_MACRO_LABELS
                    .get(usize::from(slot.saturating_sub(1)))
                    .copied()
                    .unwrap_or("Macro");
                macros.push(MacroBinding::new(slot, label, rounded, Vec::new())?);
                macros.sort_by_key(|m| m.slot);
            }
            *rack = CoreRackSpec::new(rack.instrument.clone(), rack.fx_chain.to_vec(), macros)?;
            Ok(())
        })
    }

    pub fn with_macro_binding(
        &self,
        track_id: &TrackId,
        binding: MacroBinding,
    ) -> Result<Self, ProtocolError> {
        binding.validate()?;
        self.map_track_rack(track_id, |rack| {
            let mut macros = rack.macros.to_vec();
            if let Some(existing) = macros.iter_mut().find(|m| m.slot == binding.slot) {
                *existing = binding;
            } else {
                macros.push(binding);
            }
            *rack = CoreRackSpec::new(rack.instrument.clone(), rack.fx_chain.to_vec(), macros)?;
            Ok(())
        })
    }

    pub fn with_removed_macro_binding(
        &self,
        track_id: &TrackId,
        slot: u8,
    ) -> Result<Self, ProtocolError> {
        if slot == 0 || slot > MAX_MACRO_SLOTS {
            return Err(ProtocolError::Format(FormatError::InvalidMacroSlot(slot)));
        }
        self.map_track_rack(track_id, |rack| {
            let prev_len = rack.macros.len();
            let filtered: Vec<MacroBinding> = rack
                .macros
                .iter()
                .filter(|m| m.slot != slot)
                .cloned()
                .collect();
            if filtered.len() == prev_len {
                return Err(ProtocolError::NotFound {
                    kind: "MacroSlot",
                    id: slot.to_string(),
                });
            }
            *rack = CoreRackSpec::new(rack.instrument.clone(), rack.fx_chain.to_vec(), filtered)?;
            Ok(())
        })
    }

    // --- Audio Clips & Media Import Mutations (Slice 05) ---

    /// Validates that an [`ImportJob`]'s optional `target_track_id` exists and matches `media_kind`.
    pub fn validate_import_target_track(
        &self,
        target_track_id: Option<&TrackId>,
        media_kind: ImportMediaKind,
    ) -> Result<(), ProtocolError> {
        let Some(track_id) = target_track_id else {
            return Ok(());
        };
        let track = self
            .tracks
            .iter()
            .find(|t| t.id == *track_id)
            .ok_or_else(|| ProtocolError::NotFound {
                kind: "TrackId",
                id: track_id.to_string(),
            })?;
        if media_kind.is_audio() && track.kind != TrackKind::Audio {
            return Err(ProtocolError::Format(FormatError::NonAudioTrackClips {
                track_id: track_id.to_string(),
                kind: track.kind,
            }));
        }
        if media_kind.is_midi() && track.kind != TrackKind::Midi {
            return Err(ProtocolError::Format(FormatError::NonMidiTrackClips {
                track_id: track_id.to_string(),
                kind: track.kind,
            }));
        }
        Ok(())
    }

    /// Generates a unique `TrackId` with the given snake-case `prefix` that does not collide with existing tracks.
    #[must_use]
    pub fn next_unique_track_id(&self, prefix: &str) -> TrackId {
        let mut index: u64 = 1;
        loop {
            let candidate = format!("{prefix}_{index}");
            if !self.tracks.iter().any(|t| t.id.as_str() == candidate)
                && let Ok(id) = TrackId::new(candidate)
            {
                return id;
            }
            index = index.saturating_add(1);
        }
    }

    /// Generates a unique `ClipId` with `prefix` across all clips (MIDI + Audio) on `track_id` (or all tracks if `None`).
    #[must_use]
    pub fn next_unique_clip_id(&self, track_id: Option<&TrackId>, prefix: &str) -> ClipId {
        let mut index: u64 = 1;
        loop {
            let candidate = format!("{prefix}_{index}");
            let collides = match track_id {
                Some(tid) => self.tracks.iter().find(|t| t.id == *tid).is_some_and(|t| {
                    t.clips.iter().any(|c| c.id.as_str() == candidate)
                        || t.audio_clips.iter().any(|c| c.id.as_str() == candidate)
                }),
                None => self.tracks.iter().any(|t| {
                    t.clips.iter().any(|c| c.id.as_str() == candidate)
                        || t.audio_clips.iter().any(|c| c.id.as_str() == candidate)
                }),
            };
            if !collides && let Ok(id) = ClipId::new(candidate) {
                return id;
            }
            index = index.saturating_add(1);
        }
    }

    pub fn with_upserted_audio_clip(
        &self,
        track_id: &TrackId,
        clip: AudioClipSnapshot,
    ) -> Result<Self, ProtocolError> {
        clip.validate()?;
        self.map_single_track(track_id, |trk| {
            if trk.kind != TrackKind::Audio {
                return Err(ProtocolError::Format(FormatError::NonAudioTrackClips {
                    track_id: track_id.to_string(),
                    kind: trk.kind,
                }));
            }
            let mut clips = trk.audio_clips.to_vec();
            if let Some(existing) = clips.iter_mut().find(|c| c.id == clip.id) {
                *existing = Arc::new(clip);
            } else {
                clips.push(Arc::new(clip));
            }
            clips.sort_by(|a, b| {
                a.start_tick
                    .cmp(&b.start_tick)
                    .then_with(|| a.id.cmp(&b.id))
            });
            trk.audio_clips = Arc::from(clips);
            Ok(())
        })
    }

    pub fn with_removed_audio_clip(
        &self,
        track_id: &TrackId,
        clip_id: &ClipId,
    ) -> Result<Self, ProtocolError> {
        self.map_single_track(track_id, |trk| {
            if trk.kind != TrackKind::Audio {
                return Err(ProtocolError::Format(FormatError::NonAudioTrackClips {
                    track_id: track_id.to_string(),
                    kind: trk.kind,
                }));
            }
            let prev_len = trk.audio_clips.len();
            let filtered: Vec<Arc<AudioClipSnapshot>> = trk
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
            trk.audio_clips = Arc::from(filtered);
            Ok(())
        })
    }

    /// Places an imported [`AudioClipSnapshot`] onto `target_track_id` (or creates a new `TrackKind::Audio` track if `None`)
    /// in one atomic state transition.
    pub fn with_imported_audio_clip(
        &self,
        target_track_id: Option<&TrackId>,
        fallback_track_name: &str,
        clip: AudioClipSnapshot,
    ) -> Result<(Self, TrackId), ProtocolError> {
        clip.validate()?;
        if let Some(tid) = target_track_id {
            let next = self.with_upserted_audio_clip(tid, clip)?;
            return Ok((next, tid.clone()));
        }
        let new_id = self.next_unique_track_id("trk_audio");
        let track_name = fallback_track_name.trim();
        let safe_name = if track_name.is_empty() {
            "Audio Track"
        } else {
            track_name
        };
        let with_track =
            self.with_added_track(new_id.clone(), safe_name, TrackKind::Audio, None)?;
        let next = with_track.with_upserted_audio_clip(&new_id, clip)?;
        Ok((next, new_id))
    }

    /// Places an imported [`CompiledMidiClip`] onto `target_track_id` (or creates a new `TrackKind::Midi` track if `None`)
    /// in one atomic state transition.
    pub fn with_imported_midi_clip(
        &self,
        target_track_id: Option<&TrackId>,
        fallback_track_name: &str,
        clip: CompiledMidiClip,
    ) -> Result<(Self, TrackId), ProtocolError> {
        clip.validate()?;
        if let Some(tid) = target_track_id {
            let next = self.with_upserted_midi_clip(tid, clip)?;
            return Ok((next, tid.clone()));
        }
        let new_id = self.next_unique_track_id("trk_midi");
        let track_name = fallback_track_name.trim();
        let safe_name = if track_name.is_empty() {
            "MIDI Track"
        } else {
            track_name
        };
        let with_track = self.with_added_track(new_id.clone(), safe_name, TrackKind::Midi, None)?;
        let next = with_track.with_upserted_midi_clip(&new_id, clip)?;
        Ok((next, new_id))
    }
}

// ---------------------------------------------------------------------------
// Atomic A/B Preview Branch & Bounded Undo/Redo SessionStore
// ---------------------------------------------------------------------------

/// Non-destructive Musical Diff preview fork (`AbSlot::PreviewB`) anchored to a base revision.
#[derive(Clone, Debug, PartialEq)]
pub struct PreviewBranch {
    base_revision: RevisionId,
    preview_revision: RevisionId,
    summary: Arc<str>,
    state: SessionState,
    acoustic: PreviewAcousticUpdate,
}

impl PreviewBranch {
    #[must_use]
    pub fn new(
        base_revision: RevisionId,
        preview_revision: RevisionId,
        summary: impl Into<Arc<str>>,
        state: SessionState,
    ) -> Self {
        let raw = summary.into();
        let trimmed = raw.trim();
        let normalized_summary = if trimmed.is_empty() {
            Arc::from("Studio Crew Preview")
        } else if trimmed.len() == raw.len() {
            raw
        } else {
            Arc::from(trimmed)
        };
        Self {
            base_revision,
            preview_revision,
            summary: normalized_summary,
            state,
            acoustic: PreviewAcousticUpdate::default(),
        }
    }

    #[must_use]
    pub const fn base_revision(&self) -> RevisionId {
        self.base_revision
    }

    #[must_use]
    pub const fn preview_revision(&self) -> RevisionId {
        self.preview_revision
    }

    #[must_use]
    pub fn summary(&self) -> &Arc<str> {
        &self.summary
    }

    #[must_use]
    pub const fn state(&self) -> &SessionState {
        &self.state
    }

    #[must_use]
    pub const fn integrated_lufs(&self) -> Option<f32> {
        self.acoustic.integrated_lufs
    }

    #[must_use]
    pub const fn true_peak_dbtp(&self) -> Option<f32> {
        self.acoustic.true_peak_dbtp
    }

    #[must_use]
    pub const fn clipped_samples(&self) -> u64 {
        self.acoustic.clipped_samples
    }

    #[must_use]
    pub const fn base_integrated_lufs(&self) -> Option<f32> {
        self.acoustic.base_integrated_lufs
    }

    #[must_use]
    pub const fn base_true_peak_dbtp(&self) -> Option<f32> {
        self.acoustic.base_true_peak_dbtp
    }

    #[must_use]
    pub const fn low_end_masking_count(&self) -> u32 {
        self.acoustic.low_end_masking_count
    }

    #[must_use]
    pub fn low_end_masking_summary(&self) -> Option<&Arc<str>> {
        self.acoustic.low_end_masking_summary.as_ref()
    }

    #[must_use]
    pub fn clipping_tracks(&self) -> &[TrackId] {
        &self.acoustic.clipping_tracks
    }

    #[must_use]
    pub fn masking_tracks(&self) -> &[TrackId] {
        &self.acoustic.masking_tracks
    }

    #[must_use]
    pub const fn acoustic_update(&self) -> &PreviewAcousticUpdate {
        &self.acoustic
    }

    #[must_use]
    pub fn to_diff_summary(&self) -> MusicalDiffSummary {
        MusicalDiffSummary {
            base_revision: self.base_revision,
            preview_revision: self.preview_revision,
            summary: Arc::clone(&self.summary),
            integrated_lufs: self.acoustic.integrated_lufs,
            true_peak_dbtp: self.acoustic.true_peak_dbtp,
            clipped_samples: self.acoustic.clipped_samples,
            base_integrated_lufs: self.acoustic.base_integrated_lufs,
            base_true_peak_dbtp: self.acoustic.base_true_peak_dbtp,
            low_end_masking_count: self.acoustic.low_end_masking_count,
            low_end_masking_summary: self.acoustic.low_end_masking_summary.clone(),
            clipping_tracks: self.acoustic.clipping_tracks.clone(),
            masking_tracks: self.acoustic.masking_tracks.clone(),
        }
    }

    pub fn set_acoustic_metrics(
        &mut self,
        integrated_lufs: Option<f32>,
        true_peak_dbtp: Option<f32>,
        clipped_samples: u64,
    ) {
        self.acoustic = PreviewAcousticUpdate {
            integrated_lufs,
            true_peak_dbtp,
            clipped_samples,
            ..PreviewAcousticUpdate::default()
        };
    }

    pub fn set_acoustic_update(&mut self, update: PreviewAcousticUpdate) {
        self.acoustic = update;
    }
}

/// Control-plane document store managing [`SessionState`], bounded Undo/Redo history,
/// and non-destructive [`PreviewBranch`] A/B switching.
#[derive(Clone, Debug)]
pub struct SessionStore {
    revision_id: RevisionId,
    base_state: SessionState,
    preview: Option<PreviewBranch>,
    active_ab_slot: AbSlot,
    undo_stack: VecDeque<SessionState>,
    redo_stack: Vec<SessionState>,
    max_undo_depth: usize,
    is_playing: bool,
    loop_range: Option<LoopRange>,
    playhead_samples: SamplePos,
    project_path: Option<PathBuf>,
    selected_harness: AcpHarnessKind,
}

impl Default for SessionStore {
    fn default() -> Self {
        Self::new(SessionState::default())
    }
}

impl SessionStore {
    #[must_use]
    pub fn new(initial_state: SessionState) -> Self {
        Self::with_max_undo_depth(initial_state, DEFAULT_MAX_UNDO_DEPTH)
    }

    #[must_use]
    pub fn with_max_undo_depth(initial_state: SessionState, max_undo_depth: usize) -> Self {
        let cap = max_undo_depth.max(1);
        let initial_loop = initial_state.default_loop_range();
        Self {
            revision_id: RevisionId::INITIAL,
            base_state: initial_state,
            preview: None,
            active_ab_slot: AbSlot::OriginalA,
            undo_stack: VecDeque::new(),
            redo_stack: Vec::new(),
            max_undo_depth: cap,
            is_playing: false,
            loop_range: initial_loop,
            playhead_samples: SamplePos::ZERO,
            project_path: None,
            selected_harness: AcpHarnessKind::default(),
        }
    }

    #[must_use]
    pub const fn revision_id(&self) -> RevisionId {
        self.revision_id
    }

    #[must_use]
    pub const fn base_state(&self) -> &SessionState {
        &self.base_state
    }

    #[must_use]
    pub const fn preview_branch(&self) -> Option<&PreviewBranch> {
        self.preview.as_ref()
    }

    /// Returns the currently viewed/audible [`SessionState`] according to `active_ab_slot`.
    #[must_use]
    pub fn active_state(&self) -> &SessionState {
        if self.active_ab_slot == AbSlot::PreviewB
            && let Some(ref preview) = self.preview
        {
            return &preview.state;
        }
        &self.base_state
    }

    /// Returns `PreviewB`'s [`SessionState`] whenever a preview branch is pending (regardless of
    /// `active_ab_slot`), falling back to `base_state` when no preview is pending.
    #[must_use]
    pub const fn preview_or_base_state(&self) -> &SessionState {
        match self.preview {
            Some(ref preview) => &preview.state,
            None => &self.base_state,
        }
    }

    #[must_use]
    pub const fn active_ab_slot(&self) -> AbSlot {
        self.active_ab_slot
    }

    #[must_use]
    pub const fn has_pending_preview(&self) -> bool {
        self.preview.is_some()
    }

    #[must_use]
    pub fn can_undo(&self) -> bool {
        !self.has_pending_preview() && !self.undo_stack.is_empty()
    }

    #[must_use]
    pub fn can_redo(&self) -> bool {
        !self.has_pending_preview() && !self.redo_stack.is_empty()
    }

    #[must_use]
    pub fn undo_depth(&self) -> usize {
        self.undo_stack.len()
    }

    #[must_use]
    pub fn redo_depth(&self) -> usize {
        self.redo_stack.len()
    }

    #[must_use]
    pub const fn max_undo_depth(&self) -> usize {
        self.max_undo_depth
    }

    #[must_use]
    pub const fn is_playing(&self) -> bool {
        self.is_playing
    }

    #[must_use]
    pub const fn loop_range(&self) -> Option<LoopRange> {
        self.loop_range
    }

    #[must_use]
    pub const fn playhead_samples(&self) -> SamplePos {
        self.playhead_samples
    }

    #[must_use]
    pub fn project_path(&self) -> Option<&Path> {
        self.project_path.as_deref()
    }

    #[must_use]
    pub const fn selected_harness(&self) -> AcpHarnessKind {
        self.selected_harness
    }

    pub fn set_selected_harness(&mut self, harness: AcpHarnessKind) {
        self.selected_harness = harness;
    }

    /// Builds an `O(1)` structural-sharing [`SessionViewSnapshot`] for GPUI subscribers.
    #[must_use]
    pub fn snapshot(&self) -> SessionViewSnapshot {
        self.build_snapshot_for_state(self.active_state())
    }

    /// Builds an `O(1)` [`SessionViewSnapshot`] specifically for `OriginalA` (`base_state`).
    #[must_use]
    pub fn base_snapshot(&self) -> SessionViewSnapshot {
        self.build_snapshot_for_state(&self.base_state)
    }

    /// Builds an `O(1)` [`SessionViewSnapshot`] for `PreviewB` when a preview branch is active.
    #[must_use]
    pub fn preview_snapshot(&self) -> Option<SessionViewSnapshot> {
        self.preview
            .as_ref()
            .map(|branch| self.build_snapshot_for_state(&branch.state))
    }

    /// Validates a live MIDI message and resolves `target_track_id` against the active track list
    /// without mutating session state, history, or `revision_id`.
    pub fn resolve_live_midi_track(
        &self,
        target_track_id: Option<&TrackId>,
        message: LiveMidiMessage,
    ) -> Result<Option<u16>, ProtocolError> {
        message.validate()?;
        let Some(track_id) = target_track_id else {
            return Ok(None);
        };
        let tracks = self.active_state().tracks();
        let Some(pos) = tracks.iter().position(|t| &t.id == track_id) else {
            return Err(ProtocolError::NotFound {
                kind: "track",
                id: track_id.as_str().to_owned(),
            });
        };
        Ok(u16::try_from(pos).ok())
    }

    fn build_snapshot_for_state(&self, state: &SessionState) -> SessionViewSnapshot {
        let pending_diff = self
            .preview
            .as_ref()
            .map(|branch| Arc::new(branch.to_diff_summary()));

        SessionViewSnapshot {
            revision_id: self.revision_id,
            active_ab_slot: self.active_ab_slot,
            has_pending_preview: self.preview.is_some(),
            can_undo: self.can_undo(),
            can_redo: self.can_redo(),
            transport: TransportMeta {
                title: Arc::clone(state.title()),
                bpm: state.bpm(),
                time_signature: state.time_signature(),
                ppq: state.ppq(),
                scale: state.scale(),
                is_playing: self.is_playing,
                loop_range: self.loop_range,
            },
            master: state.master(),
            sections: Arc::clone(state.sections()),
            chords: Arc::clone(state.chords()),
            tracks: Arc::clone(state.tracks()),
            pending_diff,
        }
    }

    fn push_undo_entry(&mut self, previous_base: SessionState) {
        if self.undo_stack.len() >= self.max_undo_depth {
            let _ = self.undo_stack.pop_front();
        }
        self.undo_stack.push_back(previous_base);
    }

    fn mutate_target_state<F>(
        &mut self,
        next_revision: RevisionId,
        f: F,
    ) -> Result<(), ProtocolError>
    where
        F: FnOnce(&SessionState) -> Result<SessionState, ProtocolError>,
    {
        if self.active_ab_slot == AbSlot::PreviewB
            && let Some(ref mut preview) = self.preview
        {
            let updated = f(&preview.state)?;
            preview.state = updated;
            preview.preview_revision = next_revision;
            return Ok(());
        }

        let updated = f(&self.base_state)?;
        let previous = std::mem::replace(&mut self.base_state, updated);
        self.push_undo_entry(previous);
        self.redo_stack.clear();
        Ok(())
    }

    /// Installs a freshly loaded `<name>.isor/` [`SessionState`], resetting history, preview, and transport.
    pub fn install_opened_project(
        &mut self,
        path: PathBuf,
        loaded_state: SessionState,
    ) -> SessionViewSnapshot {
        if path.exists() {
            let _ = clean_preview_staging_dir(&path);
        }
        self.base_state = loaded_state;
        self.preview = None;
        self.active_ab_slot = AbSlot::OriginalA;
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.is_playing = false;
        self.loop_range = None;
        self.playhead_samples = SamplePos::ZERO;
        self.project_path = Some(path);
        self.revision_id = self.revision_id.next();
        self.snapshot()
    }

    /// Atomically forks `PreviewBranch` from `base_state` (if none exists) and mutates ONLY
    /// `preview.state` (never mutating `base_state` or pushing onto `undo_stack`, even when the UI
    /// toggled `active_ab_slot` to `AbSlot::OriginalA`), switching `active_ab_slot` to `PreviewB`.
    pub fn mutate_preview_state<F, T>(
        &mut self,
        summary: impl Into<Arc<str>>,
        mutator: F,
    ) -> Result<(SessionViewSnapshot, RevisionId, T), ProtocolError>
    where
        F: FnOnce(&SessionState, RevisionId) -> Result<(SessionState, T), ProtocolError>,
    {
        let next_rev = self.revision_id.next();
        let source_state = self.preview_or_base_state();
        let (updated_state, output) = mutator(source_state, next_rev)?;

        let raw_summary: Arc<str> = summary.into();
        let trimmed = raw_summary.trim();
        let normalized_summary: Arc<str> = if trimmed.is_empty() {
            Arc::from("Studio Crew Preview")
        } else if trimmed.len() == raw_summary.len() {
            raw_summary
        } else {
            Arc::from(trimmed)
        };

        if let Some(ref mut existing) = self.preview {
            existing.state = updated_state;
            existing.preview_revision = next_rev;
            existing.summary = normalized_summary;
        } else {
            self.preview = Some(PreviewBranch::new(
                self.revision_id,
                next_rev,
                normalized_summary,
                updated_state,
            ));
        }
        self.active_ab_slot = AbSlot::PreviewB;
        self.revision_id = next_rev;
        Ok((self.snapshot(), next_rev, output))
    }

    /// Updates acoustic loudness and true-peak measurements on the active [`PreviewBranch`],
    /// clearing A/B baseline and low-end masking metadata for legacy preview-only callers.
    pub fn set_preview_acoustic_metrics(
        &mut self,
        integrated_lufs: Option<f32>,
        true_peak_dbtp: Option<f32>,
        clipped_samples: u64,
    ) -> Result<SessionViewSnapshot, ProtocolError> {
        self.set_preview_acoustic_update(PreviewAcousticUpdate {
            integrated_lufs,
            true_peak_dbtp,
            clipped_samples,
            ..PreviewAcousticUpdate::default()
        })
    }

    /// Updates acoustic measurements if a [`PreviewBranch`] is active, returning `Ok(None)` when
    /// no preview branch is pending.
    pub fn update_preview_acoustic_metrics_if_active(
        &mut self,
        integrated_lufs: Option<f32>,
        true_peak_dbtp: Option<f32>,
        clipped_samples: u64,
    ) -> Result<Option<SessionViewSnapshot>, ProtocolError> {
        self.update_preview_acoustic_update_if_active(PreviewAcousticUpdate {
            integrated_lufs,
            true_peak_dbtp,
            clipped_samples,
            ..PreviewAcousticUpdate::default()
        })
    }

    /// Applies a validated [`PreviewAcousticUpdate`] to the active [`PreviewBranch`] and
    /// advances `revision_id`.
    pub fn set_preview_acoustic_update(
        &mut self,
        update: PreviewAcousticUpdate,
    ) -> Result<SessionViewSnapshot, ProtocolError> {
        let normalized = update.normalized()?;
        let next_rev = self.revision_id.next();
        let Some(ref mut preview) = self.preview else {
            return Err(ProtocolError::InvalidCommand(
                "cannot update preview acoustic metrics when no preview branch is active"
                    .to_owned(),
            ));
        };
        preview.set_acoustic_update(normalized);
        preview.preview_revision = next_rev;
        self.revision_id = next_rev;
        Ok(self.snapshot())
    }

    /// Applies a validated [`PreviewAcousticUpdate`] if a [`PreviewBranch`] is active,
    /// returning `Ok(None)` when no preview branch is pending.
    pub fn update_preview_acoustic_update_if_active(
        &mut self,
        update: PreviewAcousticUpdate,
    ) -> Result<Option<SessionViewSnapshot>, ProtocolError> {
        let normalized = update.normalized()?;
        if !self.has_pending_preview() {
            return Ok(None);
        }
        self.set_preview_acoustic_update(normalized).map(Some)
    }

    /// Records completion of an atomic `<name>.isor/` save and advances `revision_id`.
    pub fn mark_project_saved(&mut self, path: PathBuf) -> SessionViewSnapshot {
        self.project_path = Some(path);
        self.revision_id = self.revision_id.next();
        self.snapshot()
    }

    /// Applies a pre-decoded audio clip import atomically to the active state (base or PreviewB) and advances `revision_id`.
    pub fn commit_imported_audio_clip(
        &mut self,
        target_track_id: Option<&TrackId>,
        fallback_track_name: &str,
        clip: AudioClipSnapshot,
    ) -> Result<SessionViewSnapshot, ProtocolError> {
        let next_rev = self.revision_id.next();
        self.mutate_target_state(next_rev, |s| {
            let (updated, _) =
                s.with_imported_audio_clip(target_track_id, fallback_track_name, clip)?;
            Ok(updated)
        })?;
        self.revision_id = next_rev;
        Ok(self.snapshot())
    }

    /// Applies a pre-parsed MIDI clip import atomically to the active state (base or PreviewB) and advances `revision_id`.
    pub fn commit_imported_midi_clip(
        &mut self,
        target_track_id: Option<&TrackId>,
        fallback_track_name: &str,
        clip: CompiledMidiClip,
    ) -> Result<SessionViewSnapshot, ProtocolError> {
        let next_rev = self.revision_id.next();
        self.mutate_target_state(next_rev, |s| {
            let (updated, _) =
                s.with_imported_midi_clip(target_track_id, fallback_track_name, clip)?;
            Ok(updated)
        })?;
        self.revision_id = next_rev;
        Ok(self.snapshot())
    }

    /// Applies any [`ProjectCommand`] variant atomically and returns the updated [`SessionViewSnapshot`].
    #[allow(clippy::too_many_lines)]
    pub fn apply_command(
        &mut self,
        cmd: ProjectCommand,
    ) -> Result<SessionViewSnapshot, ProtocolError> {
        let next_rev = self.revision_id.next();

        match cmd {
            ProjectCommand::SetPlaying(playing) => {
                self.is_playing = playing;
            }
            ProjectCommand::Seek(pos) => {
                self.playhead_samples = pos;
            }
            ProjectCommand::SetTitle(title) => {
                self.mutate_target_state(next_rev, |s| s.with_title(&title))?;
            }
            ProjectCommand::SetBpm(bpm) => {
                self.mutate_target_state(next_rev, |s| s.with_bpm(bpm))?;
            }
            ProjectCommand::SetTimeSignature(ts) => {
                self.mutate_target_state(next_rev, |s| s.with_time_signature(ts))?;
            }
            ProjectCommand::SetScale(scale) => {
                self.mutate_target_state(next_rev, |s| Ok(s.with_scale(scale)))?;
            }
            ProjectCommand::SetLoopRange(loop_range) => {
                if let Some(ref lr) = loop_range {
                    lr.validate()?;
                }
                self.loop_range = loop_range;
            }
            ProjectCommand::SendLiveMidi {
                target_track_id,
                message,
                ..
            } => {
                let _ = self.resolve_live_midi_track(target_track_id.as_ref(), message)?;
                // Ephemeral real-time command: zero revision bump and zero history mutation.
                return Ok(self.snapshot());
            }
            ProjectCommand::AddTrack {
                track_id,
                name,
                kind,
                register_hint,
            } => {
                self.mutate_target_state(next_rev, |s| {
                    s.with_added_track(track_id, &name, kind, register_hint.as_deref())
                })?;
            }
            ProjectCommand::RenameTrack { track_id, name } => {
                self.mutate_target_state(next_rev, |s| s.with_renamed_track(&track_id, &name))?;
            }
            ProjectCommand::ReorderTrack {
                track_id,
                target_index,
            } => {
                self.mutate_target_state(next_rev, |s| {
                    s.with_reordered_track(&track_id, target_index)
                })?;
            }
            ProjectCommand::RemoveTrack { track_id } => {
                self.mutate_target_state(next_rev, |s| s.with_removed_track(&track_id))?;
            }
            ProjectCommand::SetTrackMute { track_id, mute } => {
                self.mutate_target_state(next_rev, |s| s.with_track_mute(&track_id, mute))?;
            }
            ProjectCommand::SetTrackSolo { track_id, solo } => {
                self.mutate_target_state(next_rev, |s| s.with_track_solo(&track_id, solo))?;
            }
            ProjectCommand::SetTrackGainDb { track_id, gain_db } => {
                self.mutate_target_state(next_rev, |s| s.with_track_gain_db(&track_id, gain_db))?;
            }
            ProjectCommand::SetTrackPan { track_id, pan } => {
                self.mutate_target_state(next_rev, |s| s.with_track_pan(&track_id, pan))?;
            }
            ProjectCommand::SetTrackHpfHz { track_id, hpf_hz } => {
                self.mutate_target_state(next_rev, |s| s.with_track_hpf_hz(&track_id, hpf_hz))?;
            }
            ProjectCommand::SetTrackSidechain {
                track_id,
                sidechain,
            } => {
                self.mutate_target_state(next_rev, |s| {
                    s.with_track_sidechain(&track_id, sidechain)
                })?;
            }
            ProjectCommand::SetTrackRegisterHint {
                track_id,
                register_hint,
            } => {
                self.mutate_target_state(next_rev, |s| {
                    s.with_track_register_hint(&track_id, register_hint.as_deref())
                })?;
            }
            ProjectCommand::SetTrackSends { track_id, sends } => {
                self.mutate_target_state(next_rev, |s| s.with_track_sends(&track_id, sends))?;
            }
            ProjectCommand::UpsertTrackAutomation { track_id, lane } => {
                self.mutate_target_state(next_rev, |s| {
                    s.with_upserted_track_automation(&track_id, lane)
                })?;
            }
            ProjectCommand::SetMasterGainDb(gain_db) => {
                self.mutate_target_state(next_rev, |s| s.with_master_gain_db(gain_db))?;
            }
            ProjectCommand::SetMasterLimiterCeilingDbtp(ceiling) => {
                self.mutate_target_state(next_rev, |s| {
                    s.with_master_limiter_ceiling_dbtp(ceiling)
                })?;
            }
            ProjectCommand::AddSection(section) => {
                self.mutate_target_state(next_rev, |s| s.with_added_section(section))?;
            }
            ProjectCommand::UpdateSection(section) => {
                self.mutate_target_state(next_rev, |s| s.with_updated_section(section))?;
            }
            ProjectCommand::RemoveSection { section_id } => {
                self.mutate_target_state(next_rev, |s| s.with_removed_section(&section_id))?;
            }
            ProjectCommand::SetChordEvent(chord) => {
                self.mutate_target_state(next_rev, |s| s.with_chord_event(chord))?;
            }
            ProjectCommand::RemoveChordEvent { position } => {
                self.mutate_target_state(next_rev, |s| s.with_removed_chord_event(position))?;
            }
            ProjectCommand::SetTrackScoreDsl {
                track_id,
                score_dsl,
            } => {
                self.mutate_target_state(next_rev, |s| {
                    s.with_track_score_dsl(&track_id, &score_dsl)
                })?;
            }
            ProjectCommand::UpsertMidiClip { track_id, clip } => {
                self.mutate_target_state(next_rev, |s| s.with_upserted_midi_clip(&track_id, clip))?;
            }
            ProjectCommand::RemoveMidiClip { track_id, clip_id } => {
                self.mutate_target_state(next_rev, |s| {
                    s.with_removed_midi_clip(&track_id, &clip_id)
                })?;
            }
            ProjectCommand::AddMidiNote {
                track_id,
                clip_id,
                note,
            } => {
                self.mutate_target_state(next_rev, |s| {
                    s.with_added_midi_note(&track_id, &clip_id, note)
                })?;
            }
            ProjectCommand::UpdateMidiNote {
                track_id,
                clip_id,
                note_id,
                patch,
            } => {
                self.mutate_target_state(next_rev, |s| {
                    s.with_updated_midi_note(&track_id, &clip_id, note_id, patch)
                })?;
            }
            ProjectCommand::DeleteMidiNote {
                track_id,
                clip_id,
                note_id,
            } => {
                self.mutate_target_state(next_rev, |s| {
                    s.with_deleted_midi_note(&track_id, &clip_id, note_id)
                })?;
            }
            ProjectCommand::SetClipGrooveHumanize {
                track_id,
                clip_id,
                groove,
                humanize,
            } => {
                self.mutate_target_state(next_rev, |s| {
                    s.with_clip_groove_humanize(&track_id, &clip_id, groove.as_deref(), humanize)
                })?;
            }
            ProjectCommand::SetTrackRack { track_id, rack } => {
                self.mutate_target_state(next_rev, |s| s.with_track_rack(&track_id, rack))?;
            }
            ProjectCommand::SetRackInstrument {
                track_id,
                instrument,
            } => {
                self.mutate_target_state(next_rev, |s| {
                    s.with_rack_instrument(&track_id, instrument)
                })?;
            }
            ProjectCommand::SetRackInstrumentParam {
                track_id,
                param,
                value,
            } => {
                self.mutate_target_state(next_rev, |s| {
                    s.with_rack_instrument_param(&track_id, &param, value)
                })?;
            }
            ProjectCommand::AddRackFx {
                track_id,
                fx,
                index,
            } => {
                self.mutate_target_state(next_rev, |s| s.with_added_rack_fx(&track_id, fx, index))?;
            }
            ProjectCommand::RemoveRackFx {
                track_id,
                device_id,
            } => {
                self.mutate_target_state(next_rev, |s| {
                    s.with_removed_rack_fx(&track_id, &device_id)
                })?;
            }
            ProjectCommand::ReorderRackFx {
                track_id,
                device_id,
                target_index,
            } => {
                self.mutate_target_state(next_rev, |s| {
                    s.with_reordered_rack_fx(&track_id, &device_id, target_index)
                })?;
            }
            ProjectCommand::SetRackFxEnabled {
                track_id,
                device_id,
                enabled,
            } => {
                self.mutate_target_state(next_rev, |s| {
                    s.with_rack_fx_enabled(&track_id, &device_id, enabled)
                })?;
            }
            ProjectCommand::SetRackFxParam {
                track_id,
                device_id,
                param,
                value,
            } => {
                self.mutate_target_state(next_rev, |s| {
                    s.with_rack_fx_param(&track_id, &device_id, &param, value)
                })?;
            }
            ProjectCommand::SetMacroValue {
                track_id,
                slot,
                value,
            } => {
                self.mutate_target_state(next_rev, |s| s.with_macro_value(&track_id, slot, value))?;
            }
            ProjectCommand::SetMacroBinding { track_id, binding } => {
                self.mutate_target_state(next_rev, |s| s.with_macro_binding(&track_id, binding))?;
            }
            ProjectCommand::RemoveMacroBinding { track_id, slot } => {
                self.mutate_target_state(next_rev, |s| {
                    s.with_removed_macro_binding(&track_id, slot)
                })?;
            }
            ProjectCommand::UpsertAudioClip { track_id, clip } => {
                self.mutate_target_state(next_rev, |s| {
                    s.with_upserted_audio_clip(&track_id, clip)
                })?;
            }
            ProjectCommand::RemoveAudioClip { track_id, clip_id } => {
                self.mutate_target_state(next_rev, |s| {
                    s.with_removed_audio_clip(&track_id, &clip_id)
                })?;
            }
            ProjectCommand::ImportMedia(job) => {
                return self.apply_import_media_sync(job);
            }
            ProjectCommand::ExportMedia(job) => {
                job.validate()?;
                return Err(ProtocolError::InvalidCommand(
                    "ExportMedia must be dispatched through SessionBackend".to_owned(),
                ));
            }
            ProjectCommand::CancelJob { job_id } => {
                if job_id.as_u64() == 0 {
                    return Err(ProtocolError::Format(FormatError::InvalidJobSpec(
                        "cancel job_id must be >= 1",
                    )));
                }
                return Ok(self.snapshot());
            }
            ProjectCommand::BeginPreview { summary } => {
                if let Some(ref mut existing) = self.preview {
                    let trimmed = summary.trim();
                    existing.summary = if trimmed.is_empty() {
                        Arc::from("Studio Crew Preview")
                    } else {
                        Arc::from(trimmed)
                    };
                    existing.preview_revision = next_rev;
                } else {
                    self.preview = Some(PreviewBranch::new(
                        self.revision_id,
                        next_rev,
                        summary,
                        self.base_state.clone(),
                    ));
                }
                self.active_ab_slot = AbSlot::PreviewB;
            }
            ProjectCommand::SetAbSlot(slot) => {
                self.active_ab_slot = slot;
            }
            ProjectCommand::ToggleAbSlot => {
                self.active_ab_slot = self.active_ab_slot.toggle();
            }
            ProjectCommand::AcceptPreview => {
                if let Some(ref branch) = self.preview
                    && let Some(ref project_dir) = self.project_path
                {
                    save_isor_folder(project_dir, &branch.state)?;
                    clean_preview_staging_dir(project_dir)?;
                } else if let Some(ref project_dir) = self.project_path {
                    clean_preview_staging_dir(project_dir)?;
                }
                if let Some(branch) = self.preview.take() {
                    let previous = std::mem::replace(&mut self.base_state, branch.state);
                    self.push_undo_entry(previous);
                    self.redo_stack.clear();
                }
                self.active_ab_slot = AbSlot::OriginalA;
            }
            ProjectCommand::RevertPreview => {
                if let Some(ref project_dir) = self.project_path {
                    clean_preview_staging_dir(project_dir)?;
                }
                self.preview = None;
                self.active_ab_slot = AbSlot::OriginalA;
            }
            ProjectCommand::Undo => {
                if self.preview.is_some() {
                    return Err(ProtocolError::InvalidCommand(
                        "cannot Undo while a preview branch is pending; AcceptPreview or RevertPreview first"
                            .to_owned(),
                    ));
                }
                if let Some(prev) = self.undo_stack.pop_back() {
                    let current = std::mem::replace(&mut self.base_state, prev);
                    self.redo_stack.push(current);
                }
            }
            ProjectCommand::Redo => {
                if self.preview.is_some() {
                    return Err(ProtocolError::InvalidCommand(
                        "cannot Redo while a preview branch is pending; AcceptPreview or RevertPreview first"
                            .to_owned(),
                    ));
                }
                if let Some(next) = self.redo_stack.pop() {
                    let current = std::mem::replace(&mut self.base_state, next);
                    self.push_undo_entry(current);
                }
            }
            ProjectCommand::OpenProject { path } => {
                let sample_rate = self.base_state.tempo_map().sample_rate();
                let loaded = load_isor_folder(&path, sample_rate)?;
                return Ok(self.install_opened_project(path, loaded));
            }
            ProjectCommand::SaveProject { path } => {
                save_isor_folder(&path, &self.base_state)?;
                return Ok(self.mark_project_saved(path));
            }
            ProjectCommand::SetAcpHarness(harness) => {
                self.selected_harness = harness;
                return Ok(self.snapshot());
            }
            ProjectCommand::SelectQuickChoice(reply) => {
                reply.validate()?;
                return Ok(self.snapshot());
            }
            ProjectCommand::CancelCrewTurn { .. } => {
                return Ok(self.snapshot());
            }
            ProjectCommand::AddSampleFolder { path } => {
                if path.as_os_str().is_empty() || path.to_str().is_some_and(|s| s.trim().is_empty())
                {
                    return Err(ProtocolError::Format(FormatError::EmptyField {
                        field: "sample_folder.path",
                    }));
                }
                return Ok(self.snapshot());
            }
            ProjectCommand::RemoveSampleFolder { folder_id } => {
                if folder_id.trim().is_empty() {
                    return Err(ProtocolError::Format(FormatError::EmptyField {
                        field: "sample_folder.folder_id",
                    }));
                }
                return Ok(self.snapshot());
            }
            ProjectCommand::RescanSampleCatalog { job_id } => {
                if let Some(id) = job_id
                    && id.as_u64() == 0
                {
                    return Err(ProtocolError::Format(FormatError::InvalidJobSpec(
                        "rescan job_id must be >= 1",
                    )));
                }
                return Ok(self.snapshot());
            }
            ProjectCommand::QuerySampleCatalog(query) => {
                query.validate()?;
                return Ok(self.snapshot());
            }
            ProjectCommand::AuditionSample {
                sample_id,
                path,
                gain_db,
            } => {
                let _ = SampleAuditionState::playing(sample_id, path, None, gain_db)?;
                return Ok(self.snapshot());
            }
            ProjectCommand::StopSampleAudition => {
                return Ok(self.snapshot());
            }
            ProjectCommand::SetDrumPadSample {
                track_id,
                pad_index,
                sample_path,
                sample_name,
                sample_sha256,
            } => {
                self.mutate_target_state(next_rev, |s| {
                    s.with_drum_pad_sample(
                        &track_id,
                        pad_index,
                        &sample_path,
                        sample_name.as_deref(),
                        sample_sha256.as_deref(),
                    )
                })?;
            }
            ProjectCommand::ClearDrumPadSample {
                track_id,
                pad_index,
            } => {
                self.mutate_target_state(next_rev, |s| {
                    s.with_cleared_drum_pad_sample(&track_id, pad_index)
                })?;
            }
        }

        self.revision_id = next_rev;
        Ok(self.snapshot())
    }

    fn apply_import_media_sync(
        &mut self,
        job: ImportJob,
    ) -> Result<SessionViewSnapshot, ProtocolError> {
        job.validate()?;
        let media_kind = job.media_kind()?;
        self.active_state()
            .validate_import_target_track(job.target_track_id.as_ref(), media_kind)?;
        let stem_label = job
            .source_path
            .file_stem()
            .and_then(|s| s.to_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Imported Media")
            .to_owned();

        if media_kind.is_audio() {
            let sample_rate = self.active_state().tempo_map().sample_rate();
            let payload = import_audio_file(
                &job.source_path,
                sample_rate,
                None,
                Some(job.job_id),
                |_, _| {},
            )?;
            let clip_id = self
                .active_state()
                .next_unique_clip_id(job.target_track_id.as_ref(), "clip_audio");
            let clip = AudioClipSnapshot::new(
                clip_id,
                stem_label.as_str(),
                payload.asset_id,
                job.place_at_tick,
                payload.buffer.frame_len(),
                0,
                payload.buffer.sample_rate,
                0.0,
                0,
                0,
            )?
            .with_audio_buffer(payload.buffer)
            .with_waveform(payload.waveform);
            self.commit_imported_audio_clip(job.target_track_id.as_ref(), &stem_label, clip)
        } else {
            let bytes = std::fs::read(&job.source_path).map_err(|source| SessionError::Io {
                path: job.source_path.clone(),
                source,
            })?;
            let clip_id = self
                .active_state()
                .next_unique_clip_id(job.target_track_id.as_ref(), "clip_midi");
            let time_sig = self.active_state().time_signature();
            let ppq = self.active_state().ppq();
            let (clip, _) = import_smf_bytes_to_clip(
                &bytes,
                &job.source_path,
                clip_id,
                &stem_label,
                job.place_at_tick,
                time_sig,
                ppq,
            )?;
            self.commit_imported_midi_clip(job.target_track_id.as_ref(), &stem_label, clip)
        }
    }
}
