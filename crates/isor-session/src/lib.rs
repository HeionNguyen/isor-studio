//! Immutable `Arc` session state store, Undo/Redo stack, atomic A/B preview branching, and `.isor/` folder I/O.

use {flacenc as _, midly as _, rubato as _, sha2 as _, symphonia as _};

pub mod backend;
pub mod demo;
pub mod error;
pub mod persistence;
pub mod state;

pub use backend::{
    SESSION_MAX_TRACK_METERS, SessionBackend, SessionBackendHandle, SessionTelemetry,
};
pub use demo::build_demo_core_rack_session;
pub use error::SessionError;
pub use persistence::{
    atomic_write_file, ensure_isor_layout, load_isor_folder, save_isor_folder,
};
pub use state::{PreviewBranch, SessionState, SessionStore, TrackState};
