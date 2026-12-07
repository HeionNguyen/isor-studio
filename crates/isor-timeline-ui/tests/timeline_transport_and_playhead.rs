use std::sync::Arc;

use gpui::prelude::*;
use gpui::{
    Context, Entity, Modifiers, Render, SharedString, Subscription, Task, TestAppContext,
    VisualTestContext, Window, div, px, size,
};
use isor_core::{
    BarBeat, DEFAULT_PPQ, DEFAULT_SAMPLE_RATE, SectionId, TempoMap, TempoPoint, Tick,
    TimeSignature, TrackId,
};
use isor_protocol::{
    BackendEvent, LoopRange, MockStudioBackend, ProjectCommand, SessionViewSnapshot, SongSection,
    StudioBackendHandle, TrackKind, TrackSnapshot,
};
use isor_timeline_ui::{
    MidiClipLane, PlayheadPaintProbe, SongBlockRuler, build_transport_tempo_map,
    format_bar_beat_tick, format_dual_playhead_clock, format_wall_clock_ms,
    loop_horizontal_bounds_px, playhead_x_px, project_playhead, section_horizontal_bounds_px,
    toggle_or_init_loop_range,
};

struct PlayheadHarnessView {
    backend: Arc<MockStudioBackend>,
    snapshot: SessionViewSnapshot,
    tempo_map: Arc<TempoMap>,
    probe: Arc<PlayheadPaintProbe>,
    pixels_per_bar: f32,
    render_count: usize,
    _event_task: Task<()>,
    _unused_sub: Option<Subscription>,
}

impl PlayheadHarnessView {
    fn new(
        backend: Arc<MockStudioBackend>,
        snapshot: SessionViewSnapshot,
        tempo_map: Arc<TempoMap>,
        probe: Arc<PlayheadPaintProbe>,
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
            snapshot,
            tempo_map,
            probe,
            pixels_per_bar: 60.0,
            render_count: 0,
            _event_task: event_task,
            _unused_sub: None,
        }
    }
}

impl Render for PlayheadHarnessView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_count += 1;

        let ppb = self.pixels_per_bar;
        let ts = self.snapshot.transport.time_signature;
        let ppq = self.snapshot.transport.ppq;
        let is_playing = self.snapshot.transport.is_playing;

        let ruler = SongBlockRuler::new(
            "harness-ruler",
            Arc::clone(&self.snapshot.sections),
            32,
            ppb,
        )
        .loop_range(self.snapshot.transport.loop_range)
        .on_loop_change(cx.listener(|this, next_loop: &Option<LoopRange>, _, _| {
            let _ = this
                .backend
                .send_command(ProjectCommand::SetLoopRange(*next_loop));
        }));

        let lane = if let Some(track) = self.snapshot.tracks.first() {
            div()
                .h(px(56.0))
                .w_full()
                .flex()
                .flex_row()
                .child(div().w(px(200.0)).h_full())
                .child(
                    MidiClipLane::new(
                        SharedString::from(format!("harness-lane-{}", track.id)),
                        Arc::clone(track),
                        ts,
                        ppq,
                        32,
                        ppb,
                    )
                    .bpm(self.snapshot.transport.bpm)
                    .is_playing(is_playing)
                    .tempo_map(Arc::clone(&self.tempo_map))
                    .telemetry(self.backend.telemetry())
                    .playhead_probe(Arc::clone(&self.probe)),
                )
        } else {
            div()
        };

        div()
            .w(px(1000.0))
            .h(px(200.0))
            .flex()
            .flex_col()
            .child(ruler)
            .child(lane)
    }
}

