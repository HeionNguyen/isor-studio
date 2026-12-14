use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, Ordering};

use isor_core::{DEFAULT_SAMPLE_RATE, Pitch, SamplePos, TrackId};
use serde::{Deserialize, Serialize};

use crate::commands::ProtocolError;
use crate::media::DecodedAudioBuffer;
use crate::midi::{LiveMidiMessage, LiveMidiSource, MidiChannel};
use crate::snapshot::{AbSlot, SessionViewSnapshot, TransportMeta};

/// Maximum pre-allocated lock-free track meter slots in [`AtomicTelemetryBank`].
pub const MAX_TELEMETRY_TRACKS: usize = 64;

/// Instantaneous stereo peak and RMS meter frame (`0.0..=1.0+` linear amplitude).
#[derive(Copy, Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StereoPeakRms {
    pub peak_l: f32,
    pub peak_r: f32,
    pub rms_l: f32,
    pub rms_r: f32,
}

impl StereoPeakRms {
    /// Zeroed silent stereo peak/RMS meter frame.
    pub const SILENCE: Self = Self {
        peak_l: 0.0,
        peak_r: 0.0,
        rms_l: 0.0,
        rms_r: 0.0,
    };
}

/// Scalar snapshot of real-time engine transport, CPU, meter, and MIDI telemetry.
#[derive(Copy, Clone, Debug, Default, PartialEq)]
pub struct EngineTelemetrySnapshot {
    pub playhead_samples: u64,
    pub sample_rate: u32,
    pub is_playing: bool,
    pub rt_cpu_load_permille: u16,
    pub master_meter: StereoPeakRms,
    pub midi_in_active: bool,
    pub midi_in_event_count: u64,
    pub last_midi_message: Option<LiveMidiMessage>,
    pub xrun_count: u32,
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

    /// Latest Master Bus stereo peak and RMS meter frame.
    fn master_meter(&self) -> StereoPeakRms {
        StereoPeakRms::SILENCE
    }

    /// Whether the real-time audio engine is actively advancing transport playback.
    fn is_rt_playing(&self) -> bool {
        false
    }

    /// Whether live MIDI activity is currently active.
    fn midi_in_active(&self) -> bool {
        false
    }

    /// Monotonic count of live MIDI events observed.
    fn midi_in_event_count(&self) -> u64 {
        0
    }

    /// Most recently observed [`LiveMidiMessage`], decoded lock-free.
    fn last_midi_message(&self) -> Option<LiveMidiMessage> {
        None
    }

    /// Cumulative audio buffer xrun count.
    fn xrun_count(&self) -> u32 {
        0
    }

    /// Reads a scalar [`EngineTelemetrySnapshot`] without heap allocation or locks.
    fn snapshot(&self) -> EngineTelemetrySnapshot {
        EngineTelemetrySnapshot {
            playhead_samples: self.playhead_samples(),
            sample_rate: self.sample_rate(),
            is_playing: self.is_rt_playing(),
            rt_cpu_load_permille: self.rt_cpu_load_permille(),
            master_meter: self.master_meter(),
            midi_in_active: self.midi_in_active(),
            midi_in_event_count: self.midi_in_event_count(),
            last_midi_message: self.last_midi_message(),
            xrun_count: self.xrun_count(),
        }
    }
}

struct AtomicStereoMeter {
    peak_lr_bits: AtomicU64,
    rms_lr_bits: AtomicU64,
}

impl AtomicStereoMeter {
    const fn zero() -> Self {
        Self {
            peak_lr_bits: AtomicU64::new(0),
            rms_lr_bits: AtomicU64::new(0),
        }
    }

    fn store(&self, meter: StereoPeakRms) {
        let peak_packed =
            (u64::from(meter.peak_l.to_bits()) << 32) | u64::from(meter.peak_r.to_bits());
        let rms_packed =
            (u64::from(meter.rms_l.to_bits()) << 32) | u64::from(meter.rms_r.to_bits());
        self.peak_lr_bits.store(peak_packed, Ordering::Relaxed);
        self.rms_lr_bits.store(rms_packed, Ordering::Relaxed);
    }

