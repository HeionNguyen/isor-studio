//! Deterministic acoustic calibration, FFT low-end masking, alert prioritization, and edge-case
//! verification tests for `isor-analysis`.

use std::f64::consts::PI;
use std::sync::Arc;

use isor_analysis::{
    AnalysisError, SILENCE_FLOOR_DB, analyze_bounce, build_sieve_acoustic_alerts,
    detect_fft_low_end_masking, measure_ebu_r128_lufs, measure_true_peak_4x,
};
use isor_core::{DEFAULT_PPQ, TempoMap, TimeSignature, TrackId};
use isor_protocol::{
    AcousticReport, LOW_END_MASKING_MAX_HZ, LOW_END_MASKING_MIN_HZ, LowEndMaskingAlert,
    OfflineRenderBuffer, SidechainRoute, TRUE_PEAK_WARNING_THRESHOLD_DBTP, TrackKind,
    TrackPeakMetric, TrackSnapshot,
};

fn db_to_linear(db: f64) -> f64 {
    10.0_f64.powf(db / 20.0)
}

fn stereo_sine_buffer(
    sample_rate: u32,
    frames: usize,
    freq_hz: f64,
    peak_linear: f64,
    phase_rad: f64,
) -> OfflineRenderBuffer {
    let sr = f64::from(sample_rate);
    let mut left = Vec::with_capacity(frames);
    let mut right = Vec::with_capacity(frames);
    for i in 0..frames {
        let s = (peak_linear * (2.0 * PI * freq_hz * (i as f64) / sr + phase_rad).sin()) as f32;
        left.push(s);
        right.push(s);
    }
    OfflineRenderBuffer {
        sample_rate,
        left,
        right,
    }
}

fn make_track(id: &str, kind: TrackKind) -> Arc<TrackSnapshot> {
    Arc::new(TrackSnapshot::new(TrackId::new(id).unwrap(), id, kind).unwrap())
}

// ---------------------------------------------------------------------------
// 1. EBU R128 / ITU-R BS.1770-4 Loudness Calibration
// ---------------------------------------------------------------------------

#[test]
fn ebu_r128_stereo_1khz_calibration_across_standard_sample_rates() {
    for sample_rate in [44_100_u32, 48_000, 88_200, 96_000] {
        let frames = (sample_rate as usize) * 4; // 4.0 s (> 3.0 s short-term window)

        for target_lufs in [-23.0_f64, -18.0_f64] {
            let amp = db_to_linear(target_lufs);
            let buf = stereo_sine_buffer(sample_rate, frames, 1_000.0, amp, 0.0);
            let m = measure_ebu_r128_lufs(&buf);

            assert!(
                (f64::from(m.integrated_lufs) - target_lufs).abs() <= 0.2,
                "sr={sample_rate} target={target_lufs} LUFS: got integrated={} LUFS",
                m.integrated_lufs
            );
            assert!(
                (f64::from(m.short_term_max_lufs) - target_lufs).abs() <= 0.2,
                "sr={sample_rate} target={target_lufs} LUFS: got short_term_max={} LUFS",
                m.short_term_max_lufs
            );
        }
    }
}

#[test]
fn ebu_r128_absolute_and_relative_gating_exclude_silence_and_quiet_passages() {
    for sample_rate in [44_100_u32, 48_000] {
        let sr_usize = sample_rate as usize;
        let active_amp = db_to_linear(-18.0);
        // Quiet segment at -36 dBFS passes the -70 LUFS absolute gate, yet is excluded by the -10 LU relative gate.
        let quiet_amp = db_to_linear(-36.0);

        // 8 s active + 4 s silence + 4 s quiet + 8 s active (ungated average would be ~ -19.8 LUFS;
        // EBU R128 gated loudness stays within +/-0.2 LU of -18.0 LUFS).
        let seg_active = stereo_sine_buffer(sample_rate, sr_usize * 8, 1_000.0, active_amp, 0.0);
        let seg_quiet = stereo_sine_buffer(sample_rate, sr_usize * 4, 1_000.0, quiet_amp, 0.0);
        let silence = vec![0.0_f32; sr_usize * 4];

        let mut left = Vec::with_capacity(sr_usize * 24);
        let mut right = Vec::with_capacity(sr_usize * 24);
        left.extend_from_slice(&seg_active.left);
        right.extend_from_slice(&seg_active.right);
        left.extend_from_slice(&silence);
        right.extend_from_slice(&silence);
        left.extend_from_slice(&seg_quiet.left);
        right.extend_from_slice(&seg_quiet.right);
        left.extend_from_slice(&seg_active.left);
        right.extend_from_slice(&seg_active.right);

        let buf = OfflineRenderBuffer {
            sample_rate,
            left,
            right,
        };
        let m = measure_ebu_r128_lufs(&buf);

        assert!(
            (m.integrated_lufs - (-18.0)).abs() <= 0.2,
            "sr={sample_rate}: gated integrated LUFS should track active -18 LUFS segments, got {}",
            m.integrated_lufs
        );
        assert!(
            (m.short_term_max_lufs - (-18.0)).abs() <= 0.2,
            "sr={sample_rate}: 3s short-term max should track -18 LUFS active window, got {}",
            m.short_term_max_lufs
        );
    }
}

