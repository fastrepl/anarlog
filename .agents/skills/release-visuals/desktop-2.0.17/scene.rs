fn newsletter(
    cx: &mut HeadlessAppContext,
    window: WindowHandle<ApplicationView>,
    runtime: &RuntimeHandle,
    _profile: &std::path::Path,
    out: &std::path::Path,
) {
    script(
        runtime,
        "INSERT INTO sessions (id,title) VALUES ('design','Cover review')",
    );
    zoom_window(cx, window.into(), size(px(655.), px(600.)), 1.);
    capture(cx, window, out, "new");
    open(cx, window, Route::Session(SessionId("design".into())));
    capture(cx, window, out, "record");
    set_live(
        cx,
        Some(LiveMeeting::new(
            SessionId("design".into()),
            SessionMode::Active,
        )),
    );
    capture(cx, window, out, "stop");
    set_live(cx, None);
    open(cx, window, Route::Settings("intelligence".into()));
    capture(cx, window, out, "intelligence");
    open(cx, window, Route::Settings("transcription".into()));
    capture(cx, window, out, "voice");
    click(cx, window, 580., 23.);
    capture(cx, window, out, "add");
    click(cx, window, 443., 508.);
    zoom_window(cx, window.into(), size(px(910.), px(600.)), 1.);
    cx.update(|cx| {
        window
            .update(cx, |root, _, cx| root.show_ready_update("2.0.17", cx))
            .unwrap()
    });
    pointer(cx, window, 600., 30.);
    capture(cx, window, out, "ready");
    let position = point(px(612.), px(560.));
    for event in [
        PlatformInput::MouseDown(MouseDownEvent {
            position,
            button: MouseButton::Left,
            click_count: 1,
            ..Default::default()
        }),
        PlatformInput::MouseUp(MouseUpEvent {
            position,
            button: MouseButton::Left,
            click_count: 1,
            ..Default::default()
        }),
    ] {
        cx.update_window(window.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            window.dispatch_event(event, cx);
        })
        .unwrap();
        cx.run_until_parked();
    }
    capture(cx, window, out, "three");
    settle(cx);
    capture(cx, window, out, "two");
    settle(cx);
    capture(cx, window, out, "one");
    click(cx, window, 612., 560.);
    capture(cx, window, out, "cancelled");
}