    fn load(&self) -> StereoPeakRms {
        let peak_packed = self.peak_lr_bits.load(Ordering::Relaxed);
        let rms_packed = self.rms_lr_bits.load(Ordering::Relaxed);
        StereoPeakRms {
            peak_l: f32::from_bits((peak_packed >> 32) as u32),
            peak_r: f32::from_bits(peak_packed as u32),
            rms_l: f32::from_bits((rms_packed >> 32) as u32),
            rms_r: f32::from_bits(rms_packed as u32),
        }
    }
}

const TAG_NOTE_ON: u64 = 1;
const TAG_NOTE_OFF: u64 = 2;
const TAG_CONTROL_CHANGE: u64 = 3;
const TAG_PITCH_BEND: u64 = 4;
const TAG_ALL_NOTES_OFF: u64 = 5;

const fn pack_live_midi_message(msg: LiveMidiMessage) -> u64 {
    match msg {
        LiveMidiMessage::NoteOn {
            channel,
            pitch,
            velocity,
        } => {
            (TAG_NOTE_ON << 32)
                | ((channel.as_u8() as u64) << 16)
                | ((pitch.midi() as u64) << 8)
                | (velocity as u64)
        }
        LiveMidiMessage::NoteOff {
            channel,
            pitch,
            release_velocity,
        } => {
            (TAG_NOTE_OFF << 32)
                | ((channel.as_u8() as u64) << 16)
                | ((pitch.midi() as u64) << 8)
                | (release_velocity as u64)
        }
        LiveMidiMessage::ControlChange {
            channel,
            controller,
            value,
        } => {
            (TAG_CONTROL_CHANGE << 32)
                | ((channel.as_u8() as u64) << 16)
                | ((controller as u64) << 8)
                | (value as u64)
        }
        LiveMidiMessage::PitchBend { channel, value } => {
            let raw_u16 = value as u16;
            (TAG_PITCH_BEND << 32) | ((channel.as_u8() as u64) << 16) | (raw_u16 as u64)
        }
        LiveMidiMessage::AllNotesOff { channel } => {
            let (has_ch, ch) = match channel {
                Some(c) => (1_u64, c.as_u8() as u64),
                None => (0_u64, 0_u64),
            };
            (TAG_ALL_NOTES_OFF << 32) | (has_ch << 8) | ch
        }
    }
}

fn unpack_live_midi_message(packed: u64) -> Option<LiveMidiMessage> {
    if packed == 0 {
        return None;
    }
    let tag = packed >> 32;
    match tag {
        TAG_NOTE_ON => {
            let ch = MidiChannel::new(((packed >> 16) & 0xFF) as u8).ok()?;
            let pitch = Pitch::from_midi(((packed >> 8) & 0xFF) as u8).ok()?;
            let velocity = (packed & 0xFF) as u8;
            LiveMidiMessage::note_on(ch, pitch, velocity).ok()
        }
        TAG_NOTE_OFF => {
            let ch = MidiChannel::new(((packed >> 16) & 0xFF) as u8).ok()?;
            let pitch = Pitch::from_midi(((packed >> 8) & 0xFF) as u8).ok()?;
            let release_velocity = (packed & 0xFF) as u8;
            LiveMidiMessage::note_off(ch, pitch, release_velocity).ok()
        }
        TAG_CONTROL_CHANGE => {
            let ch = MidiChannel::new(((packed >> 16) & 0xFF) as u8).ok()?;
            let controller = ((packed >> 8) & 0xFF) as u8;
            let value = (packed & 0xFF) as u8;
            LiveMidiMessage::control_change(ch, controller, value).ok()
        }
        TAG_PITCH_BEND => {
            let ch = MidiChannel::new(((packed >> 16) & 0xFF) as u8).ok()?;
            let value = (packed & 0xFFFF) as u16 as i16;
            LiveMidiMessage::pitch_bend(ch, value).ok()
        }
        TAG_ALL_NOTES_OFF => {
            let has_ch = ((packed >> 8) & 0xFF) != 0;
            let channel = if has_ch {
                Some(MidiChannel::new((packed & 0xFF) as u8).ok()?)
            } else {
                None
            };
            Some(LiveMidiMessage::AllNotesOff { channel })
        }
        _ => None,
    }
}