// ---------------------------------------------------------------------------
// 2. 4x Oversampled 48-Tap Polyphase FIR True-Peak Calibration
// ---------------------------------------------------------------------------

#[test]
fn true_peak_4x_detects_fs_over_4_45deg_intersample_peak() {
    let sample_rate = 48_000_u32;
    let frames = 2_048_usize;

    // Case A: fs/4 sine at 45 deg normalized so discrete samples hit +/- 1.0 (0.0 dBFS),
    // giving analytical continuous true peak = sqrt(2) = +3.0103 dBTP.
    let norm_buf = stereo_sine_buffer(
        sample_rate,
        frames,
        f64::from(sample_rate) / 4.0,
        std::f64::consts::SQRT_2,
        PI / 4.0,
    );
    let m_norm = measure_true_peak_4x(&norm_buf);
    assert!(
        m_norm.true_peak_dbtp > 0.0,
        "expected true peak > 0.0 dBTP, got {}",
        m_norm.true_peak_dbtp
    );
    assert!(
        (m_norm.true_peak_dbtp - 3.0103).abs() <= 0.2,
        "expected true peak within +/-0.2 dB of +3.01 dBTP, got {}",
        m_norm.true_peak_dbtp
    );

    // Case B: fs/4 sine at 45 deg with discrete samples scaled to +/- 0.95 (0 discrete clips!)
    // yet inter-sample true peak = 0.95 * sqrt(2) = 1.3435 (+2.56 dBTP > 0.0 dBTP).
    let unclipped_isp = stereo_sine_buffer(
        sample_rate,
        frames,
        f64::from(sample_rate) / 4.0,
        0.95 * std::f64::consts::SQRT_2,
        PI / 4.0,
    );
    let m_isp = measure_true_peak_4x(&unclipped_isp);
    assert_eq!(m_isp.clipped_samples, 0);
    assert!(m_isp.peak_dbfs < -0.4);
    assert!(
        (m_isp.true_peak_dbtp - (20.0 * (0.95 * std::f64::consts::SQRT_2).log10()) as f32).abs()
            <= 0.2,
        "expected inter-sample peak ~ +2.56 dBTP, got {}",
        m_isp.true_peak_dbtp
    );

    // Case C: fs/4 sine at 45 deg with 0 dBFS analytical peak (discrete samples <= 0.70711,
    // true peak ~ 0.0 dBTP > -0.3 dBTP warning threshold, 0 discrete clips).
    let unit_amp = stereo_sine_buffer(
        sample_rate,
        frames,
        f64::from(sample_rate) / 4.0,
        1.0,
        PI / 4.0,
    );
    let m_unit = measure_true_peak_4x(&unit_amp);
    assert_eq!(m_unit.clipped_samples, 0);
    assert!((m_unit.peak_dbfs - (-3.0103)).abs() <= 0.05);
    assert!(
        m_unit.true_peak_dbtp.abs() <= 0.2,
        "expected true peak ~ 0.0 dBTP, got {}",
        m_unit.true_peak_dbtp
    );
}

