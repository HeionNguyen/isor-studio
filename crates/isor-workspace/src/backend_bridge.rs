use std::sync::Arc;

use isor_protocol::{
    BackendEvent, CrewChatRequest, JobId, ProjectCommand, ProtocolError, RealtimeTelemetryReader,
    StudioBackendHandle, TurnId, async_channel,
};

/// Bounded FIFO queue capacity for background command/chat dispatch.
pub const DEFAULT_COMMAND_QUEUE_CAPACITY: usize = 64;

/// Object-safe dynamic backend bridge wrapping any [`StudioBackendHandle`].
///
/// `isor_protocol::StudioBackendHandle` carries a `Clone` supertrait (`Sized`), so
/// `Arc<dyn ErasedStudioBackend>` provides zero-overhead type erasure inside GPUI views.
pub trait ErasedStudioBackend: Send + Sync + 'static {
    fn telemetry(&self) -> Arc<dyn RealtimeTelemetryReader>;
    fn send_command(&self, cmd: ProjectCommand) -> Result<(), ProtocolError>;
    fn submit_chat_turn(&self, req: CrewChatRequest) -> Result<TurnId, ProtocolError>;
    fn subscribe_events(&self) -> async_channel::Receiver<BackendEvent>;
}

impl<B: StudioBackendHandle> ErasedStudioBackend for B {
    fn telemetry(&self) -> Arc<dyn RealtimeTelemetryReader> {
        StudioBackendHandle::telemetry(self)
    }

    fn send_command(&self, cmd: ProjectCommand) -> Result<(), ProtocolError> {
        StudioBackendHandle::send_command(self, cmd)
    }

    fn submit_chat_turn(&self, req: CrewChatRequest) -> Result<TurnId, ProtocolError> {
        StudioBackendHandle::submit_chat_turn(self, req)
    }

    fn subscribe_events(&self) -> async_channel::Receiver<BackendEvent> {
        StudioBackendHandle::subscribe_events(self)
    }
}

/// Asynchronous mutation job executed sequentially on GPUI `background_executor()`.
#[derive(Clone, Debug)]
pub(crate) enum BackendDispatchJob {
    Command(ProjectCommand),
    ChatTurn(CrewChatRequest),
}

/// Failure notification sent from any background dispatch lane back to the GPUI foreground shell.
#[derive(Clone, Debug)]
pub(crate) struct BackendDispatchError {
    pub(crate) export_job_id: Option<JobId>,
    pub(crate) rescan_job_id: Option<JobId>,
    pub(crate) message: String,
}

impl BackendDispatchError {
    pub(crate) fn general(message: String) -> Self {
        Self {
            export_job_id: None,
            rescan_job_id: None,
            message,
        }
    }

    pub(crate) fn export_failed(job_id: JobId, message: String) -> Self {
        Self {
            export_job_id: Some(job_id),
            rescan_job_id: None,
            message,
        }
    }

    pub(crate) fn rescan_failed(job_id: JobId, message: String) -> Self {
        Self {
            export_job_id: None,
            rescan_job_id: Some(job_id),
            message,
        }
    }
}