fn saturating_inc_u32(cell: &AtomicU32, set_order: Ordering, fetch_order: Ordering) -> u32 {
    let mut cur = cell.load(fetch_order);
    loop {
        let next = cur.saturating_add(1);
        match cell.compare_exchange_weak(cur, next, set_order, fetch_order) {
            Ok(_) => return next,
            Err(actual) => cur = actual,
        }
    }
}

fn saturating_dec_u32(cell: &AtomicU32, set_order: Ordering, fetch_order: Ordering) -> u32 {
    let mut cur = cell.load(fetch_order);
    loop {
        let next = cur.saturating_sub(1);
        match cell.compare_exchange_weak(cur, next, set_order, fetch_order) {
            Ok(_) => return next,
            Err(actual) => cur = actual,
        }
    }
}

/// Lock-free, wait-free atomic telemetry store safe for CoreAudio RT callback writes and 120Hz GPUI reads.
pub struct AtomicTelemetryBank {
    playhead_samples: AtomicU64,
    sample_rate: AtomicU32,
    is_rt_playing: AtomicBool,
    rt_cpu_load_permille: AtomicU16,
    master_meter: AtomicStereoMeter,
    track_meters: [AtomicStereoMeter; MAX_TELEMETRY_TRACKS],
    active_live_notes: AtomicU32,
    midi_in_active: AtomicBool,
    midi_in_event_count: AtomicU64,
    last_midi_packed: AtomicU64,
    xrun_count: AtomicU32,
}

impl AtomicTelemetryBank {
    #[must_use]
    pub fn new(sample_rate: u32) -> Self {
        Self {
            playhead_samples: AtomicU64::new(0),
            sample_rate: AtomicU32::new(sample_rate.max(1)),
            is_rt_playing: AtomicBool::new(false),
            rt_cpu_load_permille: AtomicU16::new(0),
            master_meter: AtomicStereoMeter::zero(),
            track_meters: std::array::from_fn(|_| AtomicStereoMeter::zero()),
            active_live_notes: AtomicU32::new(0),
            midi_in_active: AtomicBool::new(false),
            midi_in_event_count: AtomicU64::new(0),
            last_midi_packed: AtomicU64::new(0),
            xrun_count: AtomicU32::new(0),
        }
    }

    pub fn set_playhead_samples(&self, samples: u64) {
        self.playhead_samples.store(samples, Ordering::Relaxed);
    }

    pub fn set_sample_rate(&self, sample_rate: u32) {
        self.sample_rate
            .store(sample_rate.max(1), Ordering::Relaxed);
    }

    pub fn set_rt_playing(&self, playing: bool) {
        self.is_rt_playing.store(playing, Ordering::Release);
    }

    pub fn set_rt_cpu_load_permille(&self, permille: u16) {
        self.rt_cpu_load_permille.store(permille, Ordering::Relaxed);
    }

    pub fn set_master_meter(&self, meter: StereoPeakRms) {
        self.master_meter.store(meter);
    }

    pub fn set_track_meter(&self, index: usize, meter: StereoPeakRms) {
        if let Some(slot) = self.track_meters.get(index) {
            slot.store(meter);
        }
    }

    pub fn set_track_meters(&self, meters: &[StereoPeakRms]) {
        for (idx, slot) in self.track_meters.iter().enumerate() {
            let value = meters.get(idx).copied().unwrap_or(StereoPeakRms::SILENCE);
            slot.store(value);
        }
    }