#[test]
fn true_peak_4x_clean_minus_3dbfs_sine_and_dc_unity_gain() {
    let buf = stereo_sine_buffer(48_000, 48_000, 1_000.0, db_to_linear(-3.0), 0.0);
    let m = measure_true_peak_4x(&buf);
    assert_eq!(m.clipped_samples, 0);
    assert!(
        m.true_peak_dbtp < TRUE_PEAK_WARNING_THRESHOLD_DBTP,
        "clean -3 dBFS sine must stay below -0.3 dBTP, got {}",
        m.true_peak_dbtp
    );
    assert!((m.true_peak_dbtp - (-3.0)).abs() <= 0.05);
    assert!((m.peak_dbfs - (-3.0)).abs() <= 0.05);
    assert!((m.rms_dbfs - (-6.0103)).abs() <= 0.05);

    // Constant DC at -6.0 dBFS verifies unity DC gain across all 4 polyphase branches.
    let dc_amp = db_to_linear(-6.0) as f32;
    let dc_buf = OfflineRenderBuffer {
        sample_rate: 48_000,
        left: vec![dc_amp; 256],
        right: vec![dc_amp; 256],
    };
    let m_dc = measure_true_peak_4x(&dc_buf);
    assert!((m_dc.true_peak_dbtp - (-6.0)).abs() <= 1.0e-3);
    assert_eq!(m_dc.clipped_samples, 0);
}

// ---------------------------------------------------------------------------
// 3. Iterative Radix-2 STFT/FFT Low-End Masking (40..=160 Hz)
// ---------------------------------------------------------------------------

