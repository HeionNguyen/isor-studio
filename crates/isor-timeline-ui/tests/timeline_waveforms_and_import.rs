use std::path::PathBuf;
use std::sync::Arc;

use gpui::prelude::*;
use gpui::{
    Context, Entity, Modifiers, MouseButton, Render, SharedString, Task, TestAppContext,
    VisualTestContext, Window, div, px,
};
use isor_core::{
    AssetId, ClipId, DEFAULT_PPQ, DEFAULT_SAMPLE_RATE, TempoMap, Tick, TimeSignature, TrackId,
};
use isor_protocol::{
    AudioClipSnapshot, BackendEvent, ImportJob, JobId, MockStudioBackend, ProjectCommand,
    SessionViewSnapshot, StudioBackendHandle, TrackKind, TrackSnapshot, WaveformMipmap,
};
use isor_timeline_ui::{
    AudioClipLane, MidiClipLane, WaveformPaintProbe, audio_clip_horizontal_bounds_px,
    audio_clip_selector, filter_supported_media_paths, midi_clip_selector,
    waveform_element_selector,
};

struct WaveformTimelineHarness {
    backend: Arc<MockStudioBackend>,
    snapshot: SessionViewSnapshot,
    pixels_per_bar: f32,
    selected_track_id: Option<TrackId>,
    selected_clip_id: Option<ClipId>,
    use_unified_lane: bool,
    waveform_probe: Arc<WaveformPaintProbe>,
    _event_task: Task<()>,
}

impl WaveformTimelineHarness {
    fn new(
        backend: Arc<MockStudioBackend>,
        initial_snapshot: SessionViewSnapshot,
        waveform_probe: Arc<WaveformPaintProbe>,
        cx: &mut Context<Self>,
    ) -> Self {
        let rx = backend.subscribe_events();
        let event_task = cx.spawn(async move |weak_this, cx| {
            while let Ok(evt) = rx.recv().await {
                let ok = weak_this.update(cx, |this, cx| {
                    if let BackendEvent::SnapshotUpdated(next) = evt
                        && next.revision_id >= this.snapshot.revision_id
                    {
                        this.snapshot = next;
                        cx.notify();
                    }
                });
                if ok.is_err() {
                    break;
                }
            }
        });

        Self {
            backend,
            snapshot: initial_snapshot,
            pixels_per_bar: 96.0,
            selected_track_id: None,
            selected_clip_id: None,
            use_unified_lane: false,
            waveform_probe,
            _event_task: event_task,
        }
    }

    fn dispatch_import_bg(&self, job: ImportJob, cx: &mut Context<Self>) {
        let backend = Arc::clone(&self.backend);
        cx.background_executor()
            .spawn(async move {
                let _ = backend.send_command(ProjectCommand::ImportMedia(job));
            })
            .detach();
    }

    fn set_zoom(&mut self, pixels_per_bar: f32, cx: &mut Context<Self>) {
        self.pixels_per_bar = pixels_per_bar;
        cx.notify();
    }

    fn set_use_unified_lane(&mut self, unified: bool, cx: &mut Context<Self>) {
        self.use_unified_lane = unified;
        cx.notify();
    }
}

impl Render for WaveformTimelineHarness {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ppb = self.pixels_per_bar;
        let ts = self.snapshot.transport.time_signature;
        let ppq = self.snapshot.transport.ppq;
        let bpm = self.snapshot.transport.bpm;

        let mut rows = div().size_full().flex().flex_col().bg(gpui::rgb(0x0d0f13));