    pub fn record_midi_message(&self, message: LiveMidiMessage) {
        self.last_midi_packed
            .store(pack_live_midi_message(message), Ordering::Release);
        match message {
            LiveMidiMessage::NoteOn { .. } => {
                let _ = saturating_inc_u32(
                    &self.active_live_notes,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
                self.midi_in_active.store(true, Ordering::Release);
            }
            LiveMidiMessage::NoteOff { .. } => {
                let remaining = saturating_dec_u32(
                    &self.active_live_notes,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
                self.midi_in_active.store(remaining > 0, Ordering::Release);
            }
            LiveMidiMessage::ControlChange { .. } | LiveMidiMessage::PitchBend { .. } => {
                self.midi_in_active.store(true, Ordering::Release);
            }
            LiveMidiMessage::AllNotesOff { .. } => {
                self.active_live_notes.store(0, Ordering::Release);
                self.midi_in_active.store(false, Ordering::Release);
            }
        }
        self.midi_in_event_count.fetch_add(1, Ordering::AcqRel);
    }

    pub fn set_midi_in_active(&self, active: bool) {
        self.midi_in_active.store(active, Ordering::Release);
    }

    pub fn clear_midi_activity(&self) {
        self.active_live_notes.store(0, Ordering::Release);
        self.midi_in_active.store(false, Ordering::Release);
    }

    pub fn increment_xrun_count(&self) {
        let _ = saturating_inc_u32(&self.xrun_count, Ordering::Relaxed, Ordering::Relaxed);
    }

    pub fn set_xrun_count(&self, count: u32) {
        self.xrun_count.store(count, Ordering::Relaxed);
    }

    #[must_use]
    pub fn active_live_note_count(&self) -> u32 {
        self.active_live_notes.load(Ordering::Acquire)
    }
}

impl Default for AtomicTelemetryBank {
    fn default() -> Self {
        Self::new(DEFAULT_SAMPLE_RATE)
    }
}

impl fmt::Debug for AtomicTelemetryBank {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AtomicTelemetryBank")
            .field("snapshot", &self.snapshot())
            .field("active_live_notes", &self.active_live_note_count())
            .finish()
    }
}

impl RealtimeTelemetryReader for AtomicTelemetryBank {
    fn playhead_samples(&self) -> u64 {
        self.playhead_samples.load(Ordering::Relaxed)
    }

    fn sample_rate(&self) -> u32 {
        self.sample_rate.load(Ordering::Relaxed)
    }

    fn read_track_meters(&self, out: &mut [StereoPeakRms]) {
        for (idx, dst) in out.iter_mut().enumerate() {
            *dst = match self.track_meters.get(idx) {
                Some(slot) => slot.load(),
                None => StereoPeakRms::SILENCE,
            };
        }
    }

    fn rt_cpu_load_permille(&self) -> u16 {
        self.rt_cpu_load_permille.load(Ordering::Relaxed)
    }

    fn master_meter(&self) -> StereoPeakRms {
        self.master_meter.load()
    }

    fn is_rt_playing(&self) -> bool {
        self.is_rt_playing.load(Ordering::Acquire)
    }

    fn midi_in_active(&self) -> bool {
        self.midi_in_active.load(Ordering::Acquire)
    }

    fn midi_in_event_count(&self) -> u64 {
        self.midi_in_event_count.load(Ordering::Acquire)
    }

    fn last_midi_message(&self) -> Option<LiveMidiMessage> {
        unpack_live_midi_message(self.last_midi_packed.load(Ordering::Acquire))
    }

    fn xrun_count(&self) -> u32 {
        self.xrun_count.load(Ordering::Relaxed)
    }
}

/// Zero-allocation [`RealtimeTelemetryReader`] adapter mapping `master_meter()` onto track slot `0`.
#[derive(Clone)]
pub struct MasterTelemetryMeterView(pub Arc<dyn RealtimeTelemetryReader>);

impl fmt::Debug for MasterTelemetryMeterView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("MasterTelemetryMeterView")
            .field(&self.0.master_meter())
            .finish()
    }
}

impl RealtimeTelemetryReader for MasterTelemetryMeterView {
    fn playhead_samples(&self) -> u64 {
        self.0.playhead_samples()
    }

    fn sample_rate(&self) -> u32 {
        self.0.sample_rate()
    }

