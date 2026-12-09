use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use isor_core::AssetId;
use isor_protocol::{
    ASSETS_DIR, ASSETS_MANIFEST_FILE, AssetManifestTomlDto, AudioAssetTomlDto, AudioClipSnapshot,
    CACHE_DIR, CrewRole, DecodedAudioBuffer, MIXER_TOML_FILE, MixerTomlDto, ProtocolError,
    RACKS_DIR, RackTomlDto, SCORES_DIR, SESSION_TOML_FILE, SessionTomlDto, TrackKind,
    WaveformMipmap, validate_relative_isor_path, validate_role_isor_write_path,
    validate_sha256_asset_id,
};
use isor_score::{ScoreCompileContext, compile_score, format_score_arcs};

use crate::error::SessionError;
use crate::media::{DecodedAssetPayload, encode_decoded_buffer_wav_f32, load_stored_audio_asset};
use crate::state::{SessionState, TrackState};

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(1);

const MAX_TEMP_ATTEMPTS: u32 = 64;

fn ensure_non_empty_dir_path(project_dir: &Path) -> Result<(), SessionError> {
    if project_dir.as_os_str().is_empty() {
        return Err(SessionError::Protocol(ProtocolError::InvalidCommand(
            "project folder path must not be empty".to_owned(),
        )));
    }
    Ok(())
}

/// Ensures `<name>.isor/` and its canonical subdirectories (`scores/`, `racks/`, `assets/`, `.isor-cache/`) exist.
pub fn ensure_isor_layout(project_dir: &Path) -> Result<(), SessionError> {
    ensure_non_empty_dir_path(project_dir)?;
    fs::create_dir_all(project_dir).map_err(|source| SessionError::Io {
        path: project_dir.to_path_buf(),
        source,
    })?;
    for subdir in [SCORES_DIR, RACKS_DIR, ASSETS_DIR, CACHE_DIR] {
        let dir_path = project_dir.join(subdir);
        fs::create_dir_all(&dir_path).map_err(|source| SessionError::Io {
            path: dir_path,
            source,
        })?;
    }
    Ok(())
}

fn open_unique_temp_file(
    parent_dir: &Path,
    base_name: &str,
) -> Result<(PathBuf, File), SessionError> {
    let pid = std::process::id();
    for _ in 0..MAX_TEMP_ATTEMPTS {
        let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate_name = format!(".{base_name}.tmp.{pid}.{seq}");
        let temp_path = parent_dir.join(candidate_name);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
        {
            Ok(file) => return Ok((temp_path, file)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(source) => {
                return Err(SessionError::Io {
                    path: temp_path,
                    source,
                });
            }
        }
    }
    Err(SessionError::Io {
        path: parent_dir.join(format!(".{base_name}.tmp")),
        source: std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "exhausted temporary filename attempts for atomic write",
        ),
    })
}

/// Atomically writes `contents` to `target_path` via a same-directory temporary file,
/// `File::sync_all()`, and POSIX `fs::rename`, cleaning up the temp file on failure.
pub fn atomic_write_file(target_path: &Path, contents: &[u8]) -> Result<(), SessionError> {
    let parent_dir = match target_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    fs::create_dir_all(parent_dir).map_err(|source| SessionError::Io {
        path: parent_dir.to_path_buf(),
        source,
    })?;

    let base_name = target_path
        .file_name()
        .and_then(|os| os.to_str())
        .unwrap_or("isor_atomic");

    let (temp_path, mut file) = open_unique_temp_file(parent_dir, base_name)?;

    let write_and_sync = (|| -> Result<(), std::io::Error> {
        file.write_all(contents)?;
        file.sync_all()?;
        Ok(())
    })();

    drop(file);

    if let Err(source) = write_and_sync {
        let _ = fs::remove_file(&temp_path);
        return Err(SessionError::Io {
            path: target_path.to_path_buf(),
            source,
        });
    }

    if let Err(source) = fs::rename(&temp_path, target_path) {
        let _ = fs::remove_file(&temp_path);
        return Err(SessionError::Io {
            path: target_path.to_path_buf(),
            source,
        });
    }

    if let Ok(dir_handle) = File::open(parent_dir) {
        let _ = dir_handle.sync_all();
    }

    Ok(())
}

