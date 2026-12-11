//! Thin macOS binary entrypoint wiring `AudioEngine` and `StudioCrewBackend` to `isor-workspace`.

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use isor_core::DEFAULT_SAMPLE_RATE;
use isor_engine::{AudioEngine, EngineConfig, EngineError};
use isor_harness::{HarnessError, StudioCrewBackend};
use isor_protocol::{
    EngineBridge, FormatError, ProjectCommand, ProtocolError, StudioBackendHandle,
    topological_sidechain_order,
};
use isor_session::{
    SessionBackend, SessionError, SessionStore, build_demo_core_rack_session, load_isor_folder,
};

#[derive(Debug, thiserror::Error)]
enum AppBootError {
    #[error("unrecognized CLI argument: {0}")]
    Cli(String),
    #[error("audio engine startup failed: {0}")]
    Engine(#[from] EngineError),
    #[error("session load failed: {0}")]
    Session(#[from] SessionError),
    #[error("protocol command failed: {0}")]
    Protocol(#[from] ProtocolError),
    #[error("snapshot validation failed: {0}")]
    Snapshot(#[from] FormatError),
    #[error("tokio runtime startup failed: {0}")]
    Runtime(#[from] std::io::Error),
    #[error("studio crew backend failed: {0}")]
    Harness(#[from] HarnessError),
    #[error("workspace window failed to open: {0}")]
    Window(String),
}

#[derive(Debug, Default)]
struct BootArgs {
    force_headless: bool,
    autoplay: bool,
    verify_boot: bool,
    project_path: Option<PathBuf>,
}

fn parse_boot_args<I: IntoIterator<Item = String>>(
    args: I,
    env_headless: bool,
) -> Result<BootArgs, AppBootError> {
    let mut parsed = BootArgs {
        force_headless: env_headless,
        ..BootArgs::default()
    };
    for arg in args {
        match arg.as_str() {
            "--headless" => parsed.force_headless = true,
            "--autoplay" => parsed.autoplay = true,
            "--verify-boot" => {
                parsed.verify_boot = true;
                parsed.force_headless = true;
            }
            flag if flag.starts_with('-') => return Err(AppBootError::Cli(arg)),
            _ if parsed.project_path.is_some() => return Err(AppBootError::Cli(arg)),
            _ => parsed.project_path = Some(PathBuf::from(arg)),
        }
    }
    Ok(parsed)
}

fn start_engine(force_headless: bool) -> Result<AudioEngine, EngineError> {
    let config = EngineConfig {
        force_headless,
        ..EngineConfig::default()
    };
    match AudioEngine::start(config) {
        Ok(engine) => Ok(engine),
        Err(_) if !force_headless => AudioEngine::start(EngineConfig {
            force_headless: true,
            ..config
        }),
        Err(err) => Err(err),
    }
}

fn main() -> Result<(), AppBootError> {
    let opts = parse_boot_args(
        std::env::args().skip(1),
        std::env::var_os("ISOR_HEADLESS").is_some(),
    )?;
    let engine_bridge: Arc<dyn EngineBridge> = Arc::new(start_engine(opts.force_headless)?);
    let sr = match engine_bridge.telemetry().sample_rate() {
        0 => DEFAULT_SAMPLE_RATE,
        detected => detected,
    };

    let store = match opts.project_path {
        Some(ref path) => {
            let mut store = SessionStore::new(load_isor_folder(Path::new(path), sr)?);
            let _ = store.mark_project_saved(path.clone());
            store
        }
        None => SessionStore::new(build_demo_core_rack_session(sr)?),
    };

    let backend = Arc::new(SessionBackend::from_store_with_engine_bridge(
        store,
        Arc::clone(&engine_bridge),
    ));
    if opts.autoplay {
        backend.send_command(ProjectCommand::SetPlaying(true))?;
    }
    let initial_snapshot = backend.snapshot();
    initial_snapshot.transport.validate()?;
    let _ = topological_sidechain_order(&initial_snapshot.tracks)?;

    let tokio_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let crew_backend = tokio_rt.block_on(StudioCrewBackend::boot_default(backend))?;

    if opts.verify_boot {
        let slot = initial_snapshot.active_ab_slot;
        let sync_res = engine_bridge.sync_session_graphs(&initial_snapshot, None, slot);
        let shutdown_res = tokio_rt.block_on(crew_backend.shutdown());
        sync_res?;
        shutdown_res?;
        return Ok(());
    }

    let handle = crew_backend.clone();
    let win_err = Arc::new(OnceLock::new());
    let win_err_slot = Arc::clone(&win_err);
    gpui::Application::new().run(move |cx: &mut gpui::App| {
        match isor_workspace::open_workspace_window(cx, handle, initial_snapshot) {
            Ok(_window) => cx.activate(true),
            Err(err) => {
                let _ = win_err_slot.set(err.to_string());
                cx.quit();
            }
        }
    });
    tokio_rt.block_on(crew_backend.shutdown())?;
    match win_err.get() {
        Some(msg) => Err(AppBootError::Window(msg.clone())),
        None => Ok(()),
    }
}