#[test]
fn fft_low_end_masking_detects_dual_60hz_clash_and_rejects_non_clashes() {
    for sample_rate in [44_100_u32, 48_000] {
        let tempo = TempoMap::new(
            120.0,
            TimeSignature::new(4, 4).unwrap(),
            DEFAULT_PPQ,
            sample_rate,
        )
        .expect("valid tempo map");
        let frames = (sample_rate as usize) * 4; // 2 bars at 120 BPM (2.0 s/bar)

        let trk_kick = make_track("trk_kick", TrackKind::Midi);
        let trk_bass = make_track("trk_bass", TrackKind::Midi);
        let amp = db_to_linear(-12.0);

        let stem_a = stereo_sine_buffer(sample_rate, frames, 60.0, amp, 0.0);
        let stem_b = stereo_sine_buffer(sample_rate, frames, 60.0, amp, 0.35);

        let alerts = detect_fft_low_end_masking(
            &[Arc::clone(&trk_kick), Arc::clone(&trk_bass)],
            &[
                (trk_kick.id.clone(), stem_a.clone()),
                (trk_bass.id.clone(), stem_b.clone()),
            ],
            &tempo,
            0,
            1,
            3,
        )
        .expect("fft masking detection succeeds");

        assert_eq!(
            alerts.len(),
            1,
            "sr={sample_rate}: expected 1 masking alert for dual 60 Hz sines, got {alerts:?}"
        );
        let alert = &alerts[0];
        assert!(alert.band_hz.0 >= LOW_END_MASKING_MIN_HZ);
        assert!(alert.band_hz.1 <= LOW_END_MASKING_MAX_HZ);
        assert!(alert.band_hz.0 < alert.band_hz.1);
        assert_eq!(alert.bar_start, 1);
        assert_eq!(alert.bar_end, 3);
        let peak_hz = alert.peak_clash_hz.expect("peak_clash_hz populated");
        assert!(
            (peak_hz - 60.0).abs() <= 2.5,
            "sr={sample_rate}: expected peak_clash_hz near 60 Hz, got {peak_hz}"
        );
        assert!(
            alert.overlap_db.is_some_and(|db| db > -24.0 && db < -8.0),
            "sr={sample_rate}: unexpected overlap_db {:?}",
            alert.overlap_db
        );
        assert!(
            alert.suggestion.contains("HPF") || alert.suggestion.contains("sidechain"),
            "expected actionable remediation hint, got {}",
            alert.suggestion
        );

        // Zero false positives for dual 1 kHz sines (outside 40..=160 Hz).
        let hi_a = stereo_sine_buffer(sample_rate, frames, 1_000.0, amp, 0.0);
        let hi_b = stereo_sine_buffer(sample_rate, frames, 1_000.0, amp, 0.5);
        let hi_alerts = detect_fft_low_end_masking(
            &[Arc::clone(&trk_kick), Arc::clone(&trk_bass)],
            &[(trk_kick.id.clone(), hi_a), (trk_bass.id.clone(), hi_b)],
            &tempo,
            0,
            1,
            3,
        )
        .expect("1 kHz analysis succeeds");
        assert!(
            hi_alerts.is_empty(),
            "sr={sample_rate}: dual 1 kHz sines must not trigger low-end masking: {hi_alerts:?}"
        );

        // Zero false positives for non-overlapping low-end frequencies (50 Hz vs 150 Hz).
        let sep_a = stereo_sine_buffer(sample_rate, frames, 50.0, amp, 0.0);
        let sep_b = stereo_sine_buffer(sample_rate, frames, 150.0, amp, 0.0);
        let sep_alerts = detect_fft_low_end_masking(
            &[Arc::clone(&trk_kick), Arc::clone(&trk_bass)],
            &[(trk_kick.id.clone(), sep_a), (trk_bass.id.clone(), sep_b)],
            &tempo,
            0,
            1,
            3,
        )
        .expect("separated low-end analysis succeeds");
        assert!(
            sep_alerts.is_empty(),
            "sr={sample_rate}: 50 Hz vs 150 Hz must not trigger same-bin masking: {sep_alerts:?}"
        );

        // Zero false positives when one track has hpf_hz >= 110.0.
        let mut hpf_bass = (*trk_bass).clone();
        hpf_bass.hpf_hz = Some(110.0);
        let hpf_alerts = detect_fft_low_end_masking(
            &[Arc::clone(&trk_kick), Arc::new(hpf_bass)],
            &[
                (trk_kick.id.clone(), stem_a.clone()),
                (trk_bass.id.clone(), stem_b.clone()),
            ],
            &tempo,
            0,
            1,
            3,
        )
        .expect("HPF carved analysis succeeds");
        assert!(
            hpf_alerts.is_empty(),
            "sr={sample_rate}: track with hpf_hz >= 110 Hz must skip masking"
        );

        // Zero false positives when pair has active ducking sidechain (amount_db <= -1.0) in either direction.
        let mut sc_bass = (*trk_bass).clone();
        sc_bass.sidechain = Some(SidechainRoute::new(trk_kick.id.clone(), -4.0, 120.0).unwrap());
        let sc_alerts = detect_fft_low_end_masking(
            &[Arc::clone(&trk_kick), Arc::new(sc_bass)],
            &[
                (trk_kick.id.clone(), stem_a.clone()),
                (trk_bass.id.clone(), stem_b.clone()),
            ],
            &tempo,
            0,
            1,
            3,
        )
        .expect("sidechain mitigated analysis succeeds");
        assert!(
            sc_alerts.is_empty(),
            "sr={sample_rate}: active sidechain ducking must suppress masking alert"
        );

        // Zero false positives for muted track or TrackKind::Bus.
        let mut muted_bass = (*trk_bass).clone();
        muted_bass.mute = true;
        let muted_alerts = detect_fft_low_end_masking(
            &[Arc::clone(&trk_kick), Arc::new(muted_bass)],
            &[
                (trk_kick.id.clone(), stem_a.clone()),
                (trk_bass.id.clone(), stem_b.clone()),
            ],
            &tempo,
            0,
            1,
            3,
        )
        .expect("muted track analysis succeeds");
        assert!(muted_alerts.is_empty());

        let bus_track = make_track("trk_bus", TrackKind::Bus);
        let bus_alerts = detect_fft_low_end_masking(
            &[Arc::clone(&trk_kick), Arc::clone(&bus_track)],
            &[
                (trk_kick.id.clone(), stem_a),
                (bus_track.id.clone(), stem_b),
            ],
            &tempo,
            0,
            1,
            3,
        )
        .expect("bus track analysis succeeds");
        assert!(bus_alerts.is_empty());
    }
}

