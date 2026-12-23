use std::{io::Write as _, sync::Arc, time::Duration};

use anlg_listener_core::LiveTranscriptSegment;
use anlg_transcript::{ChannelProfile, SegmentKey, SegmentWord};
use desktop_gpui::{
    meeting::{
        floating::{FloatingBar, FloatingEvent, container_size},
        live::{LiveMeeting, LiveState, SessionMode},
    },
    platform::windows::configure_floating_panel,
    ui::theme::{UiFonts, radius},
    workspace::assets::Assets,
    zoom::Zoom,
};
use desktop_runtime::SessionId;
use gpui::{
    AppContext, Bounds, WindowBackgroundAppearance, WindowBounds, WindowKind, WindowOptions, point,
    px,
};

#[path = "bar_probe.rs"]
mod probe;

const CAPTIONS: [(bool, i32, &str); 6] = [
    (true, 0, "How's the new onboarding flow?"),
    (false, 1, "It's ready for one last look, and setup takes half the time."),
    (false, 2, "Testing went really well too."),
    (true, 0, "Great, let's ship it Thursday. I'll share notes with everyone after this."),
    (false, 1, "Perfect, thank you!"),
    (false, 2, "See you then."),
];

fn meeting(still: bool) -> LiveMeeting {
    let mut meeting = LiveMeeting::new(SessionId("synthetic".into()), SessionMode::Active);
    meeting.warning = still.then(|| "Synthetic warning".into());
    meeting.amplitude = 0.35;
    meeting.segments = CAPTIONS
        .iter()
        .enumerate()
        .map(|(index, (mine, speaker, text))| {
            let start = index as i64 * 4000;
            Arc::new(LiveTranscriptSegment {
                id: format!("s{index}"),
                key: SegmentKey {
                    channel: if *mine {
                        ChannelProfile::DirectMic
                    } else {
                        ChannelProfile::RemoteParty
                    },
                    speaker_index: (!*mine).then_some(*speaker),
                    speaker_human_id: None,
                },
                start_ms: start,
                end_ms: start + 2500,
                text: (*text).into(),
                words: Vec::<SegmentWord>::new(),
            })
        })
        .collect::<Vec<_>>()
        .into();
    meeting
}

fn main() {
    let mut args = std::env::args().skip(1);
    let out = std::path::PathBuf::from(args.next().expect("output file"));
    let variant = args.next().expect("variant");
    let expanded = args.next().is_some();
    let zoom = Zoom::load(out.with_extension("zoom.json"));
    zoom.application().with_assets(Assets).run(move |cx| {
        cx.set_global(zoom);
        cx.set_global(desktop_gpui::i18n::LocaleState::default());
        desktop_gpui::i18n::set_locale("en", cx);
        UiFonts::init(cx);
        cx.set_corner_smoothing(radius::SMOOTHING);
        let live = LiveState::install(cx);
        live.update(cx, |state, cx| state.set(Some(meeting(variant == "still")), cx));
        let size = container_size(false, true);
        let display = cx.primary_display().expect("a display");
        let visible = display.visible_bounds();
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                point(
                    visible.center().x - size.width / 2.,
                    visible.bottom() - size.height - px(8.),
                ),
                size,
            ))),
            display_id: Some(display.id()),
            titlebar: None,
            focus: false,
            show: false,
            kind: WindowKind::PopUp,
            is_movable: true,
            is_resizable: false,
            is_minimizable: false,
            window_background: WindowBackgroundAppearance::Transparent,
            ..Default::default()
        };
        let mut log = std::fs::File::create(&out).expect("log file");
        let stops = std::rc::Rc::new(std::cell::Cell::new(0));
        let counted = stops.clone();
        let window = cx
            .open_window(options, |window, cx| {
                configure_floating_panel(window);
                probe::prepare(window, &variant);
                probe::watch(window, &out.with_extension("native.txt"));
                println!("{}", probe::tracking(window));
                window
                    .observe_window_appearance(|window, _| window.refresh())
                    .detach();
                let bar = cx.new(|cx| {
                    let mut bar = FloatingBar::new(live, cx);
                    bar.set_expanded(expanded, cx);
                    bar
                });
                cx.subscribe(&bar, move |_, event, _| {
                    let FloatingEvent::Stop = event;
                    counted.set(counted.get() + 1);
                })
                .detach();
                bar
            })
            .expect("the bar window");
        cx.activate(true);
        let mut maps =
            std::fs::File::create(out.with_extension("hits.txt")).expect("hit map file");
        cx.spawn(async move |cx| {
            let started = std::time::Instant::now();
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let map = cx
                    .update_window(window.into(), |_, window, _| probe::hits(window))
                    .expect("the bar window stays open");
                writeln!(maps, "{:.3}\n{map}", started.elapsed().as_secs_f32()).expect("hit map");
            }
        })
        .detach();
        cx.spawn(async move |cx| {
            let started = std::time::Instant::now();
            let mut last = String::new();
            loop {
                let state = cx
                    .update_window(window.into(), |_, window, _| probe::describe(window))
                    .expect("the bar window stays open");
                let state = format!("stops={} {state}", stops.get());
                if state != last {
                    writeln!(log, "{:.3} {state}", started.elapsed().as_secs_f32()).expect("log");
                    last = state;
                }
                cx.background_executor()
                    .timer(Duration::from_millis(8))
                    .await;
            }
        })
        .detach();
    });
}
