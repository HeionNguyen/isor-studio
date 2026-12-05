//! 64-sample equal-power real-time crossfader between `OriginalA` and `PreviewB` graphs.

use core::f32::consts::FRAC_PI_2;
use crate::graph::{CompiledGraph, MAX_BLOCK_FRAMES, sanitize_sample};
use isor_protocol::{AbSlot, RtMidiEvent, StereoPeakRms};

/// Exact sample duration of an equal-power `OriginalA <-> PreviewB` crossfade (`~1.33 ms` at `48 kHz`).
pub const CROSSFADE_SAMPLES: usize = 64;

/// Per-sample phase increment (`2^-6 == 0.015625`, exact in IEEE-754 binary32).
const PHASE_STEP: f32 = 1.0 / (CROSSFADE_SAMPLES as f32);

/// Lock-free dual-slot graph holder executing click-free 64-sample equal-power A/B transitions.
#[derive(Debug, Default)]
pub struct AbCrossfader {
    slot_a: Option<Box<CompiledGraph>>,
    slot_b: Option<Box<CompiledGraph>>,
    requested_slot: AbSlot,
    /// Continuous crossfade position in `0.0..=1.0` (`0.0 == OriginalA`, `1.0 == PreviewB`).
    phase: f32,
}

impl AbCrossfader {
    /// Constructs an empty crossfader anchored at `AbSlot::OriginalA` (`phase = 0.0`).
    #[must_use]
    pub const fn new() -> Self {
        Self {
            slot_a: None,
            slot_b: None,
            requested_slot: AbSlot::OriginalA,
            phase: 0.0,
        }
    }

    /// Whether `OriginalA` currently holds a compiled graph.
    #[inline]
    #[must_use]
    pub const fn has_slot_a(&self) -> bool {
        self.slot_a.is_some()
    }

    /// Whether `PreviewB` currently holds a compiled graph.
    #[inline]
    #[must_use]
    pub const fn has_slot_b(&self) -> bool {
        self.slot_b.is_some()
    }

    /// Requested control-plane `AbSlot`.
    #[inline]
    #[must_use]
    pub const fn requested_slot(&self) -> AbSlot {
        self.requested_slot
    }

    /// Instantaneous crossfade phase (`0.0 == OriginalA`, `1.0 == PreviewB`).
    #[inline]
    #[must_use]
    pub const fn phase(&self) -> f32 {
        self.phase
    }

    /// Effective slot after checking whether `PreviewB` has an available graph.
    #[inline]
    #[must_use]
    pub const fn effective_slot(&self) -> AbSlot {
        match self.requested_slot {
            AbSlot::PreviewB if self.slot_b.is_some() => AbSlot::PreviewB,
            _ => AbSlot::OriginalA,
        }
    }

    /// Sets the target `AbSlot`; if mid-crossfade, reverses smoothly from the instantaneous `phase`.
    #[inline]
    pub fn set_requested_slot(&mut self, slot: AbSlot) {
        self.requested_slot = slot;
    }

    /// Swaps `slot_a` and `slot_b` without dropping old graphs; returns retired graphs for GC transfer.
    pub fn swap_graphs(
        &mut self,
        mut next_a: Box<CompiledGraph>,
        mut next_b: Option<Box<CompiledGraph>>,
        active_slot: AbSlot,
        sample_rate: u32,
    ) -> (Option<Box<CompiledGraph>>, Option<Box<CompiledGraph>>) {
        next_a.set_sample_rate(sample_rate);
        if let Some(prev_a) = self.slot_a.as_deref() {
            next_a.preserve_live_state_from(prev_a);
        }

        if let Some(ref mut b_graph) = next_b {
            b_graph.set_sample_rate(sample_rate);
            if let Some(prev_b) = self.slot_b.as_deref() {
                b_graph.preserve_live_state_from(prev_b);
            } else if let Some(prev_a) = self.slot_a.as_deref() {
                b_graph.preserve_live_state_from(prev_a);
            }
        }

        let had_any_graph = self.slot_a.is_some() || self.slot_b.is_some();
        let old_a = self.slot_a.replace(next_a);
        let old_b = core::mem::replace(&mut self.slot_b, next_b);
        self.requested_slot = active_slot;

        if !had_any_graph {
            self.phase = match self.effective_slot() {
                AbSlot::OriginalA => 0.0,
                AbSlot::PreviewB => 1.0,
            };
        }

        (old_a, old_b)
    }

    /// Updates sample rate across resident graphs.
    pub fn set_sample_rate(&mut self, sample_rate: u32) {
        if let Some(ref mut a) = self.slot_a {
            a.set_sample_rate(sample_rate);
        }
        if let Some(ref mut b) = self.slot_b {
            b.set_sample_rate(sample_rate);
        }
    }

    /// Returns the active loop span `[start_sample, end_sample)` from the effective graph slot.
    #[must_use]
    pub fn active_loop_samples(&self) -> Option<(u64, u64)> {
        match self.effective_slot() {
            AbSlot::PreviewB => self
                .slot_b
                .as_deref()
                .and_then(|g| g.loop_range_samples),
            AbSlot::OriginalA => self
                .slot_a
                .as_deref()
                .and_then(|g| g.loop_range_samples),
        }
    }

