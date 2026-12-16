fn newsletter(
    cx: &mut HeadlessAppContext,
    window: WindowHandle<ApplicationView>,
    runtime: &RuntimeHandle,
    profile: &std::path::Path,
    out: &std::path::Path,
) {
    use desktop_gpui::product::{
        account::{self, Account, Claims, User},
        cloud::calls::{AccountCloud, SyncBlock},
    };
    script(runtime, include_str!("sample.sql"));
    zoom_window(cx, window.into(), size(px(910.), px(600.)), 1.);
    capture(cx, window, out, "home");
    type_text(cx, window, &["ctrl-k"]);
    capture(cx, window, out, "search");
    for (key, name) in [("p", "p"), ("i", "pi"), ("p", "pip")] {
        write(cx, window, key);
        capture(cx, window, out, name);
    }
    type_text(cx, window, &["escape"]);
    let audio = profile.join("vault/sessions/sketch");
    std::fs::create_dir_all(&audio).unwrap();
    std::fs::write(audio.join("audio.wav"), wav(20)).unwrap();
    open(cx, window, Route::Session(SessionId("sketch".into())));
    click(cx, window, TRANSCRIPT_TAB_LIVE.0, TRANSCRIPT_TAB_LIVE.1);
    capture(cx, window, out, "audio");
    let fake = Arc::new(FakeCloud::default());
    fake.sync.lock().unwrap().block = Some(SyncBlock::SetupRequired);
    fake.set(
        "GET /sync/devices",
        serde_json::json!({"devices": [], "pendingDevices": []}),
    );
    cx.update(|cx| {
        cx.set_global(AccountCloud(fake));
        account::set(
            Account {
                user: Some(User {
                    id: "00000000-0000-0000-0000-000000000000".into(),
                    email: Some("sample@example.com".into()),
                    created_at: None,
                }),
                claims: Some(Claims {
                    entitlements: vec!["hyprnote_pro".into()],
                    subscription_status: Some("active".into()),
                    ..Claims::default()
                }),
                ..Account::default()
            },
            cx,
        );
    });
    open(cx, window, Route::Settings("sync".into()));
    cx.update(|cx| {
        window
            .update(cx, |root, _, cx| root.show_ready_update("2.0.16", cx))
            .unwrap()
    });
    pointer(cx, window, 600., 30.);
    capture(cx, window, out, "toast");
    click(cx, window, 867., 563.);
    capture(cx, window, out, "paused");
    pointer(cx, window, 686., 525.);
    capture(cx, window, out, "later");
    click(cx, window, 686., 525.);
    click(
        cx,
        window,
        DEVICE_APPROVAL_SYNC_SWITCH.0,
        DEVICE_APPROVAL_SYNC_SWITCH.1,
    );
    capture(cx, window, out, "setup");
}