#[test]
fn fft_low_end_masking_tracks_exact_clashing_bar_span_and_short_bars() {
    let sample_rate = 48_000_u32;
    let tempo = TempoMap::new(
        120.0,
        TimeSignature::new(4, 4).unwrap(),
        DEFAULT_PPQ,
        sample_rate,
    )
    .unwrap();
    let bar_frames = (sample_rate as usize) * 2; // 1 bar = 2.0 s at 120 BPM
    let total_frames = bar_frames * 4; // bars 1..5

    let trk_a = make_track("trk_a", TrackKind::Midi);
    let trk_b = make_track("trk_b", TrackKind::Midi);
    let amp = db_to_linear(-10.0);

    // Clash only during bars 2 and 3 (indices [bar_frames .. 3*bar_frames]).
    let mut buf_a = OfflineRenderBuffer {
        sample_rate,
        left: vec![0.0; total_frames],
        right: vec![0.0; total_frames],
    };
    let mut buf_b = OfflineRenderBuffer {
        sample_rate,
        left: vec![0.0; total_frames],
        right: vec![0.0; total_frames],
    };
    let sr = f64::from(sample_rate);
    for i in bar_frames..(3 * bar_frames) {
        let s = (amp * (2.0 * PI * 75.0 * (i as f64) / sr).sin()) as f32;
        buf_a.left[i] = s;
        buf_a.right[i] = s;
        buf_b.left[i] = s;
        buf_b.right[i] = s;
    }

    let alerts = detect_fft_low_end_masking(
        &[Arc::clone(&trk_a), Arc::clone(&trk_b)],
        &[(trk_a.id.clone(), buf_a), (trk_b.id.clone(), buf_b)],
        &tempo,
        0,
        1,
        5,
    )
    .expect("bar span analysis succeeds");
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].bar_start, 2);
    assert_eq!(alerts[0].bar_end, 4);

    // Short partial bar (< 4096 samples) zero-pads safely without panicking.
    let short_a = stereo_sine_buffer(sample_rate, 1_024, 60.0, amp, 0.0);
    let short_b = stereo_sine_buffer(sample_rate, 1_024, 60.0, amp, 0.0);
    let short_alerts = detect_fft_low_end_masking(
        &[trk_a.clone(), trk_b.clone()],
        &[(trk_a.id.clone(), short_a), (trk_b.id.clone(), short_b)],
        &tempo,
        0,
        1,
        2,
    )
    .expect("short buffer zero-pad succeeds");
    assert!(short_alerts.len() <= 1);
}

// ---------------------------------------------------------------------------
// 4. Edge Cases: Empty, Silence, Short (< 400 ms), NaN/Inf, & Error Paths
// ---------------------------------------------------------------------------

#[test]
fn edge_cases_empty_silence_short_and_nan_inf_produce_finite_clamped_results() {
    let empty = OfflineRenderBuffer {
        sample_rate: 48_000,
        left: Vec::new(),
        right: Vec::new(),
    };
    let l_empty = measure_ebu_r128_lufs(&empty);
    let tp_empty = measure_true_peak_4x(&empty);
    assert_eq!(l_empty.integrated_lufs, SILENCE_FLOOR_DB);
    assert_eq!(l_empty.short_term_max_lufs, SILENCE_FLOOR_DB);
    assert_eq!(tp_empty.true_peak_dbtp, SILENCE_FLOOR_DB);
    assert_eq!(tp_empty.peak_dbfs, SILENCE_FLOOR_DB);
    assert_eq!(tp_empty.rms_dbfs, SILENCE_FLOOR_DB);
    assert_eq!(tp_empty.clipped_samples, 0);

    let silence = OfflineRenderBuffer {
        sample_rate: 48_000,
        left: vec![0.0; 48_000],
        right: vec![0.0; 48_000],
    };
    let l_sil = measure_ebu_r128_lufs(&silence);
    let tp_sil = measure_true_peak_4x(&silence);
    assert_eq!(l_sil.integrated_lufs, SILENCE_FLOOR_DB);
    assert_eq!(tp_sil.true_peak_dbtp, SILENCE_FLOOR_DB);
    assert_eq!(tp_sil.clipped_samples, 0);

    // Short buffer (< 400 ms) fallback to ungated mean energy.
    let short = stereo_sine_buffer(48_000, 4_800, 1_000.0, db_to_linear(-20.0), 0.0); // 100 ms
    let l_short = measure_ebu_r128_lufs(&short);
    assert!(l_short.integrated_lufs.is_finite());
    assert!((l_short.integrated_lufs - (-20.0)).abs() <= 0.5);
    assert!((l_short.short_term_max_lufs - l_short.integrated_lufs).abs() <= 1e-4);

    // Single-sample buffer.
    let one_sample = OfflineRenderBuffer {
        sample_rate: 48_000,
        left: vec![0.5],
        right: vec![0.5],
    };
    let tp_one = measure_true_peak_4x(&one_sample);
    assert!(tp_one.true_peak_dbtp.is_finite());
    assert!((tp_one.peak_dbfs - (-6.0206)).abs() <= 0.05);

    // NaN / +Inf / -Inf injection is sanitized to 0.0 with zero panics and zero false clips.
    let poison = OfflineRenderBuffer {
        sample_rate: 48_000,
        left: vec![f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 0.25, -0.25],
        right: vec![f32::NEG_INFINITY, 0.25, f32::NAN, f32::INFINITY, 0.0],
    };
    let l_poison = measure_ebu_r128_lufs(&poison);
    let tp_poison = measure_true_peak_4x(&poison);
    assert!(l_poison.integrated_lufs.is_finite());
    assert!(l_poison.short_term_max_lufs.is_finite());
    assert!(tp_poison.true_peak_dbtp.is_finite());
    assert!(tp_poison.peak_dbfs.is_finite());
    assert!(tp_poison.rms_dbfs.is_finite());
    assert_eq!(tp_poison.clipped_samples, 0);
}