    /// Marks resident graphs for playhead resynchronization on transport start, seek, or loop wrap.
    pub fn on_transport_discontinuity(&mut self) {
        if let Some(ref mut a) = self.slot_a {
            a.release_timeline_notes();
        }
        if let Some(ref mut b) = self.slot_b {
            b.release_timeline_notes();
        }
    }

    /// Releases all voices across both resident slots.
    pub fn all_notes_off(&mut self) {
        if let Some(ref mut a) = self.slot_a {
            a.all_notes_off();
        }
        if let Some(ref mut b) = self.slot_b {
            b.all_notes_off();
        }
    }

    /// Delivers a live MIDI event to resident graphs; returns `true` if at least one MIDI track handled it.
    pub fn apply_live_midi(&mut self, event: RtMidiEvent) -> bool {
        let handled_a = self
            .slot_a
            .as_deref_mut()
            .is_some_and(|g| g.apply_live_midi(event));
        let handled_b = self
            .slot_b
            .as_deref_mut()
            .is_some_and(|g| g.apply_live_midi(event));
        handled_a || handled_b
    }

    /// Latest per-track meters from the currently targeted graph slot.
    #[must_use]
    pub fn active_track_meters(&self) -> &[StereoPeakRms] {
        match self.effective_slot() {
            AbSlot::PreviewB => self
                .slot_b
                .as_deref()
                .map_or(&[], |g| &g.arena.track_meters),
            AbSlot::OriginalA => self
                .slot_a
                .as_deref()
                .map_or(&[], |g| &g.arena.track_meters),
        }
    }

    /// Total active synth voices across resident slots.
    #[must_use]
    pub fn active_voice_count(&self) -> usize {
        let count_a = self.slot_a.as_deref().map_or(0, CompiledGraph::active_voice_count);
        let count_b = self.slot_b.as_deref().map_or(0, CompiledGraph::active_voice_count);
        count_a + count_b
    }

    /// Renders `frames` (`<= MAX_BLOCK_FRAMES`) at `block_start` into `out_l` and `out_r`.
    pub fn render_subblock(
        &mut self,
        block_start: u64,
        frames: usize,
        is_playing: bool,
        out_l: &mut [f32],
        out_r: &mut [f32],
    ) {
        let n = frames.min(MAX_BLOCK_FRAMES).min(out_l.len()).min(out_r.len());
        if n == 0 {
            return;
        }

        let target_phase = match self.effective_slot() {
            AbSlot::OriginalA => 0.0_f32,
            AbSlot::PreviewB => 1.0_f32,
        };

        // Fast steady-state OriginalA (`phase == 0.0 && target == 0.0`).
        if self.phase <= 0.0 && target_phase <= 0.0 {
            self.phase = 0.0;
            if let Some(ref mut a) = self.slot_a {
                a.render_subblock(block_start, n, is_playing);
                out_l[..n].copy_from_slice(&a.arena.mix_left[..n]);
                out_r[..n].copy_from_slice(&a.arena.mix_right[..n]);
            } else {
                out_l[..n].fill(0.0);
                out_r[..n].fill(0.0);
            }
            return;
        }

        // Fast steady-state PreviewB (`phase == 1.0 && target == 1.0`).
        if self.phase >= 1.0 && target_phase >= 1.0 {
            self.phase = 1.0;
            if let Some(ref mut b) = self.slot_b {
                b.render_subblock(block_start, n, is_playing);
                out_l[..n].copy_from_slice(&b.arena.mix_left[..n]);
                out_r[..n].copy_from_slice(&b.arena.mix_right[..n]);
            } else {
                out_l[..n].fill(0.0);
                out_r[..n].fill(0.0);
            }
            return;
        }

        // Active crossfade window: render both graphs in lockstep at the exact same playhead.
        if let Some(ref mut a) = self.slot_a {
            a.render_subblock(block_start, n, is_playing);
        }
        if let Some(ref mut b) = self.slot_b {
            b.render_subblock(block_start, n, is_playing);
        }

        for i in 0..n {
            if self.phase < target_phase {
                self.phase = (self.phase + PHASE_STEP).min(1.0);
            } else if self.phase > target_phase {
                self.phase = (self.phase - PHASE_STEP).max(0.0);
            }

            let (gain_a, gain_b) = equal_power_gains(self.phase);
            let (al, ar) = match self.slot_a.as_deref() {
                Some(a) => (a.arena.mix_left[i], a.arena.mix_right[i]),
                None => (0.0, 0.0),
            };
            let (bl, br) = match self.slot_b.as_deref() {
                Some(b) => (b.arena.mix_left[i], b.arena.mix_right[i]),
                None => (0.0, 0.0),
            };

            out_l[i] = sanitize_sample(al * gain_a + bl * gain_b);
            out_r[i] = sanitize_sample(ar * gain_a + br * gain_b);
        }
    }
}

#[inline]
#[must_use]
fn equal_power_gains(phase: f32) -> (f32, f32) {
    if phase <= 0.0 {
        (1.0, 0.0)
    } else if phase >= 1.0 {
        (0.0, 1.0)
    } else {
        let angle = phase * FRAC_PI_2;
        (angle.cos(), angle.sin())
    }
}