/// Atomically persists `state` into `<name>.isor/session.toml`, `<name>.isor/mixer.toml`,
/// `<name>.isor/scores/*.score`, and `<name>.isor/racks/*.rack.toml` with canonical float rounding,
/// sorted collections, and standard bundle subdirectories.
pub fn save_isor_folder(project_dir: &Path, state: &SessionState) -> Result<(), SessionError> {
    ensure_non_empty_dir_path(project_dir)?;

    let (session_dto, mixer_dto) = state.to_toml_dtos()?;
    let session_path = project_dir.join(SESSION_TOML_FILE);
    let mixer_path = project_dir.join(MIXER_TOML_FILE);

    let session_toml =
        toml::to_string_pretty(&session_dto).map_err(|source| SessionError::TomlSerialize {
            path: session_path.clone(),
            source,
        })?;
    let mixer_toml =
        toml::to_string_pretty(&mixer_dto).map_err(|source| SessionError::TomlSerialize {
            path: mixer_path.clone(),
            source,
        })?;

    let mut validated_scores: Vec<(PathBuf, Option<String>)> = Vec::new();
    let mut validated_racks: Vec<(PathBuf, Option<String>)> = Vec::new();
    let mut validated_assets: BTreeMap<AssetId, (PathBuf, Option<Vec<u8>>, AudioAssetTomlDto)> =
        BTreeMap::new();

    for trk in state.tracks().iter() {
        if trk.kind == TrackKind::Audio {
            for clip in trk.audio_clips.iter() {
                if validated_assets.contains_key(&clip.asset_id) {
                    continue;
                }
                let sha256_hex = validate_sha256_asset_id(&clip.asset_id)?.to_owned();
                let rel_path = format!("{ASSETS_DIR}/{}.wav", clip.asset_id);
                validate_relative_isor_path(&rel_path, "assets.relative_path")?;
                let full_asset_path = project_dir.join(&rel_path);

                let (wav_bytes, sr, ch, frames) = match clip.audio_buffer {
                    Some(ref buf) => (
                        Some(encode_decoded_buffer_wav_f32(buf)?),
                        buf.sample_rate,
                        buf.channels,
                        buf.frame_len(),
                    ),
                    None => (None, clip.sample_rate, 2_u8, clip.duration_frames),
                };

                let entry = AudioAssetTomlDto::new(
                    clip.asset_id.clone(),
                    sha256_hex,
                    clip.name.as_ref(),
                    rel_path,
                    sr,
                    ch,
                    frames,
                    None,
                )?;
                validated_assets.insert(clip.asset_id.clone(), (full_asset_path, wav_bytes, entry));
            }
        }

        if trk.kind == TrackKind::Midi
            && let Some(ref rel_path) = trk.score_file
        {
            validate_relative_isor_path(rel_path, "track.score_file")?;
            let full_score_path = project_dir.join(rel_path.as_ref());
            if trk.clips.is_empty() {
                validated_scores.push((full_score_path, None));
            } else {
                let rendered = format_score_arcs(&trk.clips, state.time_signature());
                validated_scores.push((full_score_path, Some(rendered)));
            }
        }

        match trk.rack {
            Some(ref spec) => {
                let rel_path: Cow<'_, str> = match trk.rack_file {
                    Some(ref rf) => Cow::Borrowed(rf.as_ref()),
                    None => Cow::Owned(format!("{RACKS_DIR}/{}.rack.toml", trk.id)),
                };
                validate_relative_isor_path(&rel_path, "track.rack_file")?;
                let full_rack_path = project_dir.join(rel_path.as_ref());
                let rack_dto = RackTomlDto::from_core_rack_spec(trk.id.clone(), spec)?;
                let rendered = toml::to_string_pretty(&rack_dto).map_err(|source| {
                    SessionError::TomlSerialize {
                        path: full_rack_path.clone(),
                        source,
                    }
                })?;
                validated_racks.push((full_rack_path, Some(rendered)));
            }
            None => {
                if let Some(ref rel_path) = trk.rack_file {
                    validate_relative_isor_path(rel_path, "track.rack_file")?;
                    validated_racks.push((project_dir.join(rel_path.as_ref()), None));
                } else {
                    let default_rack_path =
                        project_dir.join(format!("{RACKS_DIR}/{}.rack.toml", trk.id));
                    validated_racks.push((default_rack_path, None));
                }
            }
        }
    }

    let manifest_payload: Option<(PathBuf, String)> = if validated_assets.is_empty() {
        None
    } else {
        let entries: Vec<AudioAssetTomlDto> = validated_assets
            .values()
            .map(|(_, _, dto)| dto.clone())
            .collect();
        let mut manifest = AssetManifestTomlDto::new(entries)?;
        manifest.validate_and_normalize()?;
        let manifest_path = project_dir.join(ASSETS_DIR).join(ASSETS_MANIFEST_FILE);
        let manifest_toml =
            toml::to_string_pretty(&manifest).map_err(|source| SessionError::TomlSerialize {
                path: manifest_path.clone(),
                source,
            })?;
        Some((manifest_path, manifest_toml))
    };

    ensure_isor_layout(project_dir)?;
    for (_, (asset_path, maybe_wav, _)) in validated_assets {
        if let Some(wav_bytes) = maybe_wav {
            atomic_write_file(&asset_path, &wav_bytes)?;
        }
    }
    if let Some((manifest_path, manifest_toml)) = manifest_payload {
        atomic_write_file(&manifest_path, manifest_toml.as_bytes())?;
    }
    for (score_path, maybe_contents) in validated_scores {
        match maybe_contents {
            Some(contents) => {
                atomic_write_file(&score_path, contents.as_bytes())?;
            }
            None => {
                if score_path.exists() {
                    fs::remove_file(&score_path).map_err(|source| SessionError::Io {
                        path: score_path,
                        source,
                    })?;
                }
            }
        }
    }
    for (rack_path, maybe_contents) in validated_racks {
        match maybe_contents {
            Some(contents) => {
                atomic_write_file(&rack_path, contents.as_bytes())?;
            }
            None => {
                if rack_path.exists() {
                    fs::remove_file(&rack_path).map_err(|source| SessionError::Io {
                        path: rack_path,
                        source,
                    })?;
                }
            }
        }
    }
    atomic_write_file(&session_path, session_toml.as_bytes())?;
    atomic_write_file(&mixer_path, mixer_toml.as_bytes())?;
    Ok(())
}

