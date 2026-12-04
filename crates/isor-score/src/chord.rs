//! Chord symbol parsing, pitch-class membership, and smooth `C3..C5` voice-leading.

use std::collections::BTreeSet;

use isor_core::{Pitch, PitchClass};

/// Parsed harmonic chord symbol with canonical voicing semitone intervals from root
/// and full allowed pitch-class set (including optional tensions and slash bass).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedChord {
    pub root: PitchClass,
    pub bass: Option<PitchClass>,
    pub voicing_intervals: Vec<u8>,
    pub pitch_classes: BTreeSet<PitchClass>,
}

impl ParsedChord {
    #[must_use]
    pub fn contains_pitch_class(&self, pc: PitchClass) -> bool {
        self.pitch_classes.contains(&pc)
    }

    /// Generates a smooth, close-to-open keyboard voicing in `C3..=C5` (`MIDI 48..=72`),
    /// minimizing voice-leading distance against `prev_voicing` when present.
    #[must_use]
    pub fn voice_smooth(&self, prev_voicing: Option<&[Pitch]>) -> Vec<Pitch> {
        const MIN_MIDI: u8 = 48; // C3
        const MAX_MIDI: u8 = 72; // C5

        let bass_pc = self.bass.unwrap_or(self.root);
        let mut candidates: Vec<Vec<u8>> = Vec::new();

        // Try placing the lowest voice in C3..=G3 (48..=55) or up to B3 (59).
        for base_oct_start in [48_u8, 60_u8] {
            let bass_midi = base_oct_start + bass_pc.semitone();
            if !(MIN_MIDI..=60).contains(&bass_midi) {
                continue;
            }

            // Build upper chord tones from voicing_intervals.
            // Try inversions / drop voicings of the non-root intervals above `bass_midi`.
            let upper_pcs: Vec<PitchClass> = self
                .voicing_intervals
                .iter()
                .copied()
                .filter(|&iv| iv != 0 || self.bass.is_some())
                .map(|iv| self.root.transpose(i16::from(iv)))
                .collect();

            if upper_pcs.is_empty() {
                candidates.push(vec![bass_midi]);
                continue;
            }

            for rot in 0..upper_pcs.len() {
                let mut voiced = Vec::with_capacity(upper_pcs.len() + 1);
                voiced.push(bass_midi);
                let mut cursor = bass_midi.saturating_add(2);
                let mut fits = true;

                for idx in 0..upper_pcs.len() {
                    let pc = upper_pcs[(rot + idx) % upper_pcs.len()];
                    let mut midi = place_at_or_above(cursor, pc);
                    if idx == 0 && midi < 52 {
                        midi += 12;
                    }
                    if midi > MAX_MIDI {
                        // Try compacting down an octave if still strictly above previous note
                        if midi >= 12 && midi - 12 > *voiced.last().unwrap_or(&MIN_MIDI) {
                            midi -= 12;
                        }
                    }
                    if midi > MAX_MIDI {
                        fits = false;
                        break;
                    }
                    voiced.push(midi);
                    cursor = midi.saturating_add(1);
                }

                if fits {
                    voiced.sort_unstable();
                    voiced.dedup();
                    candidates.push(voiced);
                }
            }
        }

        if candidates.is_empty() {
            // Fallback compact root-position stack clamped inside C3..=C5.
            let root_midi = 48_u8 + bass_pc.semitone();
            let mut fallback = vec![root_midi];
            for &iv in &self.voicing_intervals {
                if iv == 0 && self.bass.is_none() {
                    continue;
                }
                let mut m = (48_u8 + self.root.semitone()).saturating_add(iv);
                while m > MAX_MIDI && m >= 12 {
                    m -= 12;
                }
                if m < MIN_MIDI {
                    m += 12;
                }
                fallback.push(m.clamp(MIN_MIDI, MAX_MIDI));
            }
            fallback.sort_unstable();
            fallback.dedup();
            candidates.push(fallback);
        }

        let best = match prev_voicing {
            Some(prev) if !prev.is_empty() => {
                let prev_midis: Vec<i32> = prev.iter().map(|p| i32::from(p.midi())).collect();
                candidates
                    .into_iter()
                    .min_by_key(|cand| voice_leading_cost(&prev_midis, cand))
            }
            _ => {
                // Default: prefer warm center around A3..C4 (~58..61 average MIDI)
                candidates.into_iter().min_by_key(|cand| {
                    let sum: u32 = cand.iter().map(|&m| u32::from(m)).sum();
                    let avg = sum / (cand.len().max(1) as u32);
                    avg.abs_diff(59)
                })
            }
        };

        best.unwrap_or_default()
            .into_iter()
            .filter_map(|m| Pitch::from_midi(m).ok())
            .collect()
    }
}

