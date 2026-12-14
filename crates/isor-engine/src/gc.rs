//! Off-RT background garbage collector (`isor-rt-gc`) reclaiming retired graphs and audition buffers.

use crate::error::EngineError;
use crate::graph::CompiledGraph;
use crate::rt::processor::RetiredAuditionBuffer;
use rtrb::Consumer;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// Background non-RT collector thread that drops retired `Box<CompiledGraph>` and
/// [`RetiredAuditionBuffer`] nodes safely off-RT.
#[derive(Debug)]
pub struct GarbageCollector {
    stop_flag: Arc<AtomicBool>,
    reclaimed_count: Arc<AtomicU64>,
    reclaimed_audition_count: Arc<AtomicU64>,
    join_handle: Option<JoinHandle<()>>,
}

impl GarbageCollector {
    /// Spawns the `isor-rt-gc` background thread draining `garbage_rx` and `audition_garbage_rx`.
    pub fn spawn(
        mut garbage_rx: Consumer<Box<CompiledGraph>>,
        mut audition_garbage_rx: Consumer<RetiredAuditionBuffer>,
    ) -> Result<Self, EngineError> {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let reclaimed_count = Arc::new(AtomicU64::new(0));
        let reclaimed_audition_count = Arc::new(AtomicU64::new(0));

        let worker_stop = Arc::clone(&stop_flag);
        let worker_count = Arc::clone(&reclaimed_count);
        let worker_audition_count = Arc::clone(&reclaimed_audition_count);

        let join_handle = thread::Builder::new()
            .name("isor-rt-gc".to_owned())
            .spawn(move || {
                loop {
                    let mut drained_any = false;
                    while let Ok(retired_graph) = garbage_rx.pop() {
                        drop(retired_graph);
                        worker_count.fetch_add(1, Ordering::Relaxed);
                        drained_any = true;
                    }
                    while let Ok(retired_audition) = audition_garbage_rx.pop() {
                        drop(retired_audition);
                        worker_audition_count.fetch_add(1, Ordering::Relaxed);
                        drained_any = true;
                    }

                    let both_abandoned =
                        garbage_rx.is_abandoned() && audition_garbage_rx.is_abandoned();
                    if worker_stop.load(Ordering::Acquire) || both_abandoned {
                        while let Ok(retired_graph) = garbage_rx.pop() {
                            drop(retired_graph);
                            worker_count.fetch_add(1, Ordering::Relaxed);
                        }
                        while let Ok(retired_audition) = audition_garbage_rx.pop() {
                            drop(retired_audition);
                            worker_audition_count.fetch_add(1, Ordering::Relaxed);
                        }
                        break;
                    }

                    if !drained_any {
                        thread::park_timeout(Duration::from_millis(8));
                    }
                }
            })
            .map_err(|err| EngineError::AudioHost(err.to_string()))?;

        Ok(Self {
            stop_flag,
            reclaimed_count,
            reclaimed_audition_count,
            join_handle: Some(join_handle),
        })
    }

    /// Wakes `isor-rt-gc` to promptly drain retired graphs and audition buffers without blocking the caller.
    pub fn wake(&self) {
        if let Some(ref handle) = self.join_handle {
            handle.thread().unpark();
        }
    }

    /// Cumulative count of `Box<CompiledGraph>` instances dropped off-RT by `isor-rt-gc`.
    #[must_use]
    pub fn reclaimed_count(&self) -> u64 {
        self.reclaimed_count.load(Ordering::Relaxed)
    }

    /// Cumulative count of [`RetiredAuditionBuffer`] instances dropped off-RT by `isor-rt-gc`.
    #[must_use]
    pub fn reclaimed_audition_count(&self) -> u64 {
        self.reclaimed_audition_count.load(Ordering::Relaxed)
    }

    /// Signals shutdown, unparks `isor-rt-gc`, and joins the collector thread.
    pub fn shutdown(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        if let Some(handle) = self.join_handle.take() {
            handle.thread().unpark();
            let _ = handle.join();
        }
    }
}

impl Drop for GarbageCollector {
    fn drop(&mut self) {
        self.shutdown();
    }
}
