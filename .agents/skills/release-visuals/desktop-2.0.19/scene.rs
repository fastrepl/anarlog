fn newsletter(
    cx: &mut HeadlessAppContext,
    window: WindowHandle<ApplicationView>,
    runtime: &RuntimeHandle,
    _profile: &std::path::Path,
    out: &std::path::Path,
) {
    seed(runtime, out);
    settle(cx);
    zoom_window(cx, window.into(), size(px(510.), px(600.)), 1.);
    open(cx, window, Route::Home);
    pointer(cx, window, 20., 390.);
    capture(cx, window, out, "calendar");
    for i in 1..=8 {
        scroll(cx, window, -70.);
        capture(cx, window, out, &format!("scroll-{i}"));
    }
    click(cx, window, 445., 74.);
    pointer(cx, window, 20., 390.);
    capture(cx, window, out, "returned");
    zoom_window(cx, window.into(), size(px(655.), px(600.)), 1.);
    open(cx, window, Route::Settings("meetings".into()));
    capture(cx, window, out, "meetings");
    click(cx, window, 540., 92.);
    capture(cx, window, out, "sharing");
    pointer(cx, window, 535., 162.);
    capture(cx, window, out, "hover");
    click(cx, window, 540., 92.);
    capture(cx, window, out, "close");
}