#[test]
fn analyze_bounce_rejects_invalid_inputs_with_typed_errors() {
    let tempo = TempoMap::new(
        120.0,
        TimeSignature::new(4, 4).unwrap(),
        DEFAULT_PPQ,
        48_000,
    )
    .unwrap();
    let valid_buf = OfflineRenderBuffer {
        sample_rate: 48_000,
        left: vec![0.0; 128],
        right: vec![0.0; 128],
    };

    assert!(matches!(
        analyze_bounce(&valid_buf, &[], None, &tempo, 0, 0, 2, false),
        Err(AnalysisError::InvalidBarRange {
            bar_start: 0,
            bar_end: 2
        })
    ));
    assert!(matches!(
        analyze_bounce(&valid_buf, &[], None, &tempo, 0, 3, 3, false),
        Err(AnalysisError::InvalidBarRange {
            bar_start: 3,
            bar_end: 3
        })
    ));

    let bad_sr = OfflineRenderBuffer {
        sample_rate: 0,
        left: vec![0.0; 16],
        right: vec![0.0; 16],
    };
    assert!(matches!(
        analyze_bounce(&bad_sr, &[], None, &tempo, 0, 1, 2, false),
        Err(AnalysisError::InvalidSampleRate(0))
    ));

    let mismatched_ch = OfflineRenderBuffer {
        sample_rate: 48_000,
        left: vec![0.0; 16],
        right: vec![0.0; 15],
    };
    assert!(matches!(
        analyze_bounce(&mismatched_ch, &[], None, &tempo, 0, 1, 2, false),
        Err(AnalysisError::ChannelLengthMismatch {
            left: 16,
            right: 15
        })
    ));
}

// ---------------------------------------------------------------------------
// 5. Full `analyze_bounce` & Prioritized `build_sieve_acoustic_alerts`
// ---------------------------------------------------------------------------

