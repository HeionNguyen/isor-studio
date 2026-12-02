use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use isor_core::{
    BarBeat, CoreError, DEFAULT_BPM, DEFAULT_PPQ, DEFAULT_SAMPLE_RATE, MAX_BPM, MAX_PPQ, MIN_BPM,
    Scale, SectionId, TempoMap, Tick, TimeSignature, TrackId,
};
use isor_protocol::{
    ChordEvent, ChordTrackTomlDto, FormatError, ISOR_SCHEMA_VERSION, KeySignatureTomlDto,
    MAX_GAIN_DB, MAX_HPF_HZ, MIN_GAIN_DB, MIN_HPF_HZ, MasterBusSnapshot, MasterBusTomlDto,
    MixerStripTomlDto, MixerTomlDto, ProtocolError, SectionTomlDto, SessionTomlDto,
    SessionViewSnapshot, SidechainRoute, SidechainSourceTomlDto, SongSection, TrackKind,
    TrackSnapshot, TrackTomlDto, round_bpm, round_db_f32,
};
use serde::{Deserialize, Serialize};

use crate::error::SessionError;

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
#[derive(Clone, Debug, PartialEq, Deserialize)]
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

fn validate_and_sort_sections(mut sections: Vec<SongSection>) -> Result<Vec<SongSection>, FormatError> {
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
        if chord.position.beat > time_signature.numerator()
            || chord.position.tick >= ticks_per_beat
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

fn validate_tracks(tracks: &[Arc<TrackState>]) -> Result<(), SessionError> {
    let mut seen_ids = BTreeSet::new();
    for trk in tracks {
        trk.validate()?;
        if !seen_ids.insert(trk.id.clone()) {
            return Err(SessionError::Format(FormatError::DuplicateId {
                kind: "TrackId",
                id: trk.id.to_string(),
            }));
        }
    }
    for trk in tracks {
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
    }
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
        tracks: Vec<Arc<TrackState>>,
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
        let validated_ts = TimeSignature::new(time_signature.numerator(), time_signature.denominator())?;
        if ppq == 0 || ppq > MAX_PPQ || !ppq.is_multiple_of(8) {
            return Err(SessionError::Core(CoreError::InvalidPpq(ppq)));
        }
        let tempo_map = Arc::new(TempoMap::new(rounded_bpm, validated_ts, ppq, sample_rate)?);
        let validated_master = MasterBusSnapshot::new(master.gain_db, master.limiter_ceiling_dbtp)?;
        let sorted_sections = validate_and_sort_sections(sections)?;
        let sorted_chords = validate_and_sort_chords(chords, validated_ts, ppq)?;
        validate_tracks(&tracks)?;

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
            let (gain_db, pan, mute, solo, hpf_hz, sidechain) = match strip {
                Some(s) => (
                    round_db_f32(s.gain_db),
                    round_db_f32(s.pan),
                    s.mute,
                    s.solo,
                    s.hpf_hz.map(round_db_f32),
                    s.sidechain_source.as_ref().map(SidechainSourceTomlDto::to_route),
                ),
                None => (0.0, 0.0, false, false, None, None),
            };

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
                register_hint: trk_dto.register_hint.map(Arc::from),
                score_file: trk_dto.score_file.map(Arc::from),
                rack_file: trk_dto.rack_file.map(Arc::from),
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
            track_dtos.push(TrackTomlDto::new(
                trk.id.clone(),
                trk.name.to_string(),
                trk.kind,
                trk.register_hint.as_ref().map(ToString::to_string),
                trk.score_file.as_ref().map(ToString::to_string),
                trk.rack_file.as_ref().map(ToString::to_string),
            )?);

            let sidechain_source = match trk.sidechain {
                Some(ref sc) => Some(SidechainSourceTomlDto::from_route(sc)?),
                None => None,
            };
            strip_dtos.push(MixerStripTomlDto::new(
                trk.id.clone(),
                round_db_f32(trk.gain_db),
                round_db_f32(trk.pan),
                trk.mute,
                trk.solo,
                trk.hpf_hz.map(round_db_f32),
                sidechain_source,
            )?);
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
        let next_tempo = TempoMap::new(
            self.bpm,
            validated_ts,
            self.ppq,
            self.tempo_map.sample_rate(),
        )?;
        let mut next = self.clone();
        next.time_signature = validated_ts;
        next.tempo_map = Arc::new(next_tempo);
        Ok(next)
    }

    #[must_use]
    pub fn with_scale(&self, scale: Scale) -> Self {
        let mut next = self.clone();
        next.scale = scale;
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

        let mut list: Vec<Arc<TrackState>> = Vec::with_capacity(self.tracks.len());
        for (i, existing) in self.tracks.iter().enumerate() {
            if i == idx {
                list.push(Arc::new(updated.clone()));
            } else {
                list.push(Arc::clone(existing));
            }
        }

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
            if trk
                .sidechain
                .as_ref()
                .is_some_and(|sc| sc.source_track_id == *track_id)
            {
                let mut cleaned = (**trk).clone();
                cleaned.sidechain = None;
                list.push(Arc::new(cleaned));
            } else {
                list.push(Arc::clone(trk));
            }
        }

        let mut next = self.clone();
        next.tracks = Arc::from(list);
        Ok(next)
    }

    pub fn with_track_mute(
        &self,
        track_id: &TrackId,
        mute: bool,
    ) -> Result<Self, ProtocolError> {
        self.map_single_track(track_id, |trk| {
            trk.mute = mute;
            Ok(())
        })
    }

    pub fn with_track_solo(
        &self,
        track_id: &TrackId,
        solo: bool,
    ) -> Result<Self, ProtocolError> {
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
                let route = SidechainRoute::new(
                    sc.source_track_id.clone(),
                    sc.amount_db,
                    sc.release_ms,
                )?;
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

        self.map_single_track(track_id, |trk| {
            trk.sidechain = normalized;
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
        if let Some(slot) = list
            .iter_mut()
            .find(|c| c.position == normalized.position)
        {
            *slot = normalized;
        } else {
            list.push(normalized);
            list.sort_by_key(|c| c.position);
        }

        let mut next = self.clone();
        next.chords = Arc::from(list);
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
        Ok(next)
    }
}
