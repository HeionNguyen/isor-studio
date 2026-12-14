//! Dedicated CoreAudio output host thread (`cpal`) with automatic headless CI fallback.

use crate::error::EngineError;
use crate::graph::{CompiledGraph, GraphUpdate, MAX_BLOCK_FRAMES};
use crate::midi_host::{DEFAULT_MIDI_QUEUE_CAPACITY, MidiHost};
use crate::rt::processor::{AuditionCommand, RetiredAuditionBuffer, RtCommand, RtProcessor};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{
    BufferSize, Device, FromSample, OutputCallbackInfo, SampleFormat, SampleRate, SizedSample,
    Stream, StreamConfig, StreamError, SupportedBufferSize,
};
use isor_protocol::{AtomicTelemetryBank, RtMidiEvent};
use rtrb::{Consumer, Producer, RingBuffer};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Default SPSC capacity for control -> RT transport commands.
pub const DEFAULT_CMD_QUEUE_CAPACITY: usize = 256;

/// Default SPSC capacity for control -> RT compiled graph swaps.
pub const DEFAULT_GRAPH_QUEUE_CAPACITY: usize = 32;

/// Default SPSC capacity for RT -> GC retired graph reclamation.
pub const DEFAULT_GARBAGE_QUEUE_CAPACITY: usize = 128;

/// Default SPSC capacity for control -> RT one-shot sample audition commands.
pub const DEFAULT_AUDITION_QUEUE_CAPACITY: usize = 32;

/// Default SPSC capacity for RT -> GC retired audition buffer reclamation.
pub const DEFAULT_AUDITION_GARBAGE_QUEUE_CAPACITY: usize = 64;

/// Operational mode of the audio output host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AudioHostMode {
    /// Active CoreAudio hardware output stream running on `isor-audio-host`.
    CoreAudio {
        device_name: String,
        sample_rate: u32,
        channels: u16,
        buffer_frames: Option<u32>,
    },
    /// Hardware-free fallback mode driving `RtProcessor` on a deterministic background tick.
    Headless { sample_rate: u32 },
}

impl AudioHostMode {
    /// Effective sample rate in Hz.
    #[must_use]
    pub const fn sample_rate(&self) -> u32 {
        match *self {
            Self::CoreAudio { sample_rate, .. } | Self::Headless { sample_rate } => sample_rate,
        }
    }

    /// Returns `true` when running without an active hardware stream.
    #[must_use]
    pub const fn is_headless(&self) -> bool {
        matches!(self, Self::Headless { .. })
    }
}

/// Control-plane SPSC endpoints paired with a live [`RtProcessor`].
pub struct HostWiring {
    pub cmd_tx: Producer<RtCommand>,
    pub graph_tx: Producer<GraphUpdate>,
    pub ui_midi_tx: Producer<RtMidiEvent>,
    pub audition_tx: Producer<AuditionCommand>,
    pub garbage_rx: Consumer<Box<CompiledGraph>>,
    pub audition_garbage_rx: Consumer<RetiredAuditionBuffer>,
    pub midi_host: MidiHost,
}

enum HostControlMsg {
    Shutdown,
}

struct StartupBundle {
    mode: AudioHostMode,
    wiring: HostWiring,
}

/// Thread-safe handle managing the dedicated `isor-audio-host` thread that owns `!Send` `cpal::Stream`.
#[derive(Debug)]
pub struct AudioHost {
    mode: AudioHostMode,
    stream_faulted: Arc<AtomicBool>,
    shutdown_tx: Option<SyncSender<HostControlMsg>>,
    join_handle: Option<JoinHandle<()>>,
}

impl AudioHost {
    /// Starts the dedicated `isor-audio-host` thread (falling back cleanly to `Headless` on CI).
    pub fn start(
        telemetry: Arc<AtomicTelemetryBank>,
        transport_epoch: Arc<AtomicU64>,
        rt_publish_seq: Arc<AtomicU64>,
        preferred_sample_rate: u32,
        preferred_buffer_frames: u32,
        force_headless: bool,
    ) -> Result<(Self, HostWiring), EngineError> {
        let fallback_sr = preferred_sample_rate.max(1);
        let stream_faulted = Arc::new(AtomicBool::new(false));
        let (startup_tx, startup_rx) = mpsc::sync_channel::<StartupBundle>(1);
        let (shutdown_tx, shutdown_rx) = mpsc::sync_channel::<HostControlMsg>(1);
        let fault_flag = Arc::clone(&stream_faulted);

        let join_handle = thread::Builder::new()
            .name("isor-audio-host".to_owned())
            .spawn(move || {
                if !force_headless
                    && let Some((stream, mode, wiring)) = try_open_coreaudio_stream(
                        &telemetry,
                        &transport_epoch,
                        &rt_publish_seq,
                        preferred_buffer_frames,
                        &fault_flag,
                    )
                {
                    let _ = startup_tx.send(StartupBundle { mode, wiring });
                    let _ = shutdown_rx.recv();
                    drop(stream);
                    return;
                }

                let (mut processor, wiring) = build_processor_and_wiring(
                    &telemetry,
                    &transport_epoch,
                    &rt_publish_seq,
                    fallback_sr,
                );
                let mode = AudioHostMode::Headless {
                    sample_rate: fallback_sr,
                };
                let _ = startup_tx.send(StartupBundle { mode, wiring });

                // In Headless mode, drive `RtProcessor` in 256-frame stereo ticks (~5.3 ms at 48 kHz)
                // so graph hot-swaps, GC retirement, meters, and transport work identically on CI.
                let mut dummy_stereo = [0.0_f32; 512];
                let tick_interval = Duration::from_millis(5);
                loop {
                    processor.process_interleaved_f32(&mut dummy_stereo, 2);
                    match shutdown_rx.recv_timeout(tick_interval) {
                        Ok(HostControlMsg::Shutdown) | Err(RecvTimeoutError::Disconnected) => {
                            break;
                        }
                        Err(RecvTimeoutError::Timeout) => {}
                    }
                }
                drop(processor);
            })
            .map_err(|err| EngineError::AudioHost(err.to_string()))?;

        let bundle = startup_rx
            .recv()
            .map_err(|err| EngineError::AudioHost(err.to_string()))?;

        Ok((
            Self {
                mode: bundle.mode,
                stream_faulted,
                shutdown_tx: Some(shutdown_tx),
                join_handle: Some(join_handle),
            },
            bundle.wiring,
        ))
    }