        for trk in self.snapshot.tracks.iter() {
            let is_trk_sel = self.selected_track_id.as_ref() == Some(&trk.id);
            let lane_row = if trk.kind == TrackKind::Audio && !self.use_unified_lane {
                div().h(px(64.0)).w_full().flex().flex_row().child(
                    AudioClipLane::new(
                        SharedString::from(format!("audio-lane-{}", trk.id)),
                        Arc::clone(trk),
                        ts,
                        ppq,
                        32,
                        ppb,
                    )
                    .bpm(bpm)
                    .track_selected(is_trk_sel)
                    .selected_clip_id(self.selected_clip_id.clone())
                    .telemetry(self.backend.telemetry())
                    .waveform_probe(Arc::clone(&self.waveform_probe))
                    .on_select_clip(cx.listener(
                        |this, (tid, cid): &(TrackId, ClipId), _, cx| {
                            this.selected_track_id = Some(tid.clone());
                            this.selected_clip_id = Some(cid.clone());
                            cx.notify();
                        },
                    )),
                )
            } else {
                div().h(px(64.0)).w_full().flex().flex_row().child(
                    MidiClipLane::new(
                        SharedString::from(format!("unified-lane-{}", trk.id)),
                        Arc::clone(trk),
                        ts,
                        ppq,
                        32,
                        ppb,
                    )
                    .bpm(bpm)
                    .track_selected(is_trk_sel)
                    .selected_clip_id(self.selected_clip_id.clone())
                    .telemetry(self.backend.telemetry())
                    .waveform_probe(Arc::clone(&self.waveform_probe))
                    .on_select_clip(cx.listener(
                        |this, (tid, cid): &(TrackId, ClipId), _, cx| {
                            this.selected_track_id = Some(tid.clone());
                            this.selected_clip_id = Some(cid.clone());
                            cx.notify();
                        },
                    )),
                )
            };
            rows = rows.child(lane_row);
        }

        rows
    }
}

fn fixture_audio_and_midi_snapshot() -> SessionViewSnapshot {
    let mut snap = SessionViewSnapshot::default();
    let audio_trk = TrackSnapshot::new(
        TrackId::new("trk_audio").expect("valid track id"),
        "Vocal Stem",
        TrackKind::Audio,
    )
    .expect("valid audio track");
    let midi_trk = TrackSnapshot::new(
        TrackId::new("trk_midi").expect("valid track id"),
        "Keys",
        TrackKind::Midi,
    )
    .expect("valid midi track");
    snap.tracks = Arc::from([Arc::new(audio_trk), Arc::new(midi_trk)]);
    snap
}

