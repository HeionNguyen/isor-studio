use serde::{Deserialize, Serialize};

/// Instantaneous stereo peak and RMS meter frame (`0.0..=1.0+` linear amplitude).
#[derive(Copy, Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StereoPeakRms {
    pub peak_l: f32,
    pub peak_r: f32,
    pub rms_l: f32,
    pub rms_r: f32,
}

/// Lock-free high-frequency telemetry reader polled directly during 120Hz GPUI `Element` paint passes.
pub trait RealtimeTelemetryReader: Send + Sync + 'static {
    /// Current audio playhead sample counter (`Ordering::Relaxed`).
    fn playhead_samples(&self) -> u64;

    /// Active CoreAudio stream sample rate in Hz (e.g. `48_000`).
    fn sample_rate(&self) -> u32;

    /// Copies the latest track meter values into `out` without heap allocation or blocking locks.
    fn read_track_meters(&self, out: &mut [StereoPeakRms]);

    /// Real-time audio callback DSP load in permille (`0..=1000`, where `1000 == 100.0%`).
    fn rt_cpu_load_permille(&self) -> u16;
}