#[test]
fn playhead_projection_and_dual_clock_across_tempo_and_meter_points() {
    let ts_4_4 = TimeSignature::COMMON_4_4;
    let ts_3_4 = TimeSignature::new(3, 4).unwrap_or_else(|e| panic!("{e}"));
    let ts_6_8 = TimeSignature::new(6, 8).unwrap_or_else(|e| panic!("{e}"));

    // Bar 1..5: 4/4 @ 120 BPM -> 3840 ticks/bar, 2.0s/bar -> 4 bars = 15,360 ticks = 8.0s
    // Bar 5..9: 3/4 @ 180 BPM -> 2880 ticks/bar, 1.0s/bar -> 4 bars = 11,520 ticks = 4.0s
    // Bar 9.. : 6/8 @ 90 BPM  -> 2880 ticks/bar (start tick = 26,880, start time = 12.0s)
    let tempo_map = TempoMap::from_points(
        DEFAULT_PPQ,
        DEFAULT_SAMPLE_RATE,
        vec![
            TempoPoint {
                tick: Tick::new(0),
                bar: 1,
                bpm: 120.0,
                time_signature: ts_4_4,
            },
            TempoPoint {
                tick: Tick::new(15_360),
                bar: 5,
                bpm: 180.0,
                time_signature: ts_3_4,
            },
            TempoPoint {
                tick: Tick::new(26_880),
                bar: 9,
                bpm: 90.0,
                time_signature: ts_6_8,
            },
        ],
    )
    .unwrap_or_else(|e| panic!("{e}"));

    let ppb = 60.0_f32;

    // 1. Session start (0 samples -> 001.1.000, 00:00.000, x = 0.0px)
    let p0 = project_playhead(0, DEFAULT_SAMPLE_RATE, &tempo_map, ppb);
    assert_eq!(p0.bar_beat, BarBeat::new(1, 1, 0));
    assert_eq!(format_bar_beat_tick(p0.bar_beat), "001.1.000");
    assert_eq!(format_wall_clock_ms(0, DEFAULT_SAMPLE_RATE), "00:00.000");
    assert!((p0.x_px - 0.0).abs() < 1e-4);

    // 2. 1.0s in 4/4 @ 120 BPM = Beat 3 of Bar 1 (halfway across Bar 1 -> 30.0px)
    let p_beat3 = project_playhead(48_000, DEFAULT_SAMPLE_RATE, &tempo_map, ppb);
    assert_eq!(p_beat3.bar_beat, BarBeat::new(1, 3, 0));
    assert_eq!(
        format_dual_playhead_clock(48_000, DEFAULT_SAMPLE_RATE, &tempo_map),
        ("001.3.000".to_owned(), "00:01.000".to_owned())
    );
    assert!((p_beat3.x_px - 30.0).abs() < 1e-4);

    // 3. 8.0s = Bar 5.1.000 (exact start of Verse section at bar 5 -> 240.0px)
    let verse_sec = SongSection::new(
        SectionId::new("sec_verse").unwrap_or_else(|e| panic!("{e}")),
        "Verse",
        5,
        4,
        "#34d399",
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let (verse_left_px, _) = section_horizontal_bounds_px(&verse_sec, ppb);
    let p_bar5 = project_playhead(384_000, DEFAULT_SAMPLE_RATE, &tempo_map, ppb);
    assert_eq!(p_bar5.bar_beat, BarBeat::new(5, 1, 0));
    assert_eq!(
        format_dual_playhead_clock(384_000, DEFAULT_SAMPLE_RATE, &tempo_map),
        ("005.1.000".to_owned(), "00:08.000".to_owned())
    );
    assert!((p_bar5.x_px - verse_left_px).abs() < 1e-4);

    // 4. 8.5s = halfway through 3/4 Bar 5 (1.5 beats -> Beat 2, sub-tick 480 -> x = 4.5 * 60 = 270.0px)
    let p_bar5_mid = project_playhead(384_000 + 24_000, DEFAULT_SAMPLE_RATE, &tempo_map, ppb);
    assert_eq!(p_bar5_mid.bar_beat, BarBeat::new(5, 2, 480));
    assert_eq!(
        format_dual_playhead_clock(384_000 + 24_000, DEFAULT_SAMPLE_RATE, &tempo_map),
        ("005.2.480".to_owned(), "00:08.500".to_owned())
    );
    assert!((p_bar5_mid.x_px - 270.0).abs() < 1e-4);

    // 5. 12.0s at 96kHz hardware sample rate (1,152,000 samples) -> Bar 9.1.000 in 6/8 -> x = 480.0px
    assert_eq!(
        format_dual_playhead_clock(1_152_000, 96_000, &tempo_map),
        ("009.1.000".to_owned(), "00:12.000".to_owned())
    );
    assert!((playhead_x_px(1_152_000, 96_000, &tempo_map, ppb) - 480.0).abs() < 1e-4);

    // 6. Millisecond rounding rollovers (never 00:00.1000 or 00:60.000)
    assert_eq!(format_wall_clock_ms(47_999, 48_000), "00:01.000");
    assert_eq!(
        format_wall_clock_ms(59 * 48_000 + 47_999, 48_000),
        "01:00.000"
    );

    // 7. LoopRange horizontal bounds & toggle/init helper
    let lr = LoopRange::new(5, 9, true).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(loop_horizontal_bounds_px(lr, ppb), (240.0, 240.0));
    assert_eq!(
        toggle_or_init_loop_range(None, std::slice::from_ref(&verse_sec)),
        LoopRange::new(5, 9, true).ok()
    );
    assert_eq!(
        toggle_or_init_loop_range(None, &[]),
        LoopRange::new(1, 5, true).ok()
    );
    assert_eq!(
        toggle_or_init_loop_range(Some(lr), std::slice::from_ref(&verse_sec)),
        LoopRange::new(5, 9, false).ok()
    );
}

#[gpui::test]
fn ruler_loop_bracket_and_120hz_playhead_paint_without_entity_rerender(cx: &mut TestAppContext) {
    let mut snap = SessionViewSnapshot::default();
    snap.transport.bpm = 120.0;
    snap.transport.time_signature = TimeSignature::COMMON_4_4;
    snap.transport.ppq = DEFAULT_PPQ;

    let sec_intro = SongSection::new(
        SectionId::new("sec_intro").unwrap_or_else(|e| panic!("{e}")),
        "Intro",
        1,
        4,
        "#4ea1ff",
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let sec_verse = SongSection::new(
        SectionId::new("sec_verse").unwrap_or_else(|e| panic!("{e}")),
        "Verse",
        5,
        8,
        "#34d399",
    )
    .unwrap_or_else(|e| panic!("{e}"));
    snap.sections = Arc::from([sec_intro, sec_verse]);

    let track = TrackSnapshot::new(
        TrackId::new("trk_1").unwrap_or_else(|e| panic!("{e}")),
        "Keys",
        TrackKind::Midi,
    )
    .unwrap_or_else(|e| panic!("{e}"));
    snap.tracks = Arc::from([Arc::new(track)]);

    let tempo_map = Arc::new(build_transport_tempo_map(
        120.0,
        TimeSignature::COMMON_4_4,
        DEFAULT_PPQ,
        DEFAULT_SAMPLE_RATE,
    ));
    let probe = Arc::new(PlayheadPaintProbe::new());
    let backend = Arc::new(MockStudioBackend::new(snap.clone()));

    let (view, vcx): (Entity<PlayheadHarnessView>, &mut VisualTestContext) =
        cx.add_window_view(|_window, cx| {
            PlayheadHarnessView::new(
                Arc::clone(&backend),
                snap,
                Arc::clone(&tempo_map),
                Arc::clone(&probe),
                cx,
            )
        });
    vcx.run_until_parked();

    // Initially loop_range is None -> no loop bracket rendered; playhead painted at x = 0.0 while stopped.
    assert!(vcx.debug_bounds("timeline-loop-bracket").is_none());
    assert!(probe.paint_count() >= 1);
    assert!((probe.last_x_px() - 0.0).abs() < 1e-4);
    assert!(!probe.last_requested_animation_frame());

    // Activate loop range [5..13) by clicking Verse section -> active bracket rendered across [240..720).
    let verse_bounds = vcx
        .debug_bounds("section-block-sec_verse")
        .unwrap_or_else(|| panic!("missing section-block-sec_verse"));
    let lane_bounds = vcx
        .debug_bounds("timeline-section-lane")
        .unwrap_or_else(|| panic!("missing timeline-section-lane"));
    vcx.simulate_click(verse_bounds.center(), Modifiers::none());
    vcx.run_until_parked();

    let bracket_bounds = vcx
        .debug_bounds("timeline-loop-bracket")
        .unwrap_or_else(|| panic!("missing timeline-loop-bracket"));
    assert!(vcx.debug_bounds("timeline-loop-bracket-active").is_some());
    assert!(
        (f32::from(bracket_bounds.origin.x) - f32::from(lane_bounds.origin.x) - 240.0).abs() < 1.0
    );
    assert!((f32::from(bracket_bounds.size.width) - 480.0).abs() < 1.0);

    // Click bracket directly to toggle enabled -> false; inactive bracket remains rendered across [240..720).
    vcx.simulate_click(bracket_bounds.center(), Modifiers::none());
    vcx.run_until_parked();
    assert_eq!(
        backend.snapshot().transport.loop_range,
        LoopRange::new(5, 13, false).ok()
    );
    assert!(vcx.debug_bounds("timeline-loop-bracket-inactive").is_some());

    // 1. Simulate 120 RT audio-buffer telemetry updates + run_until_parked:
    //    MUST produce ZERO Entity re-renders (zero cx.notify() wakeups!).
    let renders_before_telemetry = view.read_with(vcx, |v, _| v.render_count);
    for step in 1..=120_u64 {
        backend
            .mock_telemetry()
            .set_playhead_samples(step * 3_200); // 120 * 3,200 = 384,000 samples (Bar 5.1.000)
        backend.mock_telemetry().set_rt_playing(true);
    }
    vcx.run_until_parked();
    let renders_after_telemetry = view.read_with(vcx, |v, _| v.render_count);
    assert_eq!(
        renders_after_telemetry, renders_before_telemetry,
        "120 telemetry playhead updates must NOT emit cx.notify() or re-render PlayheadHarnessView"
    );

    // 2. Drive a window frame redraw: Element::paint polls the latest atomic playhead (384,000 -> 240.0px)
    //    and requests the next animation frame while active.
    let paints_before = probe.paint_count();
    vcx.simulate_resize(size(px(1010.0), px(200.0)));
    vcx.run_until_parked();
    assert!(probe.paint_count() > paints_before);
    assert_eq!(probe.last_playhead_samples(), 384_000);
    assert!((probe.last_x_px() - 240.0).abs() < 1e-3);
    assert!(probe.last_requested_animation_frame());

    // 3. When RT playback stops and transport is stopped, Element::paint stops requesting animation frames.
    let paints_before_stop = probe.paint_count();
    backend.mock_telemetry().set_rt_playing(false);
    vcx.simulate_resize(size(px(1000.0), px(200.0)));
    vcx.run_until_parked();
    assert!(probe.paint_count() > paints_before_stop);
    assert!(!probe.last_requested_animation_frame());
}