#[gpui::test]
fn waveform_mipmap_imports_and_adapts_across_zoom_scales(cx: &mut TestAppContext) {
    let initial = fixture_audio_and_midi_snapshot();
    let backend = Arc::new(MockStudioBackend::new(initial.clone()));
    let probe = Arc::new(WaveformPaintProbe::new());

    let (view, vcx): (Entity<WaveformTimelineHarness>, &mut VisualTestContext) = cx
        .add_window_view(|_window, cx| {
            WaveformTimelineHarness::new(Arc::clone(&backend), initial, Arc::clone(&probe), cx)
        });
    vcx.run_until_parked();

    let audio_job = ImportJob::new(
        JobId::new(1),
        PathBuf::from("/fixtures/vocal_hook.wav"),
        Some(TrackId::new("trk_audio").expect("valid track id")),
        Tick::ZERO,
    )
    .expect("valid audio import job");
    let midi_job = ImportJob::new(
        JobId::new(2),
        PathBuf::from("/fixtures/chords.mid"),
        Some(TrackId::new("trk_midi").expect("valid track id")),
        Tick::ZERO,
    )
    .expect("valid midi import job");

    view.update(vcx, |this, cx| {
        this.dispatch_import_bg(audio_job, cx);
        this.dispatch_import_bg(midi_job, cx);
    });
    vcx.run_until_parked();

    let (audio_clip_id, midi_clip_id) = view.read_with(vcx, |this, _| {
        let a_clip = this
            .snapshot
            .tracks
            .iter()
            .find(|t| t.id.as_str() == "trk_audio")
            .and_then(|t| t.audio_clips.first())
            .expect("audio clip imported");
        assert!(
            a_clip.waveform.is_some(),
            "imported audio clip must carry Arc<WaveformMipmap>"
        );
        let m_clip = this
            .snapshot
            .tracks
            .iter()
            .find(|t| t.id.as_str() == "trk_midi")
            .and_then(|t| t.clips.first())
            .expect("midi clip imported");
        (a_clip.id.clone(), m_clip.id.clone())
    });

    assert_eq!(
        audio_clip_selector(&TrackId::new("trk_audio").expect("tid"), &audio_clip_id,),
        "timeline-audio-clip-trk_audio-clip_audio_1"
    );
    assert_eq!(
        waveform_element_selector(&TrackId::new("trk_audio").expect("tid"), &audio_clip_id,),
        "timeline-waveform-trk_audio-clip_audio_1"
    );
    assert_eq!(
        midi_clip_selector(&TrackId::new("trk_midi").expect("tid"), &midi_clip_id,),
        "timeline-clip-trk_midi-clip_midi_2"
    );

    // Zoom scale 1: zoomed out (`24.0` px/bar -> coarsest mipmap level `4096`).
    view.update(vcx, |this, cx| this.set_zoom(24.0, cx));
    vcx.run_until_parked();
    let cols_24 = probe.last_columns_painted();
    let bucket_24 = probe.last_frames_per_bucket();
    let fpp_24 = probe.last_frames_per_pixel();
    assert!((18..=26).contains(&cols_24), "cols_24={cols_24}");
    assert_eq!(
        bucket_24, 4096,
        "expected 4096-frame mipmap at 24 px/bar (fpp={fpp_24})"
    );
    assert!(probe.last_max_peak() > 0.1);
    assert!(probe.last_max_rms() > 0.05);
    assert_eq!(probe.last_channel_count(), 2);

    // Zoom scale 2: medium (`96.0` px/bar -> finer mipmap level `256` or `1024`).
    view.update(vcx, |this, cx| this.set_zoom(96.0, cx));
    vcx.run_until_parked();
    let cols_96 = probe.last_columns_painted();
    let bucket_96 = probe.last_frames_per_bucket();
    let fpp_96 = probe.last_frames_per_pixel();
    assert!(
        cols_96 > cols_24,
        "cols_96={cols_96} must exceed cols_24={cols_24}"
    );
    assert!(
        bucket_96 < bucket_24,
        "mipmap must refine at 96 px/bar: bucket_96={bucket_96} < bucket_24={bucket_24} (fpp={fpp_96})"
    );

    // Zoom scale 3: zoomed in (`384.0` px/bar -> finest mipmap level `64` or `256`).
    view.update(vcx, |this, cx| this.set_zoom(384.0, cx));
    vcx.run_until_parked();
    let cols_384 = probe.last_columns_painted();
    let bucket_384 = probe.last_frames_per_bucket();
    assert!(
        cols_384 > cols_96,
        "cols_384={cols_384} must exceed cols_96={cols_96}"
    );
    assert!(
        bucket_384 <= bucket_96 && bucket_384 <= 256,
        "mipmap must refine at 384 px/bar: bucket_384={bucket_384}"
    );

    // Verify debug bounds for both audio clip card and waveform element, and click selection.
    let clip_bounds = vcx
        .debug_bounds("timeline-audio-clip-trk_audio-clip_audio_1")
        .expect("audio clip card bounds painted");
    let wf_bounds = vcx
        .debug_bounds("timeline-waveform-trk_audio-clip_audio_1")
        .expect("waveform element bounds painted");
    assert!(f32::from(clip_bounds.size.width) > 300.0);
    assert!(f32::from(wf_bounds.size.height) > 20.0);

    vcx.simulate_click(clip_bounds.center(), Modifiers::default());
    vcx.run_until_parked();
    let selected = view.read_with(vcx, |this, _| {
        (
            this.selected_track_id.clone(),
            this.selected_clip_id.clone(),
        )
    });
    assert_eq!(selected.0.as_ref().map(TrackId::as_str), Some("trk_audio"));
    assert_eq!(
        selected.1.as_ref().map(ClipId::as_str),
        Some("clip_audio_1")
    );

    // Verify unified MidiClipLane renders TrackKind::Audio audio clips with the same waveform probe.
    let paints_before_unified = probe.paint_count();
    view.update(vcx, |this, cx| this.set_use_unified_lane(true, cx));
    vcx.run_until_parked();
    assert!(
        probe.paint_count() > paints_before_unified,
        "unified MidiClipLane must paint TrackKind::Audio waveforms"
    );

    // Verify MIDI clip card bounds also rendered cleanly on the MIDI lane.
    assert!(
        vcx.debug_bounds("timeline-clip-trk_midi-clip_midi_2")
            .is_some(),
        "imported MIDI clip must render on MIDI lane"
    );
}

