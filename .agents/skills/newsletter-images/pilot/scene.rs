fn newsletter(
    cx: &mut HeadlessAppContext,
    window: WindowHandle<ApplicationView>,
    runtime: &RuntimeHandle,
    profile: &std::path::Path,
    out: &std::path::Path,
) {
    use desktop_gpui::product::{
        account::{self, Account, Claims, User},
        cloud::{attachments, calls::AccountCloud},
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
    script(
        runtime,
        "INSERT INTO sessions (id, title) VALUES ('first', 'Design review'), ('next', 'Studio standup'), ('93434cc4-0077-47e1-9d57-520b19c839b2', 'Cover artwork')",
    );
    let first = SessionId("first".into());
    let next = SessionId("next".into());
    zoom_window(cx, window.into(), size(px(530.), px(600.)), 1.);
    open(cx, window, Route::Session(first.clone()));
    set_live(
        cx,
        Some(LiveMeeting::new(first.clone(), SessionMode::Active)),
    );
    capture(cx, window, out, "first");
    set_live(cx, Some(LiveMeeting::new(first, SessionMode::Finalizing)));
    capture(cx, window, out, "saving");
    open(cx, window, Route::Session(next.clone()));
    capture(cx, window, out, "record");
    set_live(cx, Some(LiveMeeting::new(next, SessionMode::Active)));
    capture(cx, window, out, "second");
    set_live(cx, None);
    let fake = Arc::new(FakeCloud::default());
    fake.sync.lock().unwrap().enabled = true;
    cx.update(|cx| {
        cx.set_global(AccountCloud(fake));
        attachments::set_cloud_sync_enabled(true, cx);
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
    let brief = profile.join("Print brief.txt");
    std::fs::write(
        &brief,
        "Sample print brief\n\nUse the warm colors for the cover and the darker blues for the endpapers. Compare the paper samples in daylight before choosing the final stock.",
    )
    .unwrap();
    let palette = profile.join("Cover palette.png");
    image::RgbImage::from_fn(850, 170, |x, _| {
        image::Rgb(
            [
                [255, 206, 123],
                [250, 145, 125],
                [187, 162, 231],
                [112, 123, 213],
                [75, 88, 138],
            ][x as usize / 170],
        )
    })
    .save(&palette)
    .unwrap();
    let files =
        desktop_gpui::editor::AttachmentService::new(runtime.clone(), profile.join("vault"));
    let proof = SessionId("93434cc4-0077-47e1-9d57-520b19c839b2".into());
    futures::executor::block_on(async {
        let mut content = Vec::new();
        for (kind, path) in [("image", palette), ("fileAttachment", brief)] {
            let file = files.import(proof.clone(), path).await.unwrap();
            let backup = file.backup.unwrap();
            assert!(
                files
                    .back_up_new_attachment(proof.clone(), backup.catalog_id)
                    .await
                    .unwrap()
            );
            if kind == "fileAttachment" {
                content.push(serde_json::json!({"type":"paragraph","content":[
                    {"type":"text","text":"Send the palette and brief to the print studio."}
                ]}));
            }
            content.push(serde_json::json!({"type":kind, "attrs":{
                "attachmentId":file.id, "name":file.name, "alt":file.name, "mimeType":file.mime, "size":file.size
            }}));
        }
        let body = serde_json::json!({"type":"doc","content":content}).to_string();
        let id = proof.0.to_string();
        runtime.submit(move |services| async move {
            sqlx::query("INSERT INTO session_documents (id, session_id, kind, body_format, body) VALUES (?1,?1,'note','prosemirror_json',?2)")
                .bind(id)
                .bind(body)
                .execute(services.db.pool()).await
                .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
            Ok(())
        }).unwrap().receive().await.unwrap();
    });
    open(cx, window, Route::Session(proof));
    pointer(cx, window, 400., 50.);
    capture(cx, window, out, "backup");
    zoom_window(cx, window.into(), size(px(910.), px(600.)), 1.);
    cx.update(|cx| {
        window
            .update(cx, |root, _, cx| root.show_ready_update("2.0.17", cx))
            .unwrap()
    });
    pointer(cx, window, 600., 30.);
    capture(cx, window, out, "toast");
    click(cx, window, 867., 563.);
    capture(cx, window, out, "paused");
    pointer(cx, window, 686., 525.);
    capture(cx, window, out, "later");
    click(cx, window, 686., 525.);
}