/// Loads and validates a [`SessionState`] from `<name>.isor/session.toml`, `<name>.isor/mixer.toml`,
/// and any existing `<name>.isor/scores/*.score` and `<name>.isor/racks/*.rack.toml` files.
pub fn load_isor_folder(
    project_dir: &Path,
    sample_rate: u32,
) -> Result<SessionState, SessionError> {
    ensure_non_empty_dir_path(project_dir)?;

    let session_path = project_dir.join(SESSION_TOML_FILE);
    let mixer_path = project_dir.join(MIXER_TOML_FILE);

    let session_raw = fs::read_to_string(&session_path).map_err(|source| SessionError::Io {
        path: session_path.clone(),
        source,
    })?;
    let mixer_raw = fs::read_to_string(&mixer_path).map_err(|source| SessionError::Io {
        path: mixer_path.clone(),
        source,
    })?;

    let session_dto: SessionTomlDto =
        toml::from_str(&session_raw).map_err(|source| SessionError::TomlDeserialize {
            path: session_path,
            source,
        })?;
    let mixer_dto: MixerTomlDto =
        toml::from_str(&mixer_raw).map_err(|source| SessionError::TomlDeserialize {
            path: mixer_path,
            source,
        })?;

    let base_state = SessionState::from_toml_dtos(session_dto, mixer_dto, sample_rate)?;
    let mut updated_tracks: Vec<Arc<TrackState>> = base_state.tracks().to_vec();
    let mut any_child_loaded = false;

    let manifest_path = project_dir.join(ASSETS_DIR).join(ASSETS_MANIFEST_FILE);
    let manifest_entries: BTreeMap<AssetId, AudioAssetTomlDto> =
        match fs::read_to_string(&manifest_path) {
            Ok(raw_manifest) => {
                let mut dto: AssetManifestTomlDto =
                    toml::from_str(&raw_manifest).map_err(|source| {
                        SessionError::TomlDeserialize {
                            path: manifest_path.clone(),
                            source,
                        }
                    })?;
                dto.validate_and_normalize()?;
                dto.assets
                    .into_iter()
                    .map(|entry| (entry.asset_id.clone(), entry))
                    .collect()
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(source) => {
                return Err(SessionError::Io {
                    path: manifest_path,
                    source,
                });
            }
        };
    let mut asset_cache: BTreeMap<AssetId, (Arc<DecodedAudioBuffer>, Arc<WaveformMipmap>)> =
        BTreeMap::new();

    for slot in &mut updated_tracks {
        let mut next_trk: Option<TrackState> = None;

        if slot.kind == TrackKind::Audio && !slot.audio_clips.is_empty() {
            let mut hydrated_clips: Vec<Arc<AudioClipSnapshot>> =
                Vec::with_capacity(slot.audio_clips.len());
            let mut hydrated_any = false;
            for clip_arc in slot.audio_clips.iter() {
                if let Some((cached_buf, cached_wf)) = asset_cache.get(&clip_arc.asset_id) {
                    let updated = (**clip_arc)
                        .clone()
                        .with_audio_buffer(Arc::clone(cached_buf))
                        .with_waveform(Arc::clone(cached_wf));
                    hydrated_clips.push(Arc::new(updated));
                    hydrated_any = true;
                    continue;
                }

                let manifest_entry = manifest_entries.get(&clip_arc.asset_id);
                let rel_path: Cow<'_, str> = match manifest_entry {
                    Some(entry) => {
                        validate_relative_isor_path(&entry.relative_path, "assets.relative_path")?;
                        Cow::Borrowed(entry.relative_path.as_str())
                    }
                    None => Cow::Owned(format!("{ASSETS_DIR}/{}.wav", clip_arc.asset_id)),
                };
                let full_asset_path = project_dir.join(rel_path.as_ref());
                if full_asset_path.exists() {
                    let (buf, wf) = load_stored_audio_asset(&clip_arc.asset_id, &full_asset_path)?;
                    asset_cache.insert(
                        clip_arc.asset_id.clone(),
                        (Arc::clone(&buf), Arc::clone(&wf)),
                    );
                    let updated = (**clip_arc)
                        .clone()
                        .with_audio_buffer(buf)
                        .with_waveform(wf);
                    hydrated_clips.push(Arc::new(updated));
                    hydrated_any = true;
                } else if manifest_entry.is_some() {
                    return Err(SessionError::MissingAudioAsset {
                        asset_id: clip_arc.asset_id.clone(),
                        path: full_asset_path,
                    });
                } else {
                    hydrated_clips.push(Arc::clone(clip_arc));
                }
            }
            if hydrated_any {
                let trk = next_trk.get_or_insert_with(|| (**slot).clone());
                trk.audio_clips = Arc::from(hydrated_clips);
            }
        }

        if slot.kind == TrackKind::Midi
            && let Some(ref rel_path) = slot.score_file
        {
            validate_relative_isor_path(rel_path, "track.score_file")?;
            let score_path = project_dir.join(rel_path.as_ref());
            match fs::read_to_string(&score_path) {
                Ok(raw_score) => {
                    let ctx = ScoreCompileContext {
                        bpm: base_state.bpm(),
                        time_signature: base_state.time_signature(),
                        ppq: base_state.ppq(),
                        scale: base_state.scale(),
                        chords: base_state.chords(),
                        is_percussion: slot.is_percussion(),
                    };
                    let compiled = compile_score(&raw_score, &ctx);
                    if compiled.has_errors() {
                        return Err(SessionError::Protocol(ProtocolError::ScoreCompilation {
                            diagnostics: Arc::from(compiled.diagnostics),
                        }));
                    }

                    let trk = next_trk.get_or_insert_with(|| (**slot).clone());
                    trk.clips =
                        Arc::from(compiled.clips.into_iter().map(Arc::new).collect::<Vec<_>>());
                    trk.score_diagnostics = Arc::from(compiled.diagnostics);
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(source) => {
                    return Err(SessionError::Io {
                        path: score_path,
                        source,
                    });
                }
            }
        }

        if let Some(ref rel_path) = slot.rack_file {
            validate_relative_isor_path(rel_path, "track.rack_file")?;
            let rack_path = project_dir.join(rel_path.as_ref());
            match fs::read_to_string(&rack_path) {
                Ok(raw_rack) => {
                    let rack_dto: RackTomlDto = toml::from_str(&raw_rack).map_err(|source| {
                        SessionError::TomlDeserialize {
                            path: rack_path.clone(),
                            source,
                        }
                    })?;
                    if rack_dto.track_id != slot.id {
                        return Err(SessionError::MismatchedRackTrackId {
                            path: rack_path,
                            expected_track_id: slot.id.clone(),
                            found_track_id: rack_dto.track_id,
                        });
                    }
                    let spec = rack_dto.to_core_rack_spec()?;
                    let trk = next_trk.get_or_insert_with(|| (**slot).clone());
                    trk.rack = Some(Arc::new(spec));
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(source) => {
                    return Err(SessionError::Io {
                        path: rack_path,
                        source,
                    });
                }
            }
        }

        if let Some(trk) = next_trk {
            *slot = Arc::new(trk);
            any_child_loaded = true;
        }
    }

    if any_child_loaded {
        SessionState::build_validated(
            Arc::clone(base_state.title()),
            base_state.bpm(),
            base_state.time_signature(),
            base_state.ppq(),
            sample_rate,
            base_state.scale(),
            base_state.master(),
            base_state.sections().to_vec(),
            base_state.chords().to_vec(),
            updated_tracks,
        )
    } else {
        Ok(base_state)
    }
}

/// Atomically persists a single content-addressed audio asset into `<project>.isor/assets/`
/// and updates `<project>.isor/assets/manifest.toml` (deduplicating identical `AssetId`s).
pub fn persist_audio_asset_to_project(
    project_dir: &Path,
    payload: &DecodedAssetPayload,
) -> Result<(), SessionError> {
    ensure_isor_layout(project_dir)?;
    let rel_path = format!("{ASSETS_DIR}/{}.wav", payload.asset_id);
    validate_relative_isor_path(&rel_path, "assets.relative_path")?;
    let asset_path = project_dir.join(&rel_path);
    if !asset_path.exists() {
        atomic_write_file(&asset_path, &payload.canonical_wav_bytes)?;
    }

    let manifest_path = project_dir.join(ASSETS_DIR).join(ASSETS_MANIFEST_FILE);
    let mut entries_by_id: BTreeMap<AssetId, AudioAssetTomlDto> =
        match fs::read_to_string(&manifest_path) {
            Ok(raw) => {
                let dto: AssetManifestTomlDto =
                    toml::from_str(&raw).map_err(|source| SessionError::TomlDeserialize {
                        path: manifest_path.clone(),
                        source,
                    })?;
                dto.assets
                    .into_iter()
                    .map(|e| (e.asset_id.clone(), e))
                    .collect()
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(source) => {
                return Err(SessionError::Io {
                    path: manifest_path,
                    source,
                });
            }
        };

    let next_entry = AudioAssetTomlDto::new(
        payload.asset_id.clone(),
        payload.sha256_hex.clone(),
        payload.original_name.as_ref(),
        rel_path,
        payload.buffer.sample_rate,
        payload.buffer.channels,
        payload.buffer.frame_len(),
        payload.estimated_bpm,
    )?;
    entries_by_id.insert(payload.asset_id.clone(), next_entry);

    let mut manifest = AssetManifestTomlDto::new(entries_by_id.into_values().collect())?;
    manifest.validate_and_normalize()?;
    let rendered =
        toml::to_string_pretty(&manifest).map_err(|source| SessionError::TomlSerialize {
            path: manifest_path.clone(),
            source,
        })?;
    atomic_write_file(&manifest_path, rendered.as_bytes())?;
    Ok(())
}

/// Subdirectory inside `.isor-cache/` where role-scoped `PreviewB` drafts are staged before `AcceptPreview`.
pub const PREVIEW_CACHE_SUBDIR: &str = "preview";

/// Returns `<project_dir>/.isor-cache/preview`.
#[must_use]
pub fn preview_staging_dir(project_dir: &Path) -> PathBuf {
    project_dir.join(CACHE_DIR).join(PREVIEW_CACHE_SUBDIR)
}

/// Atomically stages raw bytes to `<project_dir>/.isor-cache/preview/<rel_path>` after enforcing
/// disjoint Studio Crew `.isor/` file ownership via [`validate_role_isor_write_path`].
pub fn stage_role_preview_file(
    project_dir: &Path,
    role: CrewRole,
    rel_path: &str,
    contents: &[u8],
) -> Result<PathBuf, SessionError> {
    ensure_non_empty_dir_path(project_dir)?;
    validate_role_isor_write_path(role, rel_path)?;
    let target_path = preview_staging_dir(project_dir).join(rel_path);
    atomic_write_file(&target_path, contents)?;
    Ok(target_path)
}

/// Removes `<project_dir>/.isor-cache/preview/<rel_path>` if present after validating role write ownership.
pub fn remove_role_preview_file(
    project_dir: &Path,
    role: CrewRole,
    rel_path: &str,
) -> Result<(), SessionError> {
    ensure_non_empty_dir_path(project_dir)?;
    validate_role_isor_write_path(role, rel_path)?;
    let target_path = preview_staging_dir(project_dir).join(rel_path);
    match fs::remove_file(&target_path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(SessionError::Io {
            path: target_path,
            source,
        }),
    }
}

/// Serializes the owned `.isor/` artifact (`session.toml`, `scores/<stem>.score`,
/// `racks/<stem>.rack.toml`, or `mixer.toml`) from `state` and stages it atomically inside
/// `<project_dir>/.isor-cache/preview/<rel_path>` without mutating live project root files.
pub fn stage_role_preview_state(
    project_dir: &Path,
    role: CrewRole,
    rel_path: &str,
    state: &SessionState,
) -> Result<PathBuf, SessionError> {
    ensure_non_empty_dir_path(project_dir)?;
    validate_role_isor_write_path(role, rel_path)?;

    match role {
        CrewRole::Producer => {
            let (session_dto, _) = state.to_toml_dtos()?;
            let target_path = preview_staging_dir(project_dir).join(rel_path);
            let rendered = toml::to_string_pretty(&session_dto).map_err(|source| {
                SessionError::TomlSerialize {
                    path: target_path,
                    source,
                }
            })?;
            stage_role_preview_file(project_dir, role, rel_path, rendered.as_bytes())
        }
        CrewRole::Mixer => {
            let (_, mixer_dto) = state.to_toml_dtos()?;
            let target_path = preview_staging_dir(project_dir).join(rel_path);
            let rendered = toml::to_string_pretty(&mixer_dto).map_err(|source| {
                SessionError::TomlSerialize {
                    path: target_path,
                    source,
                }
            })?;
            stage_role_preview_file(project_dir, role, rel_path, rendered.as_bytes())
        }
        CrewRole::Composer => {
            let matching_track = state.tracks().iter().find(|trk| {
                trk.score_file.as_deref() == Some(rel_path)
                    || format!("{SCORES_DIR}/{}.score", trk.id) == rel_path
            });
            let rendered = match matching_track {
                Some(trk) => format_score_arcs(&trk.clips, state.time_signature()),
                None => format_score_arcs(&[], state.time_signature()),
            };
            stage_role_preview_file(project_dir, role, rel_path, rendered.as_bytes())
        }
        CrewRole::Sound => {
            let matching_track = state
                .tracks()
                .iter()
                .find(|trk| {
                    trk.rack_file.as_deref() == Some(rel_path)
                        || format!("{RACKS_DIR}/{}.rack.toml", trk.id) == rel_path
                })
                .ok_or_else(|| {
                    SessionError::Protocol(ProtocolError::NotFound {
                        kind: "TrackRackPath",
                        id: rel_path.to_owned(),
                    })
                })?;
            let target_path = preview_staging_dir(project_dir).join(rel_path);
            let rack_spec = matching_track.resolved_rack();
            let rack_dto = RackTomlDto::from_core_rack_spec(matching_track.id.clone(), &rack_spec)?;
            let rendered = toml::to_string_pretty(&rack_dto).map_err(|source| {
                SessionError::TomlSerialize {
                    path: target_path,
                    source,
                }
            })?;
            stage_role_preview_file(project_dir, role, rel_path, rendered.as_bytes())
        }
    }
}

/// Removes `<project_dir>/.isor-cache/preview/` recursively when `AcceptPreview` or `RevertPreview` settles.
pub fn clean_preview_staging_dir(project_dir: &Path) -> Result<(), SessionError> {
    ensure_non_empty_dir_path(project_dir)?;
    let dir = preview_staging_dir(project_dir);
    match fs::remove_dir_all(&dir) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(SessionError::Io { path: dir, source }),
    }
}
