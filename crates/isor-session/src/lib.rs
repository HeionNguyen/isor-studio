//! Immutable `Arc` session state store, Undo/Redo stack, atomic A/B preview branching, media I/O, and `.isor/` folder persistence.

pub mod backend;
pub mod demo;
pub mod error;
pub mod media;
pub mod persistence;
pub mod state;

pub use backend::{
    PreviewMutationPlan, SESSION_MAX_TRACK_METERS, SessionBackend, SessionBackendHandle,
    SessionTelemetry,
};
pub use demo::build_demo_core_rack_session;
pub use error::SessionError;
pub use media::{
    DecodedAssetPayload, DecodedPlanarAudio, compute_export_window,
    decode_audio_bytes_to_planar_f32, encode_decoded_buffer_wav_f32, encode_flac_24bit_stereo,
    encode_wav_stereo, export_session_to_smf_format1, import_audio_file, import_smf_bytes_to_clip,
    load_stored_audio_asset, resample_planar_f32, sha256_hex_bytes,
};
pub use persistence::{
    PREVIEW_CACHE_SUBDIR, atomic_write_file, clean_preview_staging_dir, ensure_isor_layout,
    load_isor_folder, persist_audio_asset_to_project, preview_staging_dir,
    remove_role_preview_file, save_isor_folder, stage_role_preview_file, stage_role_preview_state,
};
pub use state::{PreviewBranch, SessionState, SessionStore, TrackState};