#[test]
fn analyze_bounce_and_sieve_alerts_follow_deterministic_priority_order() {
    let sample_rate = 48_000_u32;
    let tempo = TempoMap::new(
        120.0,
        TimeSignature::new(4, 4).unwrap(),
        DEFAULT_PPQ,
        sample_rate,
    )
    .unwrap();
    let frames = (sample_rate as usize) * 4;

    let trk_kick = make_track("trk_kick", TrackKind::Midi);
    let trk_bass = make_track("trk_bass", TrackKind::Midi);

    // Hot clipping kick (+1.2 linear) + bass at 60 Hz -> master clips, kick clips, and 60 Hz masks.
    let kick_stem = stereo_sine_buffer(sample_rate, frames, 60.0, 1.15, 0.0);
    let bass_stem = stereo_sine_buffer(sample_rate, frames, 60.0, db_to_linear(-10.0), 0.1);
    let master_left: Vec<f32> = kick_stem
        .left
        .iter()
        .zip(&bass_stem.left)
        .map(|(a, b)| a + b)
        .collect();
    let master_right: Vec<f32> = kick_stem
        .right
        .iter()
        .zip(&bass_stem.right)
        .map(|(a, b)| a + b)
        .collect();
    let master = OfflineRenderBuffer {
        sample_rate,
        left: master_left,
        right: master_right,
    };

    let report = analyze_bounce(
        &master,
        &[Arc::clone(&trk_kick), Arc::clone(&trk_bass)],
        Some(&[
            (trk_kick.id.clone(), kick_stem),
            (trk_bass.id.clone(), bass_stem),
        ]),
        &tempo,
        0,
        1,
        3,
        true,
    )
    .expect("analyze_bounce succeeds");

    assert!(report.has_peak_warning());
    assert!(report.clipped_samples > 0);
    assert!(report.has_low_end_masking());
    assert_eq!(report.track_peaks_db.len(), 2);
    assert!(report.track_peaks_db[0].true_peak_dbtp.is_some());
    assert!(report.clipping_track_ids().contains(&trk_kick.id));
    assert!(report.masking_track_ids().contains(&trk_kick.id));
    assert!(report.masking_track_ids().contains(&trk_bass.id));

    let alerts = build_sieve_acoustic_alerts(&report);
    assert!(alerts.len() >= 3);
    assert_eq!(alerts[0].kind, "master_clipping");
    assert_eq!(alerts[1].kind, "track_clipping");
    assert_eq!(alerts[1].tracks, vec![trk_kick.id.clone()]);
    assert_eq!(alerts[2].kind, "low_end_masking");
    assert_eq!(
        alerts[2].tracks,
        vec![trk_kick.id.clone(), trk_bass.id.clone()]
    );
    assert!(alerts[2].band_hz.is_some());
    assert_eq!(alerts[2].bars, Some((1, 3)));
    for alert in &alerts {
        assert!(alert.validate().is_ok());
    }
}

#[test]
fn sieve_alerts_order_master_true_peak_then_clip_then_masking_then_hot_and_silent() {
    let trk_clip = TrackId::new("trk_clip").unwrap();
    let trk_hot = TrackId::new("trk_hot").unwrap();
    let trk_silent = TrackId::new("trk_silent").unwrap();
    let trk_bass = TrackId::new("trk_bass").unwrap();

    let report = AcousticReport::new(
        1,
        5,
        -12.5,
        -10.0,
        -0.1, // > -0.3 dBTP, 0 clips -> "master_true_peak"
        0,
        vec![
            TrackPeakMetric::new_detailed(trk_hot.clone(), -1.0, -8.0, Some(-0.9), 0).unwrap(),
            TrackPeakMetric::new_detailed(trk_silent.clone(), -120.0, -120.0, Some(-120.0), 0)
                .unwrap(),
            TrackPeakMetric::new_detailed(trk_clip.clone(), -0.1, -6.0, Some(0.4), 0).unwrap(),
        ],
        vec![
            LowEndMaskingAlert::new(
                trk_hot.clone(),
                trk_bass.clone(),
                (50, 90),
                1,
                5,
                "HPF @ 120Hz on trk_bass",
            )
            .unwrap()
            .with_spectral_details(Some(65.0), Some(-14.0))
            .unwrap(),
        ],
    )
    .unwrap();

    let alerts = build_sieve_acoustic_alerts(&report);
    let kinds: Vec<&str> = alerts.iter().map(|a| a.kind.as_str()).collect();
    assert_eq!(
        kinds,
        vec![
            "master_true_peak",
            "track_clipping",
            "low_end_masking",
            "hot_track",
            "silent_track",
        ]
    );
    for alert in &alerts {
        assert!(alert.validate().is_ok());
    }

    // Clean balanced report yields zero alerts.
    let clean = AcousticReport::new(
        1,
        5,
        -14.0,
        -12.5,
        -1.2,
        0,
        vec![TrackPeakMetric::new_detailed(trk_bass, -6.0, -14.0, Some(-5.8), 0).unwrap()],
        Vec::new(),
    )
    .unwrap();
    assert!(build_sieve_acoustic_alerts(&clean).is_empty());
}
