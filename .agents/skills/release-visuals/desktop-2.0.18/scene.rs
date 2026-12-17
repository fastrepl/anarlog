fn newsletter(
    cx: &mut HeadlessAppContext,
    window: WindowHandle<ApplicationView>,
    runtime: &RuntimeHandle,
    _profile: &std::path::Path,
    out: &std::path::Path,
) {
    seed(runtime, out);
    settle(cx);
    open(cx, window, Route::Session(SessionId("s-offsite".into())));
    capture(cx, window, out, "versions");
    zoom_window(cx, window.into(), size(px(740.), px(940.)), 1.);
    for page in ["meetings", "profile", "shortcuts"] {
        open(cx, window, Route::Settings(page.into()));
        capture(cx, window, out, page);
    }
}
