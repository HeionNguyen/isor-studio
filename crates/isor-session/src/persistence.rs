use std::borrow::Cow;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use isor_protocol::{
    ASSETS_DIR, CACHE_DIR, MIXER_TOML_FILE, MixerTomlDto, ProtocolError, RACKS_DIR, RackTomlDto,
    SCORES_DIR, SESSION_TOML_FILE, SessionTomlDto, TrackKind, validate_relative_isor_path,
};
use isor_score::{ScoreCompileContext, compile_score, format_score_arcs};

use crate::error::SessionError;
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

fn open_unique_temp_file(parent_dir: &Path, base_name: &str) -> Result<(PathBuf, File), SessionError> {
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

    for trk in state.tracks().iter() {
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
                let rendered =
                    toml::to_string_pretty(&rack_dto).map_err(|source| SessionError::TomlSerialize {
                        path: full_rack_path.clone(),
                        source,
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

    ensure_isor_layout(project_dir)?;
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
pub fn load_isor_folder(project_dir: &Path, sample_rate: u32) -> Result<SessionState, SessionError> {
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

    for slot in &mut updated_tracks {
        let mut next_trk: Option<TrackState> = None;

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
                    trk.clips = Arc::from(
                        compiled
                            .clips
                            .into_iter()
                            .map(Arc::new)
                            .collect::<Vec<_>>(),
                    );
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
                    let rack_dto: RackTomlDto =
                        toml::from_str(&raw_rack).map_err(|source| SessionError::TomlDeserialize {
                            path: rack_path.clone(),
                            source,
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