#[gpui::test]
fn waveform_handles_mono_fades_offset_and_missing_mipmap(cx: &mut TestAppContext) {
    let asset_id = AssetId::new(format!("sha256-{}", "a".repeat(64))).expect("valid asset id");
    let mono_samples: Vec<f32> = (0..48_000)
        .map(|i| ((i as f32) * 0.05).sin() * 0.8)
        .collect();
    let mono_wf = Arc::new(
        WaveformMipmap::from_planar_f32(asset_id.clone(), DEFAULT_SAMPLE_RATE, &mono_samples, None)
            .expect("valid mono mipmap"),
    );

    let clip_with_fades = AudioClipSnapshot::new(
        ClipId::new("clip_mono_1").expect("cid"),
        "Mono Bass",
        asset_id.clone(),
        Tick::ZERO,
        24_000,
        4_000,
        DEFAULT_SAMPLE_RATE,
        -3.0,
        2_000,
        2_000,
    )
    .expect("valid clip")
    .with_waveform(mono_wf);

    let clip_without_wf = AudioClipSnapshot::new(
        ClipId::new("clip_loading").expect("cid"),
        "Pending Decode",
        asset_id,
        Tick::new(3_840),
        48_000,
        0,
        DEFAULT_SAMPLE_RATE,
        0.0,
        0,
        0,
    )
    .expect("valid clip without waveform");

    let mut snap = SessionViewSnapshot::default();
    let mut audio_trk = TrackSnapshot::new(
        TrackId::new("trk_mono").expect("tid"),
        "Mono Bass",
        TrackKind::Audio,
    )
    .expect("valid track");
    audio_trk.audio_clips = Arc::from([Arc::new(clip_with_fades), Arc::new(clip_without_wf)]);
    snap.tracks = Arc::from([Arc::new(audio_trk)]);

    let backend = Arc::new(MockStudioBackend::new(snap.clone()));
    let probe = Arc::new(WaveformPaintProbe::new());

    let (_view, vcx): (Entity<WaveformTimelineHarness>, &mut VisualTestContext) = cx
        .add_window_view(|_window, cx| {
            WaveformTimelineHarness::new(Arc::clone(&backend), snap, Arc::clone(&probe), cx)
        });
    vcx.run_until_parked();

    assert!(probe.paint_count() >= 2);
    assert!(
        vcx.debug_bounds("timeline-audio-clip-trk_mono-clip_mono_1")
            .is_some()
    );
    assert!(
        vcx.debug_bounds("timeline-audio-clip-trk_mono-clip_loading")
            .is_some()
    );
    // Click on loading clip does not panic.
    let loading_bounds = vcx
        .debug_bounds("timeline-audio-clip-trk_mono-clip_loading")
        .expect("loading clip bounds");
    vcx.simulate_mouse_down(
        loading_bounds.center(),
        MouseButton::Left,
        Modifiers::default(),
    );
    vcx.simulate_mouse_up(
        loading_bounds.center(),
        MouseButton::Left,
        Modifiers::default(),
    );
    vcx.run_until_parked();
}

#[test]
fn filter_supported_media_paths_and_audio_clip_bounds_align_with_tempo_map() {
    let raw_paths = vec![
        PathBuf::from("/music/kick.wav"),
        PathBuf::from("/music/pad.FLAC"),
        PathBuf::from("/music/loop.mp3"),
        PathBuf::from("/music/chords.mid"),
        PathBuf::from("/music/melody.MIDI"),
        PathBuf::from("/music/readme.txt"),
        PathBuf::from("/music/cover.png"),
        PathBuf::from("/music/no_ext"),
    ];
    let filtered = filter_supported_media_paths(&raw_paths);
    assert_eq!(filtered.len(), 5);
    assert_eq!(filtered[0], PathBuf::from("/music/kick.wav"));
    assert_eq!(filtered[4], PathBuf::from("/music/melody.MIDI"));

    let tempo_map = TempoMap::new(
        120.0,
        TimeSignature::COMMON_4_4,
        DEFAULT_PPQ,
        DEFAULT_SAMPLE_RATE,
    )
    .expect("valid tempo map");
    let asset_id = AssetId::new(format!("sha256-{}", "b".repeat(64))).expect("valid asset id");
    // At 120 BPM, 4/4, 48kHz: 1 bar = 2.0s = 96,000 frames; bar 2 starts at tick 3840.
    let clip = AudioClipSnapshot::new(
        ClipId::new("clip_b2").expect("cid"),
        "Bar 2 Loop",
        asset_id,
        Tick::new(3_840),
        96_000,
        0,
        DEFAULT_SAMPLE_RATE,
        0.0,
        0,
        0,
    )
    .expect("valid clip");

    let (left_px, width_px) = audio_clip_horizontal_bounds_px(&clip, &tempo_map, 96.0);
    assert!((left_px - 96.0).abs() < 0.01, "left_px={left_px}");
    assert!((width_px - 96.0).abs() < 0.01, "width_px={width_px}");
}