const fn place_at_or_above(min_midi: u8, pc: PitchClass) -> u8 {
    let cur_pc = min_midi % 12;
    let target_pc = pc.semitone();
    let delta = if target_pc >= cur_pc {
        target_pc - cur_pc
    } else {
        12 - (cur_pc - target_pc)
    };
    min_midi.saturating_add(delta)
}

fn voice_leading_cost(prev: &[i32], cand: &[u8]) -> u32 {
    if cand.is_empty() {
        return u32::MAX;
    }
    let prev_sum: i32 = prev.iter().sum();
    let prev_center = prev_sum / (prev.len().max(1) as i32);

    let cand_sum: i32 = cand.iter().map(|&m| i32::from(m)).sum();
    let cand_center = cand_sum / (cand.len() as i32);

    let mut point_cost = 0_u32;
    for &m in cand {
        let mi = i32::from(m);
        let nearest = prev
            .iter()
            .map(|&p| mi.abs_diff(p))
            .min()
            .unwrap_or(0);
        point_cost = point_cost.saturating_add(nearest);
    }

    let center_cost = cand_center.abs_diff(prev_center).saturating_mul(2);
    // Keep bass anchor stable near C3..A3 when possible
    let bass_penalty = if cand[0] > 57 { 6 } else { 0 };
    point_cost
        .saturating_add(center_cost)
        .saturating_add(bass_penalty)
}

fn parse_root_prefix(s: &str) -> Option<(PitchClass, &str)> {
    let bytes = s.as_bytes();
    let first = *bytes.first()?;
    let base_semi: i16 = match first {
        b'C' => 0,
        b'D' => 2,
        b'E' => 4,
        b'F' => 5,
        b'G' => 7,
        b'A' => 9,
        b'B' => 11,
        _ => return None,
    };
    let (acc, consumed) = match bytes.get(1) {
        Some(b'#') => (1_i16, 2),
        Some(b'b') => (-1_i16, 2),
        _ => (0_i16, 1),
    };
    let pc = PitchClass::C.transpose(base_semi + acc);
    Some((pc, s.get(consumed..)?))
}

/// Parses a chord symbol such as `Fm9`, `DbMaj7`, `Cm7`, `C7b9`, `C7alt`, `Am9`, `G13`, `Dm7b5`, or `Fm9/C`.
pub fn parse_chord_symbol(raw: &str) -> Option<ParsedChord> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Optional slash bass (`/C`, `/Ab`, etc.), excluding `6/9`.
    let (main_part, slash_bass) = match trimmed.rfind('/') {
        Some(slash_idx) if !trimmed.ends_with("6/9") => {
            let lhs = trimmed.get(..slash_idx)?;
            let rhs = trimmed.get(slash_idx + 1..)?;
            let (bass_pc, bass_rem) = parse_root_prefix(rhs)?;
            if !bass_rem.is_empty() {
                return None;
            }
            (lhs, Some(bass_pc))
        }
        _ => (trimmed, None),
    };

    let (root, quality_raw) = parse_root_prefix(main_part)?;
    let (mut voicing_intervals, mut extra_pcs) = parse_quality_intervals(quality_raw)?;

    let mut pitch_classes = BTreeSet::new();
    pitch_classes.insert(root);
    for &iv in &voicing_intervals {
        pitch_classes.insert(root.transpose(i16::from(iv)));
    }
    for &iv in &extra_pcs {
        pitch_classes.insert(root.transpose(i16::from(iv)));
    }
    if let Some(bass_pc) = slash_bass {
        pitch_classes.insert(bass_pc);
    }
    extra_pcs.clear();

    if voicing_intervals.is_empty() {
        voicing_intervals.push(0);
    }

    Some(ParsedChord {
        root,
        bass: slash_bass,
        voicing_intervals,
        pitch_classes,
    })
}