    fn read_track_meters(&self, out: &mut [StereoPeakRms]) {
        if let Some((first, rest)) = out.split_first_mut() {
            *first = self.0.master_meter();
            rest.fill(StereoPeakRms::SILENCE);
        }
    }

    fn rt_cpu_load_permille(&self) -> u16 {
        self.0.rt_cpu_load_permille()
    }

    fn master_meter(&self) -> StereoPeakRms {
        self.0.master_meter()
    }

    fn is_rt_playing(&self) -> bool {
        self.0.is_rt_playing()
    }

    fn midi_in_active(&self) -> bool {
        self.0.midi_in_active()
    }

    fn midi_in_event_count(&self) -> u64 {
        self.0.midi_in_event_count()
    }

    fn last_midi_message(&self) -> Option<LiveMidiMessage> {
        self.0.last_midi_message()
    }

    fn xrun_count(&self) -> u32 {
        self.0.xrun_count()
    }

    fn snapshot(&self) -> EngineTelemetrySnapshot {
        self.0.snapshot()
    }
}

/// Planar stereo PCM render output produced by offline engine bounces.
#[derive(Clone, Debug, PartialEq)]
pub struct OfflineRenderBuffer {
    pub sample_rate: u32,
    pub left: Vec<f32>,
    pub right: Vec<f32>,
}

impl OfflineRenderBuffer {
    #[must_use]
    pub fn frame_len(&self) -> usize {
        self.left.len().min(self.right.len())
    }
}

/// Control-plane bridge implemented by `isor-engine` and optionally attached to `isor-session`.
pub trait EngineBridge: Send + Sync + 'static {
    fn telemetry(&self) -> Arc<dyn RealtimeTelemetryReader>;

    fn sync_session_graphs(
        &self,
        base_snapshot: &SessionViewSnapshot,
        preview_snapshot: Option<&SessionViewSnapshot>,
        active_slot: AbSlot,
    ) -> Result<(), ProtocolError>;

    fn apply_transport(
        &self,
        transport: &TransportMeta,
        seek: Option<SamplePos>,
    ) -> Result<(), ProtocolError>;

    fn set_active_ab_slot(&self, slot: AbSlot) -> Result<(), ProtocolError>;

    fn send_live_midi(
        &self,
        target_track_id: Option<&TrackId>,
        target_track_index: Option<u16>,
        message: LiveMidiMessage,
        source: LiveMidiSource,
    ) -> Result<(), ProtocolError>;

    /// Renders a synchronized offline stereo master bounce over `[start_sample, start_sample + frame_count)`.
    ///
    /// Returning `false` from `on_progress(completed_frames, total_frames)` requests cooperative cancellation.
    fn render_offline_master(
        &self,
        _snapshot: &SessionViewSnapshot,
        _sample_rate: u32,
        _start_sample: u64,
        _frame_count: u64,
        _on_progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> Result<OfflineRenderBuffer, ProtocolError> {
        Err(ProtocolError::BackendUnavailable(
            "offline master rendering is not supported by this engine bridge".to_owned(),
        ))
    }

    /// Renders synchronized per-track stereo stems in a single compiled graph pass so cross-track
    /// sidechain routing and synth phases match `render_offline_master` sample-for-sample.
    fn render_offline_stems(
        &self,
        _snapshot: &SessionViewSnapshot,
        _sample_rate: u32,
        _start_sample: u64,
        _frame_count: u64,
        _include_master_bus: bool,
        _on_progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> Result<Vec<(TrackId, OfflineRenderBuffer)>, ProtocolError> {
        Err(ProtocolError::BackendUnavailable(
            "offline multitrack stem rendering is not supported by this engine bridge".to_owned(),
        ))
    }

    /// Triggers one-shot stereo/mono sample audition playback on the monitor bus without blocking RT.
    fn trigger_sample_audition(
        &self,
        _buffer: Arc<DecodedAudioBuffer>,
        _gain_db: f32,
    ) -> Result<(), ProtocolError> {
        Ok(())
    }

    /// Immediately stops any active one-shot sample audition playback.
    fn stop_sample_audition(&self) -> Result<(), ProtocolError> {
        Ok(())
    }
}