    /// Active [`AudioHostMode`] (`CoreAudio` or `Headless`).
    #[must_use]
    pub const fn mode(&self) -> &AudioHostMode {
        &self.mode
    }

    /// Returns `true` if CoreAudio reported an asynchronous stream error/disconnect.
    #[must_use]
    pub fn has_stream_fault(&self) -> bool {
        self.stream_faulted.load(Ordering::Relaxed)
    }

    /// Stops `isor-audio-host` (dropping `cpal::Stream` and `RtProcessor`) and joins the thread.
    pub fn shutdown(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(HostControlMsg::Shutdown);
        }
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for AudioHost {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn build_processor_and_wiring(
    telemetry: &Arc<AtomicTelemetryBank>,
    transport_epoch: &Arc<AtomicU64>,
    rt_publish_seq: &Arc<AtomicU64>,
    sample_rate: u32,
) -> (RtProcessor, HostWiring) {
    let sr = sample_rate.max(1);
    rt_publish_seq.store(0, Ordering::SeqCst);
    let (cmd_tx, cmd_rx) = RingBuffer::<RtCommand>::new(DEFAULT_CMD_QUEUE_CAPACITY);
    let (graph_tx, graph_rx) = RingBuffer::<GraphUpdate>::new(DEFAULT_GRAPH_QUEUE_CAPACITY);
    let (garbage_tx, garbage_rx) =
        RingBuffer::<Box<CompiledGraph>>::new(DEFAULT_GARBAGE_QUEUE_CAPACITY);
    let (ui_midi_tx, ui_midi_rx) = RingBuffer::<RtMidiEvent>::new(DEFAULT_MIDI_QUEUE_CAPACITY);
    let (audition_tx, audition_rx) =
        RingBuffer::<AuditionCommand>::new(DEFAULT_AUDITION_QUEUE_CAPACITY);
    let (audition_garbage_tx, audition_garbage_rx) =
        RingBuffer::<RetiredAuditionBuffer>::new(DEFAULT_AUDITION_GARBAGE_QUEUE_CAPACITY);
    let (midi_host, hw_midi_rxs) =
        MidiHost::connect_available(telemetry, DEFAULT_MIDI_QUEUE_CAPACITY);

    let processor = RtProcessor::new(
        sr,
        cmd_rx,
        graph_rx,
        garbage_tx,
        ui_midi_rx,
        hw_midi_rxs.into_boxed_slice(),
        audition_rx,
        audition_garbage_tx,
        vec![0.0_f32; MAX_BLOCK_FRAMES].into_boxed_slice(),
        vec![0.0_f32; MAX_BLOCK_FRAMES].into_boxed_slice(),
        vec![0.0_f32; MAX_BLOCK_FRAMES].into_boxed_slice(),
        vec![0.0_f32; MAX_BLOCK_FRAMES].into_boxed_slice(),
        Arc::clone(telemetry),
        Arc::clone(transport_epoch),
        Arc::clone(rt_publish_seq),
    );

    let wiring = HostWiring {
        cmd_tx,
        graph_tx,
        ui_midi_tx,
        audition_tx,
        garbage_rx,
        audition_garbage_rx,
        midi_host,
    };

    (processor, wiring)
}

fn try_open_coreaudio_stream(
    telemetry: &Arc<AtomicTelemetryBank>,
    transport_epoch: &Arc<AtomicU64>,
    rt_publish_seq: &Arc<AtomicU64>,
    preferred_buffer_frames: u32,
    fault_flag: &Arc<AtomicBool>,
) -> Option<(Stream, AudioHostMode, HostWiring)> {
    let host = cpal::default_host();
    let device = host.default_output_device()?;
    let supported = device.default_output_config().ok()?;

    let channels = supported.channels().max(1);
    let sample_rate = supported.sample_rate().0.max(1);
    let sample_format = supported.sample_format();
    if !matches!(
        sample_format,
        SampleFormat::F32 | SampleFormat::I16 | SampleFormat::U16
    ) {
        return None;
    }

    let (buffer_size, chosen_frames) = match *supported.buffer_size() {
        SupportedBufferSize::Range { min, max } => {
            let target = preferred_buffer_frames.max(64).clamp(min, max);
            (BufferSize::Fixed(target), Some(target))
        }
        SupportedBufferSize::Unknown => (BufferSize::Default, None),
    };

    let config = StreamConfig {
        channels,
        sample_rate: SampleRate(sample_rate),
        buffer_size,
    };

    let device_name = device
        .name()
        .unwrap_or_else(|_| "CoreAudio Output".to_owned());

    let (processor, wiring) =
        build_processor_and_wiring(telemetry, transport_epoch, rt_publish_seq, sample_rate);
    let stream_res = match sample_format {
        SampleFormat::F32 => build_f32_stream(
            &device,
            &config,
            processor,
            Arc::clone(telemetry),
            Arc::clone(fault_flag),
        ),
        SampleFormat::I16 => build_converted_stream::<i16>(
            &device,
            &config,
            processor,
            Arc::clone(telemetry),
            Arc::clone(fault_flag),
        ),
        SampleFormat::U16 => build_converted_stream::<u16>(
            &device,
            &config,
            processor,
            Arc::clone(telemetry),
            Arc::clone(fault_flag),
        ),
        _ => return None,
    };

    let stream = stream_res.ok()?;
    if stream.play().is_err() {
        drop(stream);
        return None;
    }

    let mode = AudioHostMode::CoreAudio {
        device_name,
        sample_rate,
        channels,
        buffer_frames: chosen_frames,
    };

    Some((stream, mode, wiring))
}

fn build_f32_stream(
    device: &Device,
    config: &StreamConfig,
    mut processor: RtProcessor,
    telemetry: Arc<AtomicTelemetryBank>,
    fault_flag: Arc<AtomicBool>,
) -> Result<Stream, cpal::BuildStreamError> {
    let ch_count = usize::from(config.channels.max(1));
    let sr = u64::from(config.sample_rate.0.max(1));
    let err_flag = Arc::clone(&fault_flag);

    device.build_output_stream(
        config,
        move |out: &mut [f32], _info: &OutputCallbackInfo| {
            let started = Instant::now();
            processor.process_interleaved_f32(out, ch_count);
            record_callback_cpu_load(&telemetry, started, out.len() / ch_count, sr);
        },
        move |_err: StreamError| {
            err_flag.store(true, Ordering::Relaxed);
        },
        None,
    )
}

fn build_converted_stream<T>(
    device: &Device,
    config: &StreamConfig,
    mut processor: RtProcessor,
    telemetry: Arc<AtomicTelemetryBank>,
    fault_flag: Arc<AtomicBool>,
) -> Result<Stream, cpal::BuildStreamError>
where
    T: SizedSample + FromSample<f32>,
{
    let ch_count = usize::from(config.channels.max(1));
    let sr = u64::from(config.sample_rate.0.max(1));
    let mut f32_scratch =
        vec![0.0_f32; MAX_BLOCK_FRAMES.saturating_mul(ch_count)].into_boxed_slice();
    let err_flag = Arc::clone(&fault_flag);

    device.build_output_stream(
        config,
        move |out: &mut [T], _info: &OutputCallbackInfo| {
            let started = Instant::now();
            let total_frames = out.len() / ch_count;
            let mut offset_frames = 0usize;
            while offset_frames < total_frames {
                let chunk_frames = (total_frames - offset_frames).min(MAX_BLOCK_FRAMES);
                let sample_count = chunk_frames * ch_count;
                processor.process_interleaved_f32(&mut f32_scratch[..sample_count], ch_count);
                let dst_base = offset_frames * ch_count;
                for i in 0..sample_count {
                    out[dst_base + i] = T::from_sample(f32_scratch[i]);
                }
                offset_frames += chunk_frames;
            }
            let written = total_frames * ch_count;
            for item in &mut out[written..] {
                *item = T::EQUILIBRIUM;
            }
            record_callback_cpu_load(&telemetry, started, total_frames, sr);
        },
        move |_err: StreamError| {
            err_flag.store(true, Ordering::Relaxed);
        },
        None,
    )
}

#[inline]
fn record_callback_cpu_load(
    telemetry: &AtomicTelemetryBank,
    started: Instant,
    frames: usize,
    sample_rate: u64,
) {
    if frames == 0 || sample_rate == 0 {
        return;
    }
    let elapsed_ns = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
    let budget_ns = (frames as u64)
        .saturating_mul(1_000_000_000)
        .checked_div(sample_rate)
        .unwrap_or(1)
        .max(1);
    let permille = elapsed_ns
        .saturating_mul(1_000)
        .checked_div(budget_ns)
        .unwrap_or(0)
        .min(1_000) as u16;
    telemetry.set_rt_cpu_load_permille(permille);
    if elapsed_ns > budget_ns {
        telemetry.increment_xrun_count();
    }
}