fn parse_quality_intervals(q: &str) -> Option<(Vec<u8>, Vec<u8>)> {
    let normalized = q.trim();
    let exact: Option<(&[u8], &[u8])> = match normalized {
        "" | "M" | "maj" | "Maj" => Some((&[0, 4, 7], &[])),
        "m" | "min" | "-" => Some((&[0, 3, 7], &[])),
        "5" => Some((&[0, 7], &[])),
        "dim" | "o" => Some((&[0, 3, 6], &[])),
        "dim7" | "o7" => Some((&[0, 3, 6, 9], &[])),
        "m7b5" | "min7b5" | "ø" | "ø7" => Some((&[0, 3, 6, 10], &[])),
        "aug" | "+" => Some((&[0, 4, 8], &[])),
        "aug7" | "+7" | "7#5" | "7+5" => Some((&[0, 4, 8, 10], &[])),
        "sus" | "sus4" => Some((&[0, 5, 7], &[])),
        "sus2" => Some((&[0, 2, 7], &[])),
        "7sus" | "7sus4" => Some((&[0, 5, 7, 10], &[])),
        "9sus" | "9sus4" => Some((&[0, 5, 7, 10, 14], &[])),
        "6" | "maj6" | "Maj6" | "M6" => Some((&[0, 4, 7, 9], &[])),
        "m6" | "min6" | "-6" => Some((&[0, 3, 7, 9], &[])),
        "6/9" | "69" => Some((&[0, 4, 7, 9, 14], &[])),
        "m6/9" | "m69" => Some((&[0, 3, 7, 9, 14], &[])),
        "add9" | "add2" => Some((&[0, 4, 7, 14], &[])),
        "madd9" | "madd2" => Some((&[0, 3, 7, 14], &[])),
        "7" | "dom7" => Some((&[0, 4, 7, 10], &[])),
        "maj7" | "Maj7" | "M7" | "Δ" | "Δ7" => Some((&[0, 4, 7, 11], &[])),
        "m7" | "min7" | "-7" => Some((&[0, 3, 7, 10], &[])),
        "mMaj7" | "mM7" | "minMaj7" | "-M7" => Some((&[0, 3, 7, 11], &[])),
        "9" | "dom9" => Some((&[0, 4, 7, 10, 14], &[])),
        "maj9" | "Maj9" | "M9" | "Δ9" => Some((&[0, 4, 7, 11, 14], &[])),
        "m9" | "min9" | "-9" => Some((&[0, 3, 7, 10, 14], &[])),
        "mMaj9" | "mM9" => Some((&[0, 3, 7, 11, 14], &[])),
        "11" => Some((&[0, 4, 7, 10, 14, 17], &[])),
        "m11" | "min11" | "-11" => Some((&[0, 3, 7, 10, 14, 17], &[])),
        "maj11" | "Maj11" | "M11" | "maj7#11" | "Maj7#11" => Some((&[0, 4, 7, 11, 14, 18], &[])),
        "13" => Some((&[0, 4, 7, 10, 14, 21], &[17])),
        "m13" | "min13" | "-13" => Some((&[0, 3, 7, 10, 14, 21], &[17])),
        "maj13" | "Maj13" | "M13" => Some((&[0, 4, 7, 11, 14, 21], &[18])),
        "7b9" => Some((&[0, 4, 7, 10, 13], &[])),
        "7#9" => Some((&[0, 4, 7, 10, 15], &[])),
        "7b5" => Some((&[0, 4, 6, 10], &[])),
        "7#11" => Some((&[0, 4, 7, 10, 18], &[])),
        "7b13" => Some((&[0, 4, 8, 10, 14], &[20])),
        "7b9b13" | "7b13b9" => Some((&[0, 4, 8, 10, 13], &[20])),
        "7#9b13" => Some((&[0, 4, 8, 10, 15], &[20])),
        "7alt" | "alt" => Some((&[0, 4, 8, 10, 13], &[1, 3, 6, 8])),
        _ => None,
    };

    if let Some((v, ex)) = exact {
        return Some((v.to_vec(), ex.to_vec()));
    }

    // Handle parenthesized tensions such as `C7(b9)`, `Fm7(11)`, `DbMaj7(#11)`.
    if let Some(open_paren) = normalized.find('(')
        && normalized.ends_with(')')
    {
        let base_str = normalized.get(..open_paren)?;
        let inside = normalized.get(open_paren + 1..normalized.len() - 1)?;
        let (mut base_v, mut base_ex) = parse_quality_intervals(base_str)?;
        for tok in inside.split([',', ' ']).filter(|t| !t.is_empty()) {
            let iv = match tok {
                "b5" => 6_u8,
                "#5" | "b13" => {
                    base_v.retain(|&x| x != 7);
                    8_u8
                }
                "b9" => 13_u8,
                "9" => 14_u8,
                "#9" => 15_u8,
                "11" => 17_u8,
                "#11" => 18_u8,
                "13" => 21_u8,
                _ => return None,
            };
            if iv == 6 {
                base_v.retain(|&x| x != 7);
            }
            if !base_v.contains(&iv) {
                base_v.push(iv);
            }
            if !base_ex.contains(&iv) {
                base_ex.push(iv);
            }
        }
        return Some((base_v, base_ex));
    }

    None
}
