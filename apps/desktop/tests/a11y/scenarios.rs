use desktop_gpui::workspace::navigation::Route;
use desktop_runtime::SessionId;
use gpui::Role;

use crate::{CAPTURE_TEST_LOCK, Harness};

fn pin_language(app: &Harness, locale: &str) {
    let value_json = serde_json::json!(locale).to_string();
    let reply = app
        .runtime
        .submit(move |services| async move {
            services
                .executor
                .execute(
                    "INSERT INTO app_settings (id, value_json, updated_at) VALUES ('ai_language', ?1, 'fixture')
                     ON CONFLICT(id) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at"
                        .into(),
                    vec![serde_json::json!(value_json)],
                )
                .await
                .map_err(|error| desktop_runtime::ServiceError::Failed(error.to_string().into()))?;
            Ok(())
        })
        .unwrap();
    futures::executor::block_on(reply.receive()).unwrap();
    app.app.update(|cx| {
        desktop_gpui::i18n::set_locale(locale, cx);
    });
    app.settle();
}

#[test]
fn note_editor_and_title_expose_their_text_and_caret() {
    let app = Harness::start();
    app.open(Route::Session(SessionId("s-sync".into())));
    let tree = app.tree();

    let title = tree.root().items(Role::TextInput)[0];
    assert_eq!(title.value(), Some("Weekly product sync"));
    assert_eq!(title.raw().placeholder(), Some("Untitled"));
    let more = tree.find(Role::Button, "More").raw().bounds().unwrap();
    assert!(title.raw().bounds().unwrap().y0 >= more.y1);
    tree.find(Role::Link, "Maya Chen");

    let editor = tree.root().items(Role::MultilineTextInput)[0];
    assert_eq!(editor.id, tree.focus, "{}", tree.outline());
    let text = editor.value().unwrap();
    assert!(text.starts_with("Agenda\nRelease status"), "{text}");
    let runs = editor.items(Role::TextRun);
    assert_eq!(runs[0].value(), Some("Agenda\n"));
    let korean = runs
        .iter()
        .find(|run| run.value().is_some_and(|value| value.contains("한글")))
        .unwrap();
    let characters = korean.raw().character_lengths().len();
    assert_eq!(characters, korean.value().unwrap().chars().count());
    let selection = editor.raw().text_selection().expect("the caret");
    assert!(runs.iter().any(|run| run.id == selection.focus.node));
}

#[test]
fn a_recording_without_a_transcript_wraps_and_reads_out_why() {
    use desktop_gpui::meeting::{
        config::Setup,
        live::{CaptureMode, LiveMeeting, LiveState, SessionMode},
    };
    let _capture = futures::executor::block_on(CAPTURE_TEST_LOCK.lock());
    let app = Harness::start();
    let session = SessionId("s-sync".into());
    app.open(Route::Session(session.clone()));
    let mut live = LiveMeeting::new(session, SessionMode::Active);
    live.capture = CaptureMode::SetupRequired(Setup::Provider);
    for mode in [SessionMode::Active, SessionMode::Finalizing] {
        live.mode = mode;
        app.app.update(|cx| {
            LiveState::global(cx)
                .unwrap()
                .update(cx, |state, cx| state.set(Some(live.clone()), cx))
        });
        app.settle();
    }
    for locale in ["en", "ar"] {
        let (label, why) = app.app.update(|cx| {
            desktop_gpui::i18n::set_locale(locale, cx);
            (
                desktop_gpui::i18n::t("Recording without a transcript", cx),
                Setup::Provider.saved_audio_message(cx),
            )
        });
        let height = |width| {
            resize(&app, width, 606.);
            let tree = app.tree();
            let status = tree.find(Role::Status, label);
            assert_eq!(status.raw().description(), Some(why.as_str()));
            status.raw().bounds().unwrap().height()
        };
        assert!(height(420.) > height(910.), "{locale}");
    }
}

#[test]
fn long_labels_keep_automation_actions_inside_the_narrowest_window() {
    use desktop_gpui::i18n;

    let app = Harness::start();
    app.app.update(|cx| i18n::set_locale("de", cx));
    app.open(Route::Automations);
    let row = {
        let tree = app.tree();
        let rows = tree.root().items(Role::Button);
        let row = rows
            .iter()
            .find(|row| row.label().starts_with("Archive client calls"))
            .expect("the draft automation");
        row.raw().bounds().unwrap()
    };
    app.click(center(row));
    for width in [500., 1280.] {
        resize(&app, width, 1600.);
        let bounds = |role, name| {
            let tree = app.tree();
            let control = tree.find(role, &i18n::t_for("de", name));
            control.raw().bounds().unwrap()
        };
        for (role, name) in [
            (Role::Button, "Share"),
            (Role::ComboBox, "Trigger"),
            (Role::Button, "Add step"),
        ] {
            let control = bounds(role, name);
            assert!(
                0. <= control.x0 && control.x0 < control.x1 && control.x1 <= f64::from(width),
                "{width}: {name} {control:?}"
            );
        }
        app.click(gpui::point(gpui::px(width - 18.), gpui::px(24.)));
        let delete = bounds(Role::MenuItem, "Delete automation");
        assert!(
            0. <= delete.x0 && delete.x0 < delete.x1 && delete.x1 <= f64::from(width),
            "{width}: {delete:?}"
        );
        app.click(gpui::point(gpui::px(width - 8.), gpui::px(1500.)));
        let tree = app.tree();
        assert!(tree.root().items(Role::MenuItem).is_empty());
    }
}

#[test]
fn a_very_long_automation_name_leaves_room_for_its_steps() {
    let app = Harness::start();
    let name = "Archive client calls ".repeat(60);
    let reply = app
        .runtime
        .submit(move |services| async move {
            services
                .executor
                .execute(
                    "UPDATE app_settings SET value_json = replace(value_json, 'Archive client calls', ?1)
                     WHERE id = 'automation_workflows'"
                        .into(),
                    vec![serde_json::json!(name.trim())],
                )
                .await
                .map_err(|error| desktop_runtime::ServiceError::Failed(error.to_string().into()))?;
            Ok(())
        })
        .unwrap();
    futures::executor::block_on(reply.receive()).unwrap();
    app.open(Route::Automations);
    let row = {
        let tree = app.tree();
        let rows = tree.root().items(Role::Button);
        let row = rows
            .iter()
            .find(|row| row.label().starts_with("Archive client calls Archive"))
            .expect("the renamed automation");
        row.raw().bounds().unwrap()
    };
    app.click(center(row));
    resize(&app, 500., 600.);
    let trigger = app.tree().find(Role::ComboBox, "Trigger").raw().bounds();
    assert!(trigger.unwrap().y1 <= 600., "{trigger:?}");
}

#[test]
fn the_automations_title_keeps_its_words_whole_in_the_narrowest_window() {
    use desktop_gpui::i18n;

    let app = Harness::start();
    app.open(Route::Automations);
    for (locale, width, height) in [("en", 500., 34.), ("de", 500., 28.), ("de", 1280., 34.)] {
        app.app.update(|cx| i18n::set_locale(locale, cx));
        resize(&app, width, 800.);
        let title = app
            .tree()
            .find(Role::Heading, &i18n::t_for(locale, "Automations"))
            .raw()
            .bounds()
            .unwrap();
        assert_eq!(title.height(), height, "{locale} at {width}: {title:?}");
    }
}

#[test]
fn the_sidebar_toggle_stays_put_as_the_sidebar_opens_and_closes() {
    let app = Harness::start();
    let bounds = |name| {
        app.tree()
            .find(Role::Button, name)
            .raw()
            .bounds()
            .expect("a laid-out button")
    };
    let closed = bounds("Show sidebar");
    app.press(app.tree().find(Role::Button, "Show sidebar").id);
    assert_eq!(bounds("Hide sidebar"), closed);
    assert!(app.tree().try_find(Role::Button, "Show sidebar").is_none());
    app.press(app.tree().find(Role::Button, "Hide sidebar").id);
    assert_eq!(bounds("Show sidebar"), closed);
}

#[test]
fn the_sidebar_expands_beside_home_until_it_is_toggled_again() {
    let app = Harness::start();
    let bounds = |role, name| app.tree().find(role, name).raw().bounds().unwrap();
    let shown = || app.tree().try_find(Role::Navigation, "Workspace").is_some();
    for (width, height) in [(500., 606.), (1280., 800.)] {
        resize(&app, width, height);
        let toggle = bounds(Role::Button, "Show sidebar");
        let list = bounds(Role::List, "Timeline");
        let calendar = bounds(Role::Button, "Open calendar");

        app.hover(center(toggle));
        assert!(!shown(), "hovering the toggle does not open it");
        app.click(center(toggle));
        let room = window_size(&app).0;
        let navigation = bounds(Role::Navigation, "Workspace");
        let beside = bounds(Role::List, "Timeline");
        assert_eq!(bounds(Role::Button, "Hide sidebar"), toggle);
        assert_eq!(navigation.y1, f64::from(height), "it reaches the bottom");
        for name in ["Open calendar", "Record", "Ask anything"] {
            let control = bounds(Role::Button, name);
            assert!(
                control.x0 > navigation.x1 && control.x1 <= f64::from(room),
                "{name} {control:?} beside {navigation:?} at {width}"
            );
        }
        assert!(
            beside.x0 > navigation.x1,
            "{beside:?} beside {navigation:?} at {width}"
        );
        assert_eq!((beside.y0, beside.y1), (list.y0, list.y1));
        assert_eq!(beside.width(), list.width(), "Home keeps its width");

        let fixed =
            || ["Hide sidebar", "Record", "Ask anything"].map(|name| bounds(Role::Button, name));
        let controls = fixed();
        let row = bounds(Role::Button, "Research");
        let note = |tree: &crate::tree::Tree| {
            tree.find(Role::List, "Timeline").items(Role::Button)[0]
                .raw()
                .bounds()
                .unwrap()
                .y0
        };
        let before = note(&app.tree());
        app.wheel(center(beside), -60.);
        assert!(note(&app.tree()) < before, "the list scrolls beside it");
        assert_eq!(fixed(), controls);
        assert_eq!(bounds(Role::Button, "Research"), row);
        app.wheel(center(beside), 2000.);

        app.click(gpui::point(
            gpui::px((beside.x0 + 20.) as f32),
            center(calendar).y,
        ));
        app.key_press("escape");
        assert!(shown(), "using the page keeps it");
        app.click(center(toggle));
        assert!(!shown(), "clicking the toggle again closes it");
        assert_eq!(bounds(Role::List, "Timeline"), list);
        assert_eq!(bounds(Role::Button, "Open calendar"), calendar);
    }
}

#[test]
fn the_window_makes_room_for_the_sidebar_and_only_takes_back_what_it_added() {
    let app = Harness::start();
    let toggle = || app.keys(&["secondary-\\"]);
    for (closed, open) in [(500., 709.), (600., 709.), (709., 709.), (910., 910.)] {
        resize(&app, closed, 606.);
        toggle();
        assert_eq!(window_size(&app), (open, 606.), "opened at {closed}");
        toggle();
        assert_eq!(window_size(&app), (closed, 606.), "closed again");
    }

    resize(&app, 500., 606.);
    toggle();
    resize(&app, 800., 606.);
    toggle();
    assert_eq!(window_size(&app), (800., 606.), "a new width is kept");

    resize(&app, 500., 606.);
    toggle();
    resize(&app, 709., 700.);
    toggle();
    assert_eq!(window_size(&app), (500., 700.), "a new height is kept");
}

#[test]
fn the_window_keeps_its_size_across_pages_until_the_home_sidebar_closes() {
    let app = Harness::start();
    resize(&app, 500., 606.);
    show_sidebar(&app);
    app.open(Route::Session(SessionId("s-sync".into())));
    assert_eq!(window_size(&app).0, 709.);
    app.keys(&["secondary-\\", "secondary-\\"]);
    assert_eq!(
        window_size(&app).0,
        709.,
        "a note's sidebar leaves it alone"
    );
    app.open(Route::Home);
    app.press(app.tree().find(Role::Button, "Hide sidebar").id);
    assert_eq!(window_size(&app).0, 500.);

    show_sidebar(&app);
    app.open(Route::Session(SessionId("s-sync".into())));
    resize(&app, 500., 606.);
    assert_eq!(window_size(&app).0, 500., "a note can still be narrow");
    app.open(Route::Home);
    assert_eq!(window_size(&app).0, 709.);
}

#[test]
fn quick_sidebar_toggles_settle_on_the_last_state() {
    let app = Harness::start();
    let toggle = |times| {
        for _ in 0..times {
            toggle_sidebar(&app);
        }
        app.settle();
    };
    resize(&app, 500., 606.);
    toggle(2);
    assert_eq!(window_size(&app), (500., 606.));
    toggle(3);
    assert_eq!(window_size(&app), (709., 606.));
    toggle(2);
    assert_eq!(window_size(&app), (709., 606.));
    toggle(1);
    assert_eq!(window_size(&app), (500., 606.));
}

fn slide(app: &Harness, frames: usize) -> Vec<(f32, gpui::accesskit::Rect)> {
    (0..frames)
        .map(|_| {
            app.platform
                .dispatcher
                .advance_clock(std::time::Duration::from_millis(16));
            app.platform.dispatcher.run_until_parked();
            let list = app.tree().find(Role::List, "Timeline").raw().bounds();
            (window_size(app).0, list.unwrap())
        })
        .collect()
}

fn toggle_sidebar(app: &Harness) {
    app.app.update(|cx| {
        app.window
            .update(cx, |root, _, cx| {
                root.workspace()
                    .clone()
                    .update(cx, |workspace, cx| workspace.toggle_sidebar(cx))
            })
            .unwrap()
    });
}

#[test]
fn the_sidebar_slides_in_and_out_without_squeezing_home() {
    let app = Harness::start();
    for (closed, open) in [(500., 709.), (1280., 1280.)] {
        resize(&app, closed, 606.);
        let list = app.tree().find(Role::List, "Timeline").raw().bounds();
        let list = list.unwrap();
        for ends in [[closed, open], [open, closed]] {
            toggle_sidebar(&app);
            let frames = slide(&app, 16);
            let moving = |x: f64| (x - list.x0) > 10. && (x - frames[15].1.x0).abs() > 10.;
            assert!(frames.iter().filter(|(_, now)| moving(now.x0)).count() > 2);
            for (width, now) in &frames {
                assert!((now.width() - list.width()).abs() < 1., "{now:?}");
                assert!(now.x1 <= f64::from(*width), "{now:?} in {width}");
            }
            let end = frames[15].1.x0;
            for pair in frames.windows(2) {
                let (before, after) = (pair[0].1.x0, pair[1].1.x0);
                assert!((end - after).abs() <= (end - before).abs(), "{pair:?}");
            }
            assert_eq!(frames[15].0, ends[1]);
        }
        app.settle();
        let after = app.tree().find(Role::List, "Timeline").raw().bounds();
        assert_eq!(after.unwrap(), list);
    }
}

#[test]
fn a_sidebar_slide_cut_short_leaves_the_window_as_it_would_have_ended() {
    let app = Harness::start();
    resize(&app, 500., 606.);
    toggle_sidebar(&app);
    let opening = slide(&app, 4)[3];
    toggle_sidebar(&app);
    let closing = slide(&app, 1)[0];
    assert!(
        closing.1.x0 <= opening.1.x0 && closing.1.x0 > 60.,
        "{closing:?}"
    );
    app.settle();
    assert_eq!(window_size(&app).0, 500.);

    toggle_sidebar(&app);
    slide(&app, 4);
    app.open(Route::Session(SessionId("s-sync".into())));
    assert_eq!(window_size(&app).0, 709.);
    app.open(Route::Home);
    toggle_sidebar(&app);
    slide(&app, 4);
    app.keys(&["secondary-,"]);
    assert_eq!(window_size(&app).0, 709.);
    app.press(app.tree().find(Role::Button, "Go home").id);
    assert_eq!(window_size(&app).0, 500.);

    for closing in [true, false] {
        toggle_sidebar(&app);
        if closing {
            app.settle();
            toggle_sidebar(&app);
        }
        slide(&app, 4);
        app.open(Route::Calendar);
        assert_eq!(window_size(&app).0, 709.);
        app.open(Route::Home);
        app.settle();
        assert_eq!(window_size(&app).0, if closing { 500. } else { 709. });
    }
    toggle_sidebar(&app);
    app.settle();
    assert_eq!(window_size(&app).0, 500.);

    toggle_sidebar(&app);
    slide(&app, 4);
    resize(&app, 800., 606.);
    assert_eq!(window_size(&app).0, 800.);
    toggle_sidebar(&app);
    app.settle();
    assert_eq!(window_size(&app).0, 800., "a new width is kept");

    let report = |maximized, width| {
        app.platform
            .window(app.window.into())
            .borrow_mut()
            .maximized = maximized;
        app.app.update(|cx| {
            app.window
                .update(cx, |_, window, cx| {
                    window.resize(gpui::size(gpui::px(width), gpui::px(606.)));
                    window.bounds_changed(cx);
                })
                .unwrap()
        });
    };
    let maximize = |maximized, width| {
        report(maximized, width);
        app.settle();
    };
    resize(&app, 500., 606.);
    toggle_sidebar(&app);
    app.settle();
    toggle_sidebar(&app);
    slide(&app, 4);
    maximize(true, 1920.);
    maximize(false, 709.);
    assert_eq!(window_size(&app).0, 500.);

    toggle_sidebar(&app);
    app.settle();
    toggle_sidebar(&app);
    slide(&app, 4);
    report(false, 800.);
    maximize(false, 709.);
    maximize(true, 1600.);
    maximize(false, 709.);
    for _ in 0..2 {
        assert_eq!(window_size(&app).0, 709., "a width set by hand is kept");
        toggle_sidebar(&app);
        app.settle();
    }
    assert_eq!(window_size(&app).0, 709., "a width set by hand is kept");
    resize(&app, 500., 606.);

    for case in 0..8 {
        let [state_first, reopened, later] = [1, 2, 4].map(|bit| case & bit != 0);
        toggle_sidebar(&app);
        app.settle();
        toggle_sidebar(&app);
        slide(&app, 4);
        report(false, 800.);
        if later {
            app.settle();
        }
        report(state_first, if state_first { 800. } else { 1600. });
        maximize(true, 1600.);
        if reopened {
            toggle_sidebar(&app);
            app.settle();
        }
        report(!state_first, if state_first { 1600. } else { 800. });
        maximize(false, 800.);
        assert_eq!(window_size(&app).0, 800.);
        resize(&app, 709., 606.);
        if reopened {
            toggle_sidebar(&app);
            app.settle();
        }
        assert_eq!(window_size(&app).0, 709., "a width set by hand is kept");
        resize(&app, 500., 606.);
    }

    for case in 0..6 {
        let (state_first, toggles) = (case % 2 == 1, case / 2);
        toggle_sidebar(&app);
        app.settle();
        toggle_sidebar(&app);
        slide(&app, 4);
        report(state_first, if state_first { 709. } else { 1600. });
        maximize(true, 1600.);
        for _ in 0..toggles {
            toggle_sidebar(&app);
            app.settle();
        }
        report(!state_first, if state_first { 1600. } else { 709. });
        maximize(false, 709.);
        if toggles == 1 {
            assert_eq!(window_size(&app).0, 709.);
            toggle_sidebar(&app);
            app.settle();
        }
        assert_eq!(window_size(&app).0, 500.);
    }

    app.app.update(|cx| cx.set_reduce_motion(true));
    toggle_sidebar(&app);
    let first = slide(&app, 1)[0];
    assert_eq!(first.0, 709., "nothing moves");
    app.settle();
    assert_eq!(slide(&app, 1)[0], first, "nothing moves");
}

#[test]
fn the_room_for_the_sidebar_follows_the_screen_the_window_is_on() {
    let app = Harness::start();
    let screen = |width| {
        app.platform
            .screen
            .set(gpui::size(gpui::px(width), gpui::px(800.)));
    };
    screen(600.);
    resize(&app, 500., 606.);
    show_sidebar(&app);
    assert_eq!(window_size(&app).0, 600.);
    screen(1920.);
    app.app.update(|cx| {
        app.window
            .update(cx, |_, window, cx| window.bounds_changed(cx))
            .unwrap()
    });
    app.settle();
    assert_eq!(window_size(&app).0, 709.);
    app.press(app.tree().find(Role::Button, "Hide sidebar").id);
    assert_eq!(window_size(&app).0, 500.);
}

#[test]
fn clicking_inside_floating_chat_beside_the_sidebar_keeps_it_open() {
    use desktop_gpui::chat::state::ChatEvent;
    let app = Harness::start();
    show_sidebar(&app);
    app.chat(|chat, window, cx| chat.event(ChatEvent::OpenRightPanel, window, cx));
    resize(&app, 900., 606.);
    let bounds = |role, name| app.tree().find(role, name).raw().bounds().unwrap();
    let chat = bounds(Role::Complementary, "Chat");
    assert!(chat.x0 < bounds(Role::List, "Timeline").x1, "it floats");
    app.click(center(bounds(Role::MultilineTextInput, "Chat draft")));
    app.click(center(bounds(Role::Complementary, "Chat")));
    let chat = bounds(Role::Complementary, "Chat");
    app.click(gpui::point(
        center(chat).x,
        gpui::px((chat.y0 - 20.) as f32),
    ));
    assert!(app.tree().try_find(Role::Complementary, "Chat").is_none());
}

#[test]
fn a_maximized_window_makes_room_for_the_sidebar_once_restored() {
    let app = Harness::start();
    let maximize = |maximized, width, height| {
        app.platform
            .window(app.window.into())
            .borrow_mut()
            .maximized = maximized;
        resize(&app, width, height);
    };
    maximize(true, 640., 1080.);
    show_sidebar(&app);
    assert_eq!(window_size(&app), (640., 1080.));
    maximize(false, 500., 606.);
    assert_eq!(window_size(&app), (709., 606.));
    maximize(true, 1920., 1080.);
    app.press(app.tree().find(Role::Button, "Hide sidebar").id);
    assert_eq!(window_size(&app), (1920., 1080.));
    maximize(false, 709., 606.);
    assert_eq!(window_size(&app), (500., 606.));
}

#[test]
fn settings_makes_room_for_its_page_and_returning_restores_the_window() {
    let app = Harness::start();
    let settings = |width: f32| {
        app.keys(&["secondary-,"]);
        let navigation = app
            .tree()
            .find(Role::Navigation, "Settings")
            .raw()
            .bounds()
            .unwrap();
        let page = f64::from(window_size(&app).0) - (navigation.x1 + navigation.x0) - 1.;
        assert!(page >= 500., "{page} from {width}");
    };
    let back = || app.press(app.tree().find(Role::Button, "Go home").id);
    for (before, during) in [
        (500., 709.),
        (600., 709.),
        (709., 709.),
        (725., 725.),
        (910., 910.),
    ] {
        resize(&app, before, 606.);
        settings(before);
        assert_eq!(window_size(&app), (during, 606.), "opened at {before}");
        for section in ["Shortcuts", "Voice", "General"] {
            app.press(app.tree().find(Role::Button, section).id);
            assert_eq!(window_size(&app).0, during, "{section}");
        }
        back();
        assert_eq!(window_size(&app), (before, 606.), "returned");
    }

    resize(&app, 500., 606.);
    settings(500.);
    resize(&app, 800., 606.);
    back();
    assert_eq!(window_size(&app).0, 800., "a new width is kept");

    resize(&app, 500., 900.);
    settings(500.);
    app.press(app.tree().find(Role::Button, "Calendar").id);
    assert_eq!(window_size(&app).0, 709., "it already has room");
    app.open(Route::Home);
    assert_eq!(window_size(&app).0, 500.);
}

#[test]
fn settings_takes_the_place_of_the_home_sidebar() {
    let app = Harness::start();
    let bounds = |role, name| app.tree().find(role, name).raw().bounds().unwrap();
    let layout = || {
        let size = window_size(&app);
        let quads = app.app.update(|cx| {
            app.window
                .update(cx, |_, window, _| window.painted_quads())
                .unwrap()
        });
        let dividers = quads
            .iter()
            .map(|quad| quad.content_mask.bounds)
            .filter(|line| (line.size.width.0, line.size.height.0) == (1., size.1))
            .map(|line| line.origin.x.0)
            .collect::<Vec<_>>();
        (size, dividers)
    };
    for width in [500., 725., 910., 1280.] {
        resize(&app, width, 606.);
        show_sidebar(&app);
        let toggle = bounds(Role::Button, "Hide sidebar");
        let home = layout();
        assert_eq!(home.1, [208.], "{width}");
        for _ in 0..2 {
            app.keys(&["secondary-,"]);
            assert_eq!(bounds(Role::Button, "Go home"), toggle, "{width}");
            assert_eq!(layout(), home, "{width}");
            app.click(center(toggle));
            assert_eq!(bounds(Role::Button, "Hide sidebar"), toggle, "{width}");
            assert_eq!(layout(), home, "{width}");
        }
        app.open(Route::Calendar);
        assert_eq!(layout(), home, "{width}");
        app.open(Route::Home);
        app.click(center(toggle));
        assert_eq!(window_size(&app).0, width, "closed again");
    }
}

#[test]
fn pages_with_a_list_make_room_for_their_content_and_returning_restores_the_window() {
    let app = Harness::start();
    let pages = [
        Route::Calendar,
        Route::Templates,
        Route::Automations,
        Route::Folders,
        Route::Contacts,
    ];
    for page in &pages {
        for (before, during) in [(500., 709.), (709., 709.), (910., 910.)] {
            resize(&app, before, 606.);
            app.open(page.clone());
            assert_eq!(window_size(&app), (during, 606.), "{page:?} at {before}");
            app.open(Route::Home);
            assert_eq!(window_size(&app), (before, 606.), "back from {page:?}");
        }
    }

    resize(&app, 500., 606.);
    for page in &pages {
        app.open(page.clone());
        assert_eq!(window_size(&app).0, 709., "moved on to {page:?}");
    }
    app.keys(&["secondary-,"]);
    assert_eq!(window_size(&app).0, 709.);
    app.press(app.tree().find(Role::Button, "Go home").id);
    app.open(Route::Session(SessionId("s-sync".into())));
    assert_eq!(window_size(&app).0, 500., "a note has no list");

    app.open(Route::Calendar);
    resize(&app, 800., 606.);
    app.open(Route::Templates);
    app.open(Route::Home);
    assert_eq!(window_size(&app).0, 800., "a new width is kept");

    resize(&app, 500., 606.);
    show_sidebar(&app);
    app.open(Route::Templates);
    assert_eq!(window_size(&app).0, 709.);
    app.open(Route::Home);
    assert_eq!(window_size(&app).0, 709., "Home still shows its folders");
    app.press(app.tree().find(Role::Button, "Hide sidebar").id);
    assert_eq!(window_size(&app).0, 500.);
}

#[test]
fn docked_chat_leaves_room_for_a_page_with_a_list() {
    use desktop_gpui::chat::state::ChatEvent;
    let app = Harness::start();
    app.chat(|chat, window, cx| chat.event(ChatEvent::OpenRightPanel, window, cx));
    for page in [Route::Calendar, Route::Templates] {
        app.open(page.clone());
        for (width, docked) in [(1280., true), (1029., true), (1028., false), (709., false)] {
            resize(&app, width, 606.);
            let chat = app.tree().find(Role::Complementary, "Chat").raw().bounds();
            let chat = chat.unwrap();
            assert!(chat.x0 >= 209., "{chat:?} on {page:?} at {width}");
            let beside = chat.x1 >= f64::from(width) - 1. && chat.y0 < 1.;
            assert_eq!(beside, docked, "{chat:?} on {page:?} at {width}");
            assert!(
                !docked || chat.x0 >= 709.,
                "{chat:?} on {page:?} at {width}"
            );
        }
    }
}

#[test]
fn settings_opened_from_a_notice_makes_room_for_its_page() {
    let app = Harness::start();
    let add = app.until("the transcription notice", |tree| {
        Some(
            tree.try_find(Role::Status, "Transcription provider needed")?
                .try_find(Role::Button, "Add")?
                .id,
        )
    });
    resize(&app, 500., 606.);
    app.press(add);
    app.tree().find(Role::Navigation, "Settings");
    assert_eq!(window_size(&app).0, 709.);
    app.press(app.tree().find(Role::Button, "Go home").id);
    assert_eq!(window_size(&app).0, 500.);
}

#[test]
fn returning_from_settings_keeps_the_room_made_for_the_home_sidebar() {
    let app = Harness::start();
    resize(&app, 500., 606.);
    show_sidebar(&app);
    app.press(app.tree().find(Role::Button, "Settings").id);
    assert_eq!(window_size(&app).0, 709.);
    app.press(app.tree().find(Role::Button, "Go home").id);
    assert_eq!(window_size(&app).0, 709.);
    app.press(app.tree().find(Role::Button, "Hide sidebar").id);
    assert_eq!(window_size(&app).0, 500.);

    show_sidebar(&app);
    app.open(Route::Session(SessionId("s-sync".into())));
    resize(&app, 500., 606.);
    app.keys(&["secondary-,"]);
    assert_eq!(window_size(&app).0, 709.);
    app.press(app.tree().find(Role::Button, "Go home").id);
    assert_eq!(window_size(&app).0, 709.);
    app.press(app.tree().find(Role::Button, "Hide sidebar").id);
    assert_eq!(window_size(&app).0, 500.);
}

#[test]
fn settings_opened_while_maximized_gets_its_room_once_restored() {
    let app = Harness::start();
    let maximize = |maximized, width| {
        app.platform
            .window(app.window.into())
            .borrow_mut()
            .maximized = maximized;
        resize(&app, width, 606.);
    };
    app.platform
        .screen
        .set(gpui::size(gpui::px(700.), gpui::px(800.)));
    maximize(true, 700.);
    app.keys(&["secondary-,"]);
    assert_eq!(window_size(&app).0, 700.);
    maximize(false, 500.);
    assert_eq!(window_size(&app).0, 700., "as wide as the screen allows");
    app.press(app.tree().find(Role::Button, "Go home").id);
    assert_eq!(window_size(&app).0, 500.);
}

#[test]
fn home_keeps_its_sidebar_while_other_pages_start_without_one() {
    let _capture_lock = futures::executor::block_on(CAPTURE_TEST_LOCK.lock());
    let app = Harness::start();
    let shown = || app.tree().try_find(Role::Navigation, "Workspace").is_some();
    show_sidebar(&app);
    app.keys(&["secondary-n"]);
    assert!(matches!(current_route(&app), Route::Session(_)));
    assert!(!shown(), "a note opens at full width");
    app.keys(&["secondary-\\"]);
    let tree = app.tree();
    let toggle = tree.find(Role::Button, "Hide sidebar").raw().bounds();
    let home = tree.find(Role::Button, "Home").raw().bounds();
    assert!(toggle.unwrap().x1 <= home.unwrap().x0);
    app.press(tree.find(Role::Button, "Home").id);
    assert!(shown(), "Home is as it was left");
    app.keys(&["secondary-n"]);
    assert!(!shown(), "the last note's sidebar was for that visit");
    app.open(Route::Home);
    app.keys(&["secondary-\\"]);
    assert!(!shown());
    app.keys(&["secondary-n"]);
    app.open(Route::Home);
    assert!(!shown());
}

#[test]
fn escape_closes_a_folder_menu_before_the_chat_and_leaves_the_sidebar() {
    use desktop_gpui::chat::state::ChatEvent;
    let app = Harness::start();
    show_sidebar(&app);
    app.chat(|chat, window, cx| chat.event(ChatEvent::OpenRightPanel, window, cx));
    let research = app
        .tree()
        .find(Role::List, "Folders")
        .find(Role::Button, "Research")
        .find(Role::Button, "Folder actions")
        .id;
    app.press(research);
    app.tree().find(Role::MenuItem, "Delete folder");
    app.key_press("escape");
    let tree = app.tree();
    assert!(tree.try_find(Role::MenuItem, "Delete folder").is_none());
    tree.find(Role::Complementary, "Chat");
    app.key_press("escape");
    let tree = app.tree();
    assert!(tree.try_find(Role::Complementary, "Chat").is_none());
    tree.find(Role::Navigation, "Workspace");
}

#[test]
fn folder_actions_are_chosen_from_the_keyboard_and_return_focus() {
    let app = Harness::start();
    let press = |keys: &[&'static str]| {
        for key in keys {
            app.key_press(key);
        }
        let tree = app.tree();
        (tree.focused().role(), tree.focused().label().to_owned())
    };
    let open_menu = || {
        let actions = app
            .tree()
            .find(Role::List, "Folders")
            .find(Role::Button, "Research")
            .find(Role::Button, "Folder actions")
            .id;
        app.focus(actions);
        assert_eq!(press(&["enter"]), (Role::Menu, "Folder actions".into()));
    };
    let button = (Role::Button, "Folder actions".to_owned());
    let settings = (Role::MenuItem, "Folder settings".to_owned());
    let delete = (Role::MenuItem, "Delete folder".to_owned());
    let closed = || app.tree().try_find(Role::Menu, "Folder actions").is_none();

    app.open(Route::Folders);
    open_menu();
    assert_eq!(press(&["enter"]).0, Role::Menu, "nothing is preselected");
    assert_eq!(press(&["down"]), settings);
    assert_eq!(press(&["down"]), delete);
    assert_eq!(press(&["down"]), settings);
    assert_eq!(press(&["up"]), delete);
    assert_eq!(press(&["escape"]), button);
    assert!(closed());
    assert!(app.tree().try_find(Role::Dialog, "Delete folder").is_none());

    open_menu();
    assert_eq!(press(&["shift-tab"]), (Role::Button, "Research".into()));
    assert!(closed());

    open_menu();
    assert_eq!(press(&["down", "enter"]), button);
    assert!(closed());
    app.until("the folder's settings", |tree| {
        tree.all()
            .iter()
            .any(|node| node.role() == Role::TextInput && node.value() == Some("Research"))
            .then_some(())
    });

    open_menu();
    press(&["up", "enter", "enter"]);
    app.tree().find(Role::Dialog, "Delete folder");
    app.key_press("escape");
    assert!(app.tree().try_find(Role::Dialog, "Delete folder").is_none());
    app.tree()
        .find(Role::List, "Folders")
        .find(Role::Button, "Research");

    app.open(Route::Home);
    show_sidebar(&app);
    open_menu();
    assert_eq!(press(&["escape"]), button);
    open_menu();
    assert_eq!(press(&["shift-tab"]), (Role::Button, "Research".into()));
    assert!(closed());
    open_menu();
    press(&["down", "enter"]);
    assert_eq!(current_route(&app), Route::Folder("f-research".into()));
}

#[test]
fn the_folder_menu_has_new_ids_every_time_it_opens() {
    let app = Harness::start();
    let mut seen = std::collections::HashSet::new();
    for route in [Route::Folders, Route::Home] {
        app.open(route.clone());
        if route == Route::Home {
            show_sidebar(&app);
        }
        let actions = app
            .tree()
            .find(Role::List, "Folders")
            .find(Role::Button, "Research")
            .find(Role::Button, "Folder actions")
            .id;
        app.focus(actions);
        for _ in 0..3 {
            app.key_press("enter");
            let tree = app.tree();
            let menu = tree.find(Role::Menu, "Folder actions");
            assert_eq!(tree.focus, menu.id);
            for id in [
                menu.id,
                menu.find(Role::MenuItem, "Folder settings").id,
                menu.find(Role::MenuItem, "Delete folder").id,
            ] {
                assert!(
                    seen.insert(id),
                    "Orca stays silent on a control that returns under its old ID"
                );
            }
            app.key_press("down");
            assert_eq!(app.tree().focused().label(), "Folder settings");
            app.key_press("escape");
            assert_eq!(app.tree().focus, actions);
        }
    }
}

#[test]
fn home_folders_stay_in_the_tab_order_with_and_without_the_star_prompt() {
    let app = Harness::start_with_star_prompt();
    show_sidebar(&app);
    let walk = |key: &'static str, stops: &[&str]| {
        for stop in stops {
            app.key_press(key);
            let tree = app.tree();
            assert_eq!(tree.focused().label(), *stop, "{key}\n{}", tree.outline());
        }
    };
    let folders = [
        "New folder",
        "Clients",
        "Folder actions",
        "Hiring",
        "Folder actions",
        "Research",
        "Folder actions",
        "Open calendar",
        "Timeline",
    ];
    let back = folders.iter().rev().skip(1).copied().collect::<Vec<_>>();

    walk("tab", &["Star on GitHub", "Dismiss"]);
    walk("tab", &folders);
    app.key_press("tab");
    walk("tab", &["Star on GitHub", "Dismiss"]);
    walk("tab", &folders);
    walk("shift-tab", &back);
    walk("shift-tab", &["Dismiss", "Star on GitHub"]);
    walk("tab", &["Dismiss"]);
    app.key_press("space");
    assert!(app.tree().try_find(Role::Button, "Dismiss").is_none());

    walk("tab", &folders);
    walk("shift-tab", &back);
    walk("tab", &folders[1..]);
    app.key_press("tab");
    walk("tab", &folders[..2]);
}

#[test]
fn the_star_prompt_stays_readable_beside_the_sidebar_in_a_narrow_window() {
    let app = Harness::start_with_star_prompt();
    show_sidebar(&app);
    resize(&app, 500., 600.);
    let tree = app.tree();
    let card = tree.find(Role::Group, "Enjoying Anarlog?");
    let bounds = card.raw().bounds().unwrap();
    assert!(bounds.height() < 140., "{bounds:?}");
    for name in ["Star on GitHub", "Dismiss"] {
        let button = card.find(Role::Button, name).raw().bounds().unwrap();
        assert!(
            button.x0 >= bounds.x0 && button.x1 <= bounds.x1,
            "{name} {button:?} in {bounds:?}"
        );
    }
}

#[test]
fn closing_the_sidebar_from_the_keyboard_drops_its_folder_menu() {
    let app = Harness::start();
    show_sidebar(&app);
    app.press(
        app.tree()
            .find(Role::List, "Folders")
            .find(Role::Button, "Research")
            .find(Role::Button, "Folder actions")
            .id,
    );
    app.tree().find(Role::MenuItem, "Delete folder");
    app.keys(&["secondary-\\"]);
    assert!(app.tree().try_find(Role::Navigation, "Workspace").is_none());
    show_sidebar(&app);
    assert!(
        app.tree()
            .try_find(Role::MenuItem, "Delete folder")
            .is_none()
    );
}

#[test]
fn escape_leaves_a_folder_page_reached_with_a_folder_menu_open() {
    let app = Harness::start();
    app.open(Route::Folder("f-northwind".into()));
    app.open(Route::Folder("f-research".into()));
    show_sidebar(&app);
    app.press(
        app.tree()
            .find(Role::List, "Folders")
            .find(Role::Button, "Research")
            .find(Role::Button, "Folder actions")
            .id,
    );
    app.tree().find(Role::MenuItem, "Delete folder");
    app.keys(&["secondary-["]);
    assert_eq!(current_route(&app), Route::Folder("f-northwind".into()));
    app.key_press("escape");
    assert_ne!(current_route(&app), Route::Folder("f-northwind".into()));
}

#[test]
fn folders_are_filtered_and_opened_from_the_keyboard() {
    let app = Harness::start();
    app.open(Route::Folders);
    let press = |key: &'static str| {
        app.key_press(key);
        let tree = app.tree();
        (tree.focused().role(), tree.focused().label().to_owned())
    };
    let search = || {
        let tree = app.tree();
        assert_eq!(tree.focused().role(), Role::TextInput, "{}", tree.outline());
        assert_eq!(tree.focused().label(), "Search folders...");
        tree.focused().value().unwrap_or_default().to_owned()
    };
    let expanded = |label: &str| {
        app.tree()
            .find(Role::List, "Folders")
            .find(Role::Button, label)
            .expanded()
    };
    let row = |label: &str| (Role::Button, label.to_owned());

    assert_eq!(press("tab"), row("Go home"));
    assert_eq!(press("tab"), row("New folder"));
    press("tab");
    assert_eq!(search(), "");
    app.keys(&["r", "e", "s"]);
    assert_eq!(search(), "res", "typing stays in the search field");
    press("ctrl-tab");
    press("alt-tab");
    assert_eq!(search(), "res", "only a plain Tab moves on");

    assert_eq!(press("tab"), row("Research"));
    assert_eq!(expanded("Research"), Some(false));
    assert_eq!(press("enter"), row("Research"));
    assert_eq!(expanded("Research"), Some(true));
    assert_eq!(press("left"), row("Research"));
    assert_eq!(expanded("Research"), Some(false));
    press("right");
    assert_eq!(press("tab"), row("Folder actions"));
    let (role, note) = press("tab");
    assert_eq!(role, Role::Button);
    assert!(
        app.tree()
            .find(Role::List, "Folders")
            .try_find(Role::Button, &note)
            .is_some(),
        "{note} is not in the list"
    );

    for _ in 0..3 {
        press("shift-tab");
    }
    assert_eq!(search(), "res", "Shift-Tab returns to the same search");
    app.keys(&["x"]);
    assert_eq!(
        app.tree()
            .find(Role::List, "Folders")
            .find(Role::Status, "No folders found")
            .raw()
            .live(),
        Some(gpui::accesskit::Live::Polite)
    );
    press("escape");
    assert_eq!(search(), "", "Escape clears the search and keeps its focus");
    assert_eq!(current_route(&app), Route::Folders);

    let announced = || {
        app.tree()
            .try_find(Role::Status, "No folders found")
            .is_some()
    };
    app.compose(Some("\u{314e}"));
    assert_eq!(search(), "\u{314e}");
    assert!(!announced(), "nothing is announced while text is composed");
    app.compose(None);
    assert!(announced());
    press("escape");

    app.keys(&["r", "e", "s"]);
    for _ in 0..3 {
        press("tab");
    }
    press("enter");
    assert!(matches!(current_route(&app), Route::Session(_)));
}

#[test]
fn a_shared_folder_that_matches_is_never_reported_as_no_folders_found() {
    let app = Harness::start();
    let shared = crate::cloud::SharedResources::serve(&app, &["Vendor 회의"]);
    let sign_in = |signed_in| shared.sign_in(&app, signed_in);
    let shows = |matched: bool| {
        let what = if matched {
            "the shared match"
        } else {
            "no results"
        };
        app.until(what, |tree| {
            let list = tree.find(Role::List, "Folders");
            let announced = list.try_find(Role::Status, "No folders found").is_some();
            let claimed = announced
                || list
                    .items(Role::Label)
                    .iter()
                    .any(|label| label.value() == Some("No folders found"));
            let row = list
                .try_find(Role::Button, "Vendor 회의, maya@northwind.example")
                .is_some();
            assert!(!(row && claimed), "{}", tree.outline());
            (row == matched && announced != matched).then_some(())
        });
    };

    app.open(Route::Folders);
    app.keys(&["tab", "tab", "tab", "v", "e", "n"]);
    shows(false);
    sign_in(true);
    shows(true);
    app.keys(&["x"]);
    shows(false);
    app.keys(&["backspace"]);
    shows(true);
    app.key_press("escape");
    app.compose(Some("회"));
    shows(true);
    app.compose(None);
    shows(true);
    sign_in(false);
    shows(false);
}

#[test]
fn shared_rows_are_opened_from_the_keyboard_on_every_page() {
    let label = |title: &str| (Role::Button, format!("{title}, maya@northwind.example"));
    for (route, empty) in [
        (Route::Folders, "No folders found"),
        (Route::Templates, "No templates found"),
        (Route::Automations, "No automations found"),
    ] {
        let app = Harness::start();
        let shared =
            crate::cloud::SharedResources::serve(&app, &["Vendor 회의", "Hiring", "Vendor plan"]);
        let focused = || {
            let tree = app.tree();
            (tree.focused().role(), tree.focused().label().to_owned())
        };
        let press = |key: &'static str| {
            app.key_press(key);
            focused()
        };
        let rows = || {
            ["Vendor 회의", "Hiring", "Vendor plan"]
                .into_iter()
                .filter(|title| {
                    let (role, label) = label(title);
                    app.tree().try_find(role, &label).is_some()
                })
                .collect::<Vec<_>>()
        };
        let dialogs = || app.tree().root().items(Role::Dialog).len();
        let claims_empty = || {
            app.tree()
                .all()
                .iter()
                .any(|node| node.label() == empty || node.value() == Some(empty))
        };

        app.open(route.clone());
        shared.sign_in(&app, true);
        app.until("the shared rows", |_| (rows().len() == 3).then_some(()));
        assert!((0..4).any(|_| press("tab").0 == Role::TextInput));
        app.keys(&["v", "e", "n", "d"]);
        assert_eq!(rows(), ["Vendor 회의", "Vendor plan"]);
        assert!(!claims_empty(), "{route:?} has a shared match");
        assert_eq!(press("tab"), label("Vendor 회의"));
        assert_eq!(press("tab"), label("Vendor plan"));
        assert_eq!(press("shift-tab"), label("Vendor 회의"));
        assert_eq!(press("tab"), label("Vendor plan"));

        assert_eq!(press("enter"), (Role::Dialog, "Vendor plan".into()));
        let covered = app.tree().find(Role::Button, &label("Vendor 회의").1).id;
        app.press(covered);
        assert_eq!(focused(), (Role::Dialog, "Vendor plan".into()));
        for name in ["Cancel", "Add a copy", "Cancel"] {
            assert_eq!(press("tab"), (Role::Button, name.into()));
        }
        assert_eq!(press("enter"), label("Vendor plan"));
        assert_eq!(press("space"), (Role::Dialog, "Vendor plan".into()));
        assert_eq!(press("escape"), label("Vendor plan"));
        assert_eq!(dialogs(), 0);
        assert_eq!(current_route(&app), route);

        press("shift-tab");
        press("shift-tab");
        app.keys(&["x"]);
        assert!(rows().is_empty());
        assert!(claims_empty(), "nothing matches on {route:?}");
        app.key_press("escape");

        app.focus(app.tree().find(Role::Button, &label("Hiring").1).id);
        shared.sign_in(&app, false);
        app.settle();
        assert!(rows().is_empty());
        press("enter");
        assert_eq!(dialogs(), 0);
        assert_eq!(press("tab"), (Role::Button, "Go home".into()));

        shared.sign_in(&app, true);
        app.until("the shared rows again", |_| {
            (rows().len() == 3).then_some(())
        });
        app.focus(app.tree().find(Role::Button, &label("Hiring").1).id);
        press("enter");
        shared.sign_in(&app, false);
        app.settle();
        assert_eq!(dialogs(), 0);
        shared.sign_in(&app, true);
        app.until("the shared rows after the dialog", |_| {
            (rows().len() == 3).then_some(())
        });
        assert_eq!(dialogs(), 0, "a dialog closed by signing out stays closed");
    }
}

#[test]
fn signing_out_drops_shared_rows_that_are_still_loading() {
    let app = Harness::start();
    let shared = crate::cloud::SharedResources::serve_after(
        &app,
        &["Vendor 회의"],
        std::time::Duration::from_secs(1),
    );
    app.open(Route::Folders);
    shared.sign_in(&app, true);
    assert!((0..500).any(|_| {
        app.tick();
        shared.requested()
    }));
    let answered = || {
        app.tick();
        let metrics = app.runtime.metrics();
        metrics.completed >= metrics.accepted
    };
    assert!(!answered(), "the list is still loading");
    shared.sign_in(&app, false);
    assert!((0..500).any(|_| answered()));
    app.settle();
    let tree = app.tree();
    assert!(
        tree.try_find(Role::Button, "Vendor 회의, maya@northwind.example")
            .is_none(),
        "{}",
        tree.outline()
    );
}

#[test]
fn a_shared_folder_is_copied_from_the_keyboard_and_focus_returns_to_its_row() {
    let app = Harness::start();
    let shared = crate::cloud::SharedResources::serve(&app, &["Vendor 회의"]);
    app.open(Route::Folders);
    shared.sign_in(&app, true);
    let row = app.until("the shared row", |tree| {
        tree.try_find(Role::Button, "Vendor 회의, maya@northwind.example")
            .map(|row| row.id)
    });
    app.focus(row);
    for key in ["enter", "tab", "tab", "enter"] {
        app.key_press(key);
    }
    app.until("the copied folder", |tree| {
        tree.find(Role::List, "Folders")
            .try_find(Role::Button, "Vendor 회의")
            .map(|_| ())
    });
    let tree = app.tree();
    assert!(tree.root().items(Role::Dialog).is_empty());
    assert_eq!(
        tree.focused().label(),
        "Vendor 회의, maya@northwind.example"
    );
}

#[test]
fn tabbing_through_a_long_shared_list_keeps_the_focused_row_in_view() {
    let titles = (10..22).map(|i| format!("Vendor {i}")).collect::<Vec<_>>();
    let labels = titles
        .iter()
        .map(|title| format!("{title}, maya@northwind.example"))
        .collect::<Vec<_>>();
    let titles = titles.iter().map(String::as_str).collect::<Vec<_>>();
    for route in [Route::Folders, Route::Templates, Route::Automations] {
        let app = Harness::start();
        let shared = crate::cloud::SharedResources::serve(&app, &titles);
        app.open(route.clone());
        shared.sign_in(&app, true);
        app.until("the shared rows", |tree| {
            tree.try_find(Role::Button, labels.last().unwrap())
                .map(|_| ())
        });
        resize(&app, 709., 500.);
        app.focus(app.tree().root().items(Role::TextInput)[0].id);
        app.keys(&["v", "e", "n", "d"]);
        for label in &labels {
            app.key_press("tab");
            let tree = app.tree();
            assert_eq!(tree.focused().label(), label, "{route:?}");
            let bounds = tree.focused().raw().bounds().unwrap();
            let search = tree.root().items(Role::TextInput)[0]
                .raw()
                .bounds()
                .unwrap();
            assert!(
                bounds.y0 >= search.y1 && bounds.y1 <= 500.,
                "{label} at {bounds:?} on {route:?}"
            );
        }
    }
}

#[test]
fn personal_automations_are_reached_in_view_and_opened_from_the_keyboard() {
    let app = Harness::start();
    let shared = crate::cloud::SharedResources::serve(&app, &["Vendor plan"]);
    app.open(Route::Automations);
    shared.sign_in(&app, true);
    app.until("the shared row", |tree| {
        tree.try_find(Role::Button, "Vendor plan, maya@northwind.example")
            .map(|_| ())
    });
    resize(&app, 500., 500.);
    let press = |key: &'static str| {
        app.key_press(key);
        app.tree().focus
    };
    let rows = |tree: &crate::Tree| {
        tree.root()
            .items(Role::Button)
            .into_iter()
            .filter(|row| row.selected().is_some())
            .map(|row| (row.id, row.label().to_owned()))
            .collect::<Vec<_>>()
    };
    let tree = app.tree();
    let search = tree.find(Role::TextInput, "Search automations...").id;
    let all = rows(&tree);
    let at = |name: &str| {
        all.iter()
            .position(|(_, label)| label.starts_with(name))
            .unwrap()
    };
    let personal = at("Post standup recaps, Enabled");
    assert_eq!(at("Vendor plan"), all.len() - 1);

    assert_eq!(press("tab"), tree.find(Role::Button, "Go home").id);
    assert_eq!(press("tab"), tree.find(Role::Button, "Create").id);
    assert_eq!(press("tab"), search);
    let step = |key, (id, label): &(gpui::accesskit::NodeId, String)| {
        assert_eq!(press(key), *id, "{key} to {label}");
        let tree = app.tree();
        let row = tree.focused().raw().bounds().unwrap();
        let top = tree.find(Role::TextInput, "Search automations...");
        let top = top.raw().bounds().unwrap().y1;
        assert!(row.y0 >= top && row.y1 <= 500., "{label} at {row:?}");
    };
    for (index, row) in all.iter().enumerate() {
        step("tab", row);
        if index == 0 || index == personal {
            for close in ["escape", "tab", "shift-tab"] {
                let bounds = app.tree().focused().raw().bounds().unwrap();
                app.right_click(center(bounds));
                assert_eq!(app.tree().focused().role(), Role::Menu);
                assert_eq!(press(close), row.0, "{close} only closes the menu");
                assert!(app.tree().root().items(Role::Menu).is_empty());
            }
        }
    }
    for row in all.iter().rev().skip(1) {
        step("shift-tab", row);
    }
    assert_eq!(press("shift-tab"), search);

    app.compose(Some("\u{314e}"));
    assert_eq!(press("tab"), search, "Tab belongs to the composition");
    app.compose(None);
    app.key_press("escape");
    app.keys(&["r", "u", "n"]);
    let (chat, title) = rows(&app.tree()).remove(0);
    assert!(title.starts_with("Automation run"), "{title}");
    assert_eq!(press("tab"), chat);
    assert_eq!(press("shift-tab"), search);
    assert_eq!(app.tree().focused().value(), Some("run"));
    app.key_press("escape");

    resize(&app, 500., 200.);
    app.focus(chat);
    press("tab");
    assert_eq!(press("shift-tab"), chat);
    let enter = gpui::Keystroke::parse("enter").unwrap();
    let down = gpui::PlatformInput::KeyDown(gpui::KeyDownEvent {
        keystroke: enter.clone(),
        is_held: false,
        prefer_character_input: false,
    });
    let up = gpui::PlatformInput::KeyUp(gpui::KeyUpEvent { keystroke: enter });
    app.key_events([down.clone(), up.clone(), down, up]);
    app.until("the saved row to stay focused in view", |tree| {
        let row = tree.focused();
        let bounds = row.raw().bounds()?;
        let search = tree.find(Role::TextInput, "Search automations...");
        (row.id == chat
            && row.label().ends_with(", Draft")
            && row.selected() == Some(true)
            && bounds.y0 >= search.raw().bounds()?.y1
            && bounds.y1 <= 200.)
            .then_some(())
    });
    assert_eq!(press("space"), chat);
    assert_eq!(rows(&app.tree()).len(), all.len());
    assert_eq!(current_route(&app), Route::Automations);
}

#[test]
fn holding_enter_on_the_automations_header_creates_one_and_shows_it_in_the_list() {
    let app = Harness::start();
    pin_language(&app, "ko");
    app.open(Route::Automations);
    resize(&app, 500., 200.);
    let create = desktop_gpui::i18n::t_static("ko", "Create");
    let untitled = desktop_gpui::i18n::t_static("ko", "Untitled automation");
    let rows = |tree: &crate::Tree| {
        tree.root()
            .items(Role::Button)
            .into_iter()
            .filter(|row| row.selected().is_some() && row.label().starts_with(untitled))
            .map(|row| (row.selected(), row.raw().bounds().unwrap()))
            .collect::<Vec<_>>()
    };
    let before = rows(&app.tree()).len();
    app.focus(app.tree().find(Role::Button, create).id);
    app.key_down("enter", &[false, true, true, true]);
    app.key_up("enter");
    app.until("the new automation, selected and in view", |tree| {
        let search = tree.root().items(Role::TextInput)[0].raw().bounds()?;
        rows(tree)
            .into_iter()
            .find(|(selected, _)| *selected == Some(true))
            .filter(|(_, row)| row.y0 >= search.y1 && row.y1 <= 200.)
    });
    app.settle();
    let tree = app.tree();
    assert_eq!(rows(&tree).len(), before + 1);
    assert_eq!(tree.focused().label(), create);

    let share = desktop_gpui::i18n::t_static("ko", "Share");
    let click = |name: &str| {
        let row = app.tree().find(Role::Button, name).raw().bounds().unwrap();
        app.click(center(row));
    };
    app.focus(app.tree().root().items(Role::TextInput)[0].id);
    app.keys(&["s", "l", "a", "c", "k"]);
    let starter = desktop_gpui::i18n::t_static("ko", "Share a meeting recap in Slack");
    let first = desktop_gpui::i18n::t_static("ko", "Save meetings to Google Drive");
    click(starter);
    assert!(app.tree().try_find(Role::Button, share).is_none());
    click(create);
    app.until("the automation created while searching", |tree| {
        tree.try_find(Role::Button, share).map(|_| ())
    });
    click(starter);
    app.focus(app.tree().root().items(Role::TextInput)[0].id);
    app.key_press("escape");
    app.settle();
    let tree = app.tree();
    assert_eq!(rows(&tree).len(), before + 2);
    let search = tree.root().items(Role::TextInput)[0]
        .raw()
        .bounds()
        .unwrap();
    let first = tree.find(Role::Button, first).raw().bounds().unwrap();
    assert!(first.y0 >= search.y1, "the list jumped to {first:?}");
}

#[test]
fn automation_editor_controls_are_named_and_reached_in_view_with_tab() {
    use desktop_gpui::i18n;

    let app = Harness::start();
    app.app.update(|cx| i18n::set_locale("de", cx));
    app.open(Route::Automations);
    resize(&app, 500., 320.);
    let rows = {
        let tree = app.tree();
        let rows = tree.root().items(Role::Button);
        rows.iter()
            .filter(|row| row.selected().is_some())
            .map(|row| (row.id, row.label().to_owned()))
            .collect::<Vec<_>>()
    };
    let archive = rows
        .iter()
        .find(|(_, label)| label.starts_with("Archive client calls"));
    app.focus(archive.unwrap().0);
    app.key_press("enter");
    let last = rows.last().unwrap().0;
    app.focus(last);

    let settings = || folder_rows(&app, "SELECT id, value_json FROM app_settings ORDER BY id");
    let before = settings();
    let text = |msgid: &str| i18n::t_for("de", msgid).into_owned();
    let remove = |step| i18n::tf_for("de", "Remove {0}", &[("0", &text(step))]);
    let controls = [
        (Role::Button, text("Share")),
        (Role::Button, text("More")),
        (Role::ComboBox, text("Trigger")),
        (Role::Button, remove("Markdown export")),
        (Role::ComboBox, text("Action")),
        (Role::Button, text("Choose folder")),
        (Role::CheckBox, text("Memo")),
        (Role::CheckBox, text("Summary")),
        (Role::CheckBox, text("Transcript")),
        (Role::CheckBox, text("Collect action items")),
        (Role::TextInput, text("Filename")),
        (Role::CheckBox, text("Include meeting ID")),
        (Role::Button, remove("Notion update")),
        (Role::ComboBox, text("Action")),
        (
            Role::Button,
            i18n::tf_for("de", "Connect {0}", &[("0", "Notion")]),
        ),
        (Role::Button, text("Add step")),
    ];
    let press = |key, (role, label): &(Role, String), in_header: bool| {
        app.key_press(key);
        let tree = app.tree();
        let focused = tree.focused();
        assert_eq!((focused.role(), focused.label()), (*role, label.as_str()));
        assert_eq!(focused.effective_language(), Some("de"), "{label}");
        let control = focused.raw().bounds().unwrap();
        let header = tree.find(Role::Button, &text("Share")).raw().bounds();
        let top = if in_header { 0. } else { header.unwrap().y1 };
        assert!(
            control.y0 >= top && control.y1 <= 320.,
            "{key} to {label}: {control:?}"
        );
    };
    let home = (Role::Button, text("Go home"));
    for (index, control) in controls.iter().enumerate() {
        press("tab", control, index < 2);
    }
    press("tab", &home, true);
    for (index, control) in controls.iter().enumerate().rev() {
        press("shift-tab", control, index < 2);
    }
    app.key_press("shift-tab");
    assert_eq!(app.tree().focus, last);
    assert_eq!(settings(), before, "moving focus changes nothing");

    app.app.update(|cx| i18n::set_locale("am", cx));
    app.settle();
    let trigger = app.tree().root().items(Role::ComboBox)[0].id;
    app.focus(trigger);
    let language = app.tree().focused().effective_language().map(str::to_owned);
    app.key_press("enter");
    let tree = app.tree();
    assert_eq!(tree.focused().role(), Role::ListBox);
    assert_eq!(tree.focused().effective_language(), language.as_deref());
}

#[test]
fn automation_edits_from_the_keyboard_keep_focus_in_view() {
    use desktop_gpui::product::account::{self, Account, Claims, User};

    let app = Harness::start();
    app.app.update(|cx| {
        account::set(
            Account {
                user: Some(User {
                    id: "7f1c2a9e-3b4d-4e5f-8a6b-9c0d1e2f3a4b".into(),
                    email: None,
                    created_at: None,
                }),
                claims: Some(Claims {
                    entitlements: vec!["hyprnote_pro".into()],
                    ..Claims::default()
                }),
                ..Account::default()
            },
            cx,
        )
    });
    app.open(Route::Automations);
    resize(&app, 500., 320.);
    let open = |name: &str| {
        let row = {
            let tree = app.tree();
            let rows = tree.root().items(Role::Button);
            let row = rows.iter().find(|row| row.label().starts_with(name));
            row.unwrap().id
        };
        app.focus(row);
        app.key_press("enter");
    };
    let press = |keys: &[&'static str]| {
        for key in keys {
            app.key_press(key);
        }
        let tree = app.tree();
        let focused = tree.focused();
        let bounds = focused.raw().bounds().unwrap();
        let header = ["More", "Share", "Save & enable", "Disable"];
        let top = match tree.try_find(Role::Button, "Share") {
            Some(share) if !header.contains(&focused.label()) => share.raw().bounds().unwrap().y1,
            _ => 0.,
        };
        assert!(
            bounds.y0 >= top && bounds.y1 <= 320.,
            "{keys:?}: {bounds:?}"
        );
        (focused.role(), focused.label().to_owned())
    };
    let button = |name: &str| (Role::Button, name.to_owned());
    let reach = |key, control: (Role, String)| {
        assert!((0..40).any(|_| press(&[key]) == control), "{control:?}");
    };

    open("Archive client calls");
    let trigger = (Role::ComboBox, "Trigger".to_owned());
    reach("tab", trigger.clone());
    for close in ["escape", "tab", "shift-tab"] {
        app.key_press("enter");
        assert_eq!(app.tree().focused().role(), Role::ListBox);
        assert_eq!(press(&[close]), trigger, "{close} only closes the list");
        assert!(app.tree().root().items(Role::ListBox).is_empty());
        assert_eq!(current_route(&app), Route::Automations);
    }
    app.key_press("space");
    app.key_press("down");
    let summary = "After the meeting summary is ready";
    assert_eq!(
        app.tree().focused().label(),
        summary,
        "a disabled option is skipped"
    );
    assert_eq!(press(&["enter"]), trigger);
    assert_eq!(app.tree().focused().value(), Some(summary));
    app.key_press("enter");
    app.key_press("down");
    app.key_down("enter", &[false, true, true]);
    app.key_up("enter");
    assert!(app.tree().root().items(Role::ListBox).is_empty());
    assert_eq!(app.tree().focused().label(), "Trigger");

    let filename = (Role::TextInput, "Filename".to_owned());
    let shown = |tree: &crate::Tree| tree.find(Role::ComboBox, "Trigger").raw().bounds().unwrap();
    let before = shown(&app.tree());
    app.focus(app.tree().find(Role::TextInput, "Filename").id);
    app.click(center(before));
    app.key_press("down");
    app.key_press("enter");
    let after = shown(&app.tree());
    assert_eq!(after, before, "a list opened with the mouse stays put");

    app.focus(app.tree().find(Role::ComboBox, "Trigger").id);
    reach("tab", filename.clone());
    app.compose(Some("\u{314e}"));
    assert_eq!(press(&["tab"]), filename, "Tab belongs to the composition");
    app.focus(app.tree().find(Role::CheckBox, "Memo").id);
    assert_eq!(press(&["tab"]).1, "Summary");
    assert_eq!(press(&["shift-tab", "space"]).1, "Memo");
    let memo = app.tree().focused().toggled();
    assert_eq!(memo, Some(gpui::Toggled::False));

    reach("shift-tab", button("Remove Markdown export"));
    let action = (Role::ComboBox, "Action".to_owned());
    assert_eq!(press(&["enter"]), action);
    app.key_press("enter");
    assert_eq!(app.tree().root().items(Role::ComboBox).len(), 2);
    app.key_press("escape");
    assert_eq!(press(&["shift-tab"]), button("Remove Notion update"));
    assert_eq!(press(&["enter"]), button("Add step"));
    for _ in 0..2 {
        assert_eq!(press(&["enter", "up", "enter"]), button("Add step"));
    }
    assert_eq!(app.tree().root().items(Role::ComboBox).len(), 5);
    reach("shift-tab", action.clone());
    assert_eq!(press(&["enter", "down", "enter"]), action);
    assert_eq!(app.tree().focused().value(), Some("Post a recap to Slack"));

    for name in ["Post standup recaps", "Export every meeting as Markdown"] {
        open(name);
        for (key, from, to) in [
            ("tab", "Disable", "Save & enable"),
            ("shift-tab", "Save & enable", "Disable"),
        ] {
            reach(key, button(from));
            assert_eq!(press(&["enter"]), button("More"), "{name}");
            app.key_press("enter");
            app.key_press("enter");
            assert_eq!(app.tree().root().items(Role::Menu).len(), 1);
            app.key_press("escape");
            app.tree().find(Role::Button, to);
        }
        reach("shift-tab", button("Disable"));
        let toggle = app.tree().focus;
        app.click(center(app.tree().focused().raw().bounds().unwrap()));
        assert_eq!(app.tree().focus, toggle, "a click keeps focus");
        assert_eq!(app.tree().focused().label(), "Save & enable");
    }

    open("Archive client calls");
    reach("tab", button("Add step"));
    app.key_press("enter");
    app.key_press("up");
    folder_rows(
        &app,
        "UPDATE app_settings SET value_json = replace(value_json, 'note_enhanced', 'before_meeting')
         WHERE id = 'automation_workflows'",
    );
    app.until("fewer steps to choose from", |tree| {
        let options = tree.root().items(Role::ListBoxOption);
        let brief = options
            .iter()
            .find(|option| option.label() == "Pre-meeting brief")?;
        (!brief.disabled()).then_some(())
    });
    assert_eq!(press(&["enter"]), button("Add step"));
}

#[test]
fn a_running_notion_page_search_is_not_sent_again() {
    use desktop_gpui::{
        product::account::{self, Account, Claims, User},
        workspace::automation_runner::AutomationClient,
    };

    let app = Harness::start();
    let notion = HeldNotionSearches::start();
    let address = format!("http://{}", notion.address);
    let client = AutomationClient::new(&address, "synthetic".into(), "Fixture".into()).unwrap();
    app.app.update(|cx| {
        account::set(
            Account {
                user: Some(User {
                    id: "7f1c2a9e-3b4d-4e5f-8a6b-9c0d1e2f3a4b".into(),
                    email: None,
                    created_at: None,
                }),
                claims: Some(Claims {
                    entitlements: vec!["hyprnote_pro".into()],
                    ..Claims::default()
                }),
                ..Account::default()
            },
            cx,
        );
        app.window
            .update(cx, |root, _, cx| {
                root.workspace().clone().update(cx, |workspace, cx| {
                    workspace.set_automation_client(Some(client.clone()), cx)
                })
            })
            .unwrap()
    });
    app.open(Route::Automations);
    resize(&app, 910., 900.);
    let archive = {
        let tree = app.tree();
        let rows = tree.root().items(Role::Button);
        let row = rows
            .iter()
            .find(|row| row.label().starts_with("Archive client calls"));
        row.unwrap().id
    };
    app.focus(archive);
    app.key_press("enter");
    let field = app.until("the page search", |tree| {
        tree.try_find(Role::TextInput, "Search pages shared with Anarlog…")
            .map(|field| field.id)
    });
    app.focus(field);
    let arrived = |count| {
        app.until("the next search", |_| {
            (notion.queries().len() == count).then_some(())
        })
    };
    let found =
        |title: &str| app.until(title, |tree| tree.try_find(Role::Button, title).map(|_| ()));
    let pages = |title: &str| serde_json::json!({"pages": [{"id": "page", "title": title}]});
    let finishes = |work: futures::future::BoxFuture<'static, desktop_runtime::Result<()>>| {
        let (sender, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || sender.send(futures::executor::block_on(work).is_ok()));
        let finished = finished.recv_timeout(std::time::Duration::from_secs(4));
        assert_eq!(finished, Ok(true), "a running search holds nothing up");
    };

    app.set_value(field, "weekly");
    let search = app.tree().find(Role::Button, "Search").raw().bounds();
    app.click(center(search.unwrap()));
    arrived(1);
    app.focus(field);
    app.key_press("enter");
    app.set_value(field, "notes");
    app.key_press("enter");
    let note = app.runtime.create_note("Saved during a search".into());
    finishes(Box::pin(async { note?.receive().await.map(drop) }));
    app.settle();
    assert_eq!(notion.queries(), ["weekly"]);
    notion.answer(0, 503, serde_json::json!({}));
    arrived(2);
    assert_eq!(notion.queries(), ["weekly", "notes"]);

    notion.answer(1, 200, serde_json::json!({"pages": []}));
    app.set_value(field, "weekly");
    app.key_press("enter");
    arrived(3);
    notion.answer(2, 200, pages("Weekly plan"));
    found("Weekly plan");
    app.key_press("enter");
    arrived(4);
    notion.answer(3, 200, pages("Weekly review"));
    found("Weekly review");
    assert_eq!(notion.queries(), ["weekly", "notes", "weekly", "weekly"]);

    let sign_in_again = || {
        app.app.update(|cx| {
            app.window
                .update(cx, |root, _, cx| {
                    root.workspace().clone().update(cx, |workspace, cx| {
                        workspace.set_automation_client(Some(client.clone()), cx)
                    })
                })
                .unwrap()
        });
        let field = app.until("the page search after signing in again", |tree| {
            tree.try_find(Role::TextInput, "Search pages shared with Anarlog…")
                .map(|field| field.id)
        });
        app.focus(field);
        app.set_value(field, "weekly");
        app.key_press("enter");
    };
    app.key_press("enter");
    arrived(5);
    app.set_value(field, "notes");
    app.key_press("enter");
    sign_in_again();
    assert_eq!(notion.queries().len(), 5);
    notion.answer(4, 200, pages("Weekly plan"));
    arrived(6);
    assert_eq!(notion.queries()[4..], ["weekly", "weekly"]);
    let tree = app.tree();
    assert!(tree.find(Role::Button, "Search").disabled());
    assert!(tree.try_find(Role::Button, "Weekly plan").is_none());
    notion.answer(5, 200, pages("Weekly review"));
    found("Weekly review");

    let busy = desktop_runtime::CancellationToken::new();
    for _ in 0..4 {
        let busy = busy.clone();
        let work = move |_| async move {
            busy.cancelled().await;
            Ok(())
        };
        drop(app.runtime.service(work).unwrap());
    }
    app.set_value(field, "notes");
    app.key_press("enter");
    sign_in_again();
    busy.cancel();
    arrived(7);
    assert_eq!(notion.queries()[6..], ["weekly"]);
    let runtime = app.runtime.clone();
    finishes(Box::pin(async move { runtime.shutdown().await }));
}

struct HeldNotionSearches {
    address: std::net::SocketAddr,
    received: std::sync::Arc<std::sync::Mutex<Vec<(serde_json::Value, std::net::TcpStream)>>>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl HeldNotionSearches {
    fn start() -> Self {
        use std::io::{BufRead as _, Read as _};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let received = std::sync::Arc::<std::sync::Mutex<Vec<_>>>::default();
        let held = received.clone();
        let worker = std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut reader = std::io::BufReader::new(stream.unwrap());
                let mut head = String::new();
                while !head.ends_with("\r\n\r\n") {
                    assert!(reader.read_line(&mut head).unwrap() > 0);
                }
                let head = head.to_ascii_lowercase();
                let size = head
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length:")?.trim().parse().ok());
                let mut body = vec![0; size.unwrap_or(0)];
                reader.read_exact(&mut body).unwrap();
                let mut stream = reader.into_inner();
                if head.starts_with("get /stop ") {
                    return;
                } else if head.starts_with("get /nango/connections ") {
                    let connections = serde_json::json!({"connections": [{
                        "integration_id": "notion",
                        "connection_id": "notion-connection",
                        "status": "connected"
                    }]});
                    Self::write(&mut stream, 200, connections);
                } else {
                    assert!(head.starts_with("post /notion/search-pages "), "{head}");
                    let body = serde_json::from_slice(&body).unwrap();
                    held.lock().unwrap().push((body, stream));
                }
            }
        });
        Self {
            address,
            received,
            worker: Some(worker),
        }
    }

    fn queries(&self) -> Vec<serde_json::Value> {
        let received = self.received.lock().unwrap();
        received
            .iter()
            .map(|(body, _)| body["query"].clone())
            .collect()
    }

    fn answer(&self, index: usize, status: u16, body: serde_json::Value) {
        Self::write(&mut self.received.lock().unwrap()[index].1, status, body);
    }

    fn write(stream: &mut std::net::TcpStream, status: u16, body: serde_json::Value) {
        use std::io::Write as _;

        let body = body.to_string();
        write!(
            stream,
            "HTTP/1.1 {status} Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
    }
}

impl Drop for HeldNotionSearches {
    fn drop(&mut self) {
        use std::io::Write as _;

        if let Ok(mut stream) = std::net::TcpStream::connect(self.address) {
            let _ = stream.write_all(b"GET /stop HTTP/1.1\r\n\r\n");
        }
        let stopped = self.worker.take().unwrap().join();
        if !std::thread::panicking() {
            stopped.unwrap();
        }
    }
}

#[test]
fn a_slow_automation_lookup_holds_up_neither_notes_nor_quitting() {
    use desktop_gpui::workspace::automation_runner::AutomationClient;
    use std::io::{BufRead as _, ErrorKind};

    let app = Harness::start();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let client = AutomationClient::new(&address, "synthetic".into(), "Fixture".into()).unwrap();
    let workspace = app.app.update(|cx| {
        let window = app.window.update(cx, |root, _, _| root.workspace().clone());
        window.unwrap()
    });
    app.app
        .update(|cx| workspace.update(cx, |view, cx| view.set_automation_client(Some(client), cx)));
    let asked = |request: &str| {
        let (stream, _) = app.until(request, |_| listener.accept().ok());
        stream.set_nonblocking(false).unwrap();
        let mut line = String::new();
        let mut reader = std::io::BufReader::new(stream);
        reader.read_line(&mut line).unwrap();
        assert!(line.starts_with(request), "{line}");
        while line != "\r\n" {
            line.clear();
            assert!(reader.read_line(&mut line).unwrap() > 0);
        }
        reader.into_inner()
    };
    let nothing_asked = || {
        app.settle();
        let waiting = listener.accept().map(drop).map_err(|error| error.kind());
        assert_eq!(waiting, Err(ErrorKind::WouldBlock));
    };
    let finishes = |work: futures::future::BoxFuture<'static, desktop_runtime::Result<()>>| {
        let (sender, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || sender.send(futures::executor::block_on(work).is_ok()));
        let finished = finished.recv_timeout(std::time::Duration::from_secs(4));
        assert_eq!(finished, Ok(true), "a running lookup holds nothing up");
    };
    let saves = || {
        let note = app.runtime.create_note("Saved during a lookup".into());
        finishes(Box::pin(async { note?.receive().await.map(drop) }));
    };

    for _ in 0..desktop_runtime::SERVICE_CAPACITY + 4 {
        app.until("room for other network work", |_| {
            let job = app
                .runtime
                .abandonable_service(|_| futures::future::pending::<desktop_runtime::Result<()>>());
            job.ok()
        });
    }
    app.open(Route::Automations);
    let recaps = {
        let tree = app.tree();
        tree.find(Role::Button, "Post standup recaps, Enabled").id
    };
    app.focus(recaps);
    app.key_press("enter");
    let mut first = asked("GET /nango/connections ");
    saves();
    app.app
        .update(|cx| workspace.update(cx, |view, cx| view.integrations_changed(cx)));
    nothing_asked();
    HeldNotionSearches::write(&mut first, 200, serde_json::json!({"connections": []}));
    let mut second = asked("GET /nango/connections ");
    let connected = serde_json::json!({"connections": [
        {"integration_id": "slack", "connection_id": "slack", "status": "connected"},
        {"integration_id": "linear", "connection_id": "linear", "status": "connected"}
    ]});
    HeldNotionSearches::write(&mut second, 200, connected);

    let mut channels = asked("GET /messenger/slack/channels ");
    saves();
    nothing_asked();
    HeldNotionSearches::write(&mut channels, 200, serde_json::json!({"channels": []}));
    let _teams = asked("POST /ticket/linear/list-teams ");
    saves();
    let runtime = app.runtime.clone();
    finishes(Box::pin(async move { runtime.shutdown().await }));
}

#[test]
fn the_folders_header_creates_a_folder_and_takes_focus_back() {
    let app = Harness::start();
    app.open(Route::Folders);
    app.keys(&["tab", "tab"]);
    let on_button = || {
        let tree = app.tree();
        let button = tree.find(Role::Button, "New folder").id;
        assert_eq!(tree.focus, button, "{}", tree.outline());
        button
    };
    let button = on_button();
    app.key_press("enter");
    app.press(button);
    let tree = app.tree();
    assert_eq!(tree.focused().role(), Role::TextInput, "a covered press");
    app.key_press("escape");
    on_button();
    assert!(app.tree().root().items(Role::Dialog).is_empty());

    app.key_press("space");
    app.keys(&["w", "o", "r", "k"]);
    app.key_press("enter");
    app.until("the created folder", |tree| {
        tree.find(Role::List, "Folders")
            .try_find(Role::Button, "work")
            .map(|_| ())
    });
    on_button();
    assert_eq!(current_route(&app), Route::Folders);
}

#[test]
fn the_new_folder_dialog_is_named_and_keeps_tab_inside() {
    let app = Harness::start();
    app.open(Route::Folders);
    app.keys(&["tab", "tab"]);
    let press = |key| {
        app.key_press(key);
        let tree = app.tree();
        (tree.focused().role(), tree.focused().label().to_owned())
    };
    let field = (Role::TextInput, "Folder name".to_owned());
    let button = |label: &str| (Role::Button, label.to_owned());
    let open = || app.tree().try_find(Role::Dialog, "New folder").is_some();

    assert_eq!(press("enter"), field);
    assert!(open());
    assert_eq!(press("tab"), button("Cancel"));
    assert_eq!(press("tab"), button("Create"));
    assert_eq!(press("tab"), field);
    assert_eq!(press("shift-tab"), button("Create"));
    press("enter");
    assert!(open(), "an empty name is refused");
    assert_eq!(press("shift-tab"), button("Cancel"));
    let cancel = app.tree().focus;
    assert_eq!(press("enter"), button("New folder"));
    assert!(!open());

    app.app
        .update(|cx| cx.set_global(desktop_gpui::i18n::LocaleState::new("ar")));
    assert_eq!(press("space"), field);
    let tree = app.tree();
    let dialog = tree.find(Role::Dialog, "New folder");
    for (role, name) in [
        (Role::TextInput, "Folder name"),
        (Role::Button, "Cancel"),
        (Role::Button, "Create"),
    ] {
        assert_eq!(dialog.find(role, name).effective_language(), Some("en"));
    }
    assert_eq!(dialog.effective_language(), Some("en"));
    assert_ne!(
        dialog.find(Role::Button, "Cancel").id,
        cancel,
        "Orca stays silent on a control that returns under its old ID"
    );

    app.compose(Some("\u{314e}"));
    assert_eq!(press("tab"), field, "Tab belongs to the input method");
    app.compose(None);
    press("tab");
    press("tab");
    press("space");
    app.until("the created folder", |tree| {
        tree.root().try_find(Role::Button, "\u{314e}").map(|_| ())
    });
    assert!(!open());
    assert_eq!(app.tree().focused().label(), "New folder");
}

#[test]
fn tabbing_through_a_long_folder_list_keeps_the_focused_row_in_view() {
    let app = Harness::start();
    let seed = app
        .runtime
        .submit(|services| async move {
            services
                .executor
                .execute(
                    "WITH RECURSIVE n(i) AS (SELECT 10 UNION ALL SELECT i + 1 FROM n WHERE i < 49)
                     INSERT INTO folders (id, path) SELECT 'f-' || i, 'Project ' || i FROM n
                     UNION ALL SELECT 'f-actions', 'actions-Project 10'"
                        .into(),
                    vec![],
                )
                .await
                .map_err(|error| desktop_runtime::ServiceError::Failed(error.to_string().into()))
        })
        .unwrap();
    futures::executor::block_on(seed.receive()).unwrap();
    app.open(Route::Folders);
    app.until("the added folders", |tree| {
        tree.try_find(Role::Button, "Project 49").map(|_| ())
    });
    resize(&app, 709., 500.);
    app.keys(&["tab", "tab", "tab", "p", "r", "o", "j", "e", "c", "t"]);
    let focused = || {
        let tree = app.tree();
        let bounds = tree.focused().raw().bounds().unwrap();
        let list = tree.find(Role::List, "Folders").raw().bounds().unwrap();
        assert!(
            bounds.y0 >= list.y0 && bounds.y1 <= list.y1,
            "{} at {bounds:?} outside {list:?}",
            tree.focused().label()
        );
        tree.focused().label().to_owned()
    };
    for folder in ["actions-Project 10", "Project 10"] {
        app.key_press("tab");
        assert_eq!(focused(), folder);
        app.key_press("tab");
        assert_eq!(focused(), "Folder actions");
        let tree = app.tree();
        assert_eq!(tree.focused().parent().unwrap().label(), folder);
    }
    for _ in 0..59 {
        app.key_press("tab");
        focused();
    }
    assert_eq!(focused(), "Project 40");
    for _ in 0..62 {
        app.key_press("shift-tab");
        focused();
    }
    assert_eq!(focused(), "actions-Project 10");
}

#[test]
fn sidebar_rows_keep_their_height_when_the_list_overflows() {
    let app = Harness::start();
    app.open(Route::Home);
    show_sidebar(&app);
    let rows = || {
        let tree = app.tree();
        let list = tree.find(Role::List, "Folders");
        let bounds = list.raw().bounds().unwrap();
        let rows = list
            .items(Role::Button)
            .into_iter()
            .filter(|row| row.label() != "Folder actions")
            .map(|row| (row.label().to_owned(), row.raw().bounds().unwrap()))
            .collect::<Vec<_>>();
        (bounds, rows)
    };
    let (_, closed) = rows();
    app.click(center(closed[2].1));
    app.until("the expanded folder", |_| {
        (rows().1.len() > closed.len()).then_some(())
    });

    let (list, roomy) = rows();
    assert!(roomy.last().unwrap().1.y1 <= list.y1);
    resize(&app, 709., 140.);
    let (list, crowded) = rows();
    assert!(crowded.last().unwrap().1.y1 > list.y1);
    assert_eq!(crowded, roomy);
}

#[test]
fn the_open_sidebar_scrolls_to_the_focused_folder_in_a_short_window() {
    for (app, route, after) in [
        (
            Harness::start_with_star_prompt(),
            Route::Home,
            "Open calendar",
        ),
        (
            Harness::start(),
            Route::Folder("f-research".into()),
            "Choose folder icon",
        ),
    ] {
        app.open(route.clone());
        show_sidebar(&app);
        resize(&app, 709., 140.);
        let folder = |name: &str| {
            let tree = app.tree();
            let list = tree.find(Role::List, "Folders");
            let row = list.find(Role::Button, name).raw().bounds().unwrap();
            (row, list.raw().bounds().unwrap())
        };
        let assert_focus_in_view = || {
            let tree = app.tree();
            let bounds = tree.focused().raw().bounds().unwrap();
            let list = tree.find(Role::List, "Folders").raw().bounds().unwrap();
            assert!(
                bounds.y0 >= list.y0 && bounds.y1 <= list.y1,
                "{} at {bounds:?} outside {list:?} on {route:?}",
                tree.focused().label()
            );
        };
        let step = |key: &'static str, label: &str| {
            let before = app.tree();
            app.key_press(key);
            let tree = app.tree();
            assert_eq!(tree.focused().label(), label, "{key} on {route:?}");
            assert_focus_in_view();
            let list = before.find(Role::List, "Folders").raw().bounds().unwrap();
            let was = before
                .all()
                .into_iter()
                .find(|node| node.id == tree.focus)
                .and_then(|node| node.raw().bounds())
                .unwrap();
            if was.y0 >= list.y0 && was.y1 <= list.y1 {
                assert_eq!(tree.focused().raw().bounds(), Some(was), "a visible stop");
            }
        };

        app.focus(app.tree().find(Role::Button, "New folder").id);
        for name in ["Clients", "Hiring", "Research"] {
            step("tab", name);
            step("tab", "Folder actions");
        }
        app.key_press("tab");
        assert_eq!(app.tree().focused().label(), after);
        app.wheel(center(folder("Clients").1), 1000.);
        step("shift-tab", "Folder actions");

        let actions = app.tree().focus;
        app.key_press("enter");
        app.tree().find(Role::MenuItem, "Delete folder");
        let (_, list) = folder("Research");
        app.wheel(
            gpui::point(gpui::px(list.x0 as f32 + 20.), center(list).y),
            1000.,
        );
        let (row, list) = folder("Research");
        assert!(row.y0 >= list.y1, "{row:?} in {list:?}");
        app.key_press("escape");
        assert_eq!(app.tree().focus, actions);
        assert_focus_in_view();

        step("shift-tab", "Research");
        for name in ["Hiring", "Clients"] {
            step("shift-tab", "Folder actions");
            step("shift-tab", name);
        }

        app.key_press("shift-tab");
        app.wheel(center(folder("Clients").1), 1000.);
        app.wheel(center(folder("Clients").1), -16.);
        let (row, list) = folder("Clients");
        assert!(row.y0 < list.y0 && row.y1 > list.y0, "{row:?} in {list:?}");
        app.click(gpui::point(center(row).x, gpui::px(row.y1 as f32 - 6.)));
        assert_eq!(app.tree().focused().label(), "Clients");
        assert_eq!(folder("Clients").0, row, "a click does not move the list");
    }
}

fn seed(app: &Harness, sql: &'static str) {
    let seed = app
        .runtime
        .submit(move |services| async move {
            services
                .executor
                .execute(sql.into(), vec![])
                .await
                .map_err(|error| desktop_runtime::ServiceError::Failed(error.to_string().into()))
        })
        .unwrap();
    futures::executor::block_on(seed.receive()).unwrap();
}

#[test]
fn show_more_from_the_keyboard_focuses_the_first_new_note() {
    for route in [Route::Home, Route::Folder("f-research".into())] {
        let app = Harness::start();
        seed(
            &app,
            "WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 119)
             INSERT INTO sessions (id, title, folder_path, created_at)
             SELECT 'many-' || i, printf('Candidate %03d', i), 'Hiring',
                 datetime('2020-01-02', '-' || i || ' minutes') FROM n",
        );
        app.open(route.clone());
        show_sidebar(&app);
        resize(&app, 709., 500.);
        let find = |label: &str| {
            let tree = app.tree();
            let list = tree.find(Role::List, "Folders");
            list.try_find(Role::Button, label)
                .map(|row| (row.id, row.raw().bounds().unwrap()))
        };
        let expect_focus = |label: &str| {
            let tree = app.tree();
            assert_eq!(tree.focused().label(), label, "on {route:?}");
            let row = tree.focused().raw().bounds().unwrap();
            let list = tree.find(Role::List, "Folders").raw().bounds().unwrap();
            assert!(
                row.y0 >= list.y0 && row.y1 <= list.y1,
                "{label} at {row:?} outside {list:?} on {route:?}"
            );
            assert_eq!(current_route(&app), route);
        };
        app.focus(find("Hiring").unwrap().0);
        app.key_press("right");
        app.until("the first notes", |_| find("Candidate 049"));

        for (last, next, after) in [
            ("Candidate 049", "Candidate 050", "Candidate 051"),
            ("Candidate 099", "Candidate 100", "Candidate 101"),
        ] {
            app.focus(find(last).unwrap().0);
            app.key_press("tab");
            expect_focus("Show more");
            app.key_press("enter");
            app.until("the next notes", |_| find(next));
            expect_focus(next);
            app.key_press("shift-tab");
            expect_focus(last);
            app.key_press("tab");
            expect_focus(next);
            app.key_press("tab");
            expect_focus(after);
        }
        assert!(find("Show more").is_none());

        app.focus(find("Hiring").unwrap().0);
        app.key_press("left");
        app.key_press("right");
        app.until("the first notes again", |_| find("Show more"));
        app.focus(find("Candidate 049").unwrap().0);
        app.key_press("tab");
        let (_, more) = find("Show more").unwrap();
        app.click(center(more));
        app.until("the notes after a click", |_| find("Candidate 050"));
        assert_eq!(app.tree().focused().label(), "Show more");
        assert_eq!(find("Candidate 050").unwrap().1, more);
    }
}

#[test]
fn a_shorter_window_keeps_the_keyboard_focused_folder_in_view() {
    for route in [Route::Home, Route::Folder("f-research".into())] {
        let app = Harness::start();
        seed(
            &app,
            "WITH RECURSIVE n(i) AS (SELECT 10 UNION ALL SELECT i + 1 FROM n WHERE i < 29)
             INSERT INTO folders (id, path) SELECT 'f-' || i, 'Team ' || i FROM n",
        );
        app.open(route.clone());
        show_sidebar(&app);
        resize(&app, 709., 860.);
        app.until("the added folders", |tree| {
            tree.try_find(Role::Button, "Team 29").map(|_| ())
        });
        let bounds = |label: &str| {
            let tree = app.tree();
            let list = tree.find(Role::List, "Folders");
            let row = list.find(Role::Button, label).raw().bounds().unwrap();
            (row, list.raw().bounds().unwrap())
        };
        let in_view = |label: &str| {
            let (row, list) = bounds(label);
            row.y0 >= list.y0 && row.y1 <= list.y1
        };

        app.focus(app.tree().find(Role::Button, "Team 28").id);
        app.keys(&["tab", "tab"]);
        assert_eq!(app.tree().focused().label(), "Team 29");
        app.pointer([gpui::PlatformInput::MouseMove(gpui::MouseMoveEvent {
            position: gpui::point(gpui::px(600.), gpui::px(300.)),
            pressed_button: None,
            modifiers: gpui::Modifiers::default(),
        })]);
        for height in [860., 700., 500.] {
            resize(&app, 709., height);
            assert!(in_view("Team 29"), "{height} on {route:?}");
        }
        assert_eq!(app.tree().focused().label(), "Team 29");

        app.wheel(center(bounds("Clients").1), 1000.);
        let (scrolled, _) = bounds("Clients");
        resize(&app, 709., 480.);
        assert_eq!(bounds("Clients").0, scrolled, "the wheel wins on {route:?}");

        resize(&app, 709., 860.);
        app.focus(app.tree().find(Role::Button, "Team 27").id);
        app.keys(&["tab", "tab"]);
        app.click(center(bounds("Team 28").0));
        assert_eq!(app.tree().focused().label(), "Team 28");
        resize(&app, 709., 500.);
        assert_eq!(bounds("Clients").0, scrolled, "a click on {route:?}");

        app.wheel(center(bounds("Clients").1), -1000.);
        app.focus(app.tree().find(Role::Button, "Team 17").id);
        app.keys(&["shift-tab", "shift-tab", "shift-tab", "shift-tab"]);
        assert_eq!(app.tree().focused().label(), "Team 15");
        seed(
            &app,
            "DELETE FROM folders WHERE id IN ('f-10', 'f-11', 'f-12')",
        );
        app.until("the shorter list", |tree| {
            tree.try_find(Role::Button, "Team 12")
                .is_none()
                .then_some(())
        });
        assert!(in_view("Team 15"), "a shorter list on {route:?}");
    }
}

#[test]
fn the_empty_sidebar_opens_on_request_and_creates_a_folder_without_leaving_home() {
    let app = Harness::start_with_fixtures(false);
    let tree = app.tree();
    assert!(tree.try_find(Role::Navigation, "Workspace").is_none());
    assert!(tree.try_find(Role::Button, "New folder").is_none());
    app.press(tree.find(Role::Button, "Show sidebar").id);
    let tree = app.tree();
    tree.find(Role::Button, "Settings");
    let toggle = tree
        .find(Role::Button, "Hide sidebar")
        .raw()
        .bounds()
        .unwrap();
    let add = tree
        .find(Role::Button, "New folder")
        .raw()
        .bounds()
        .unwrap();
    assert_eq!(toggle.size(), add.size());
    #[cfg(target_os = "macos")]
    {
        assert_eq!(center(toggle).y, center(add).y);
        assert!(toggle.x1 < add.x0);
    }
    app.click(center(add));
    let tree = app.tree();
    assert!(tree.root().items(Role::Dialog).is_empty());
    let name = tree
        .find(Role::List, "Folders")
        .find(Role::TextInput, "Folder name");
    assert_eq!(name.id, tree.focus);
    assert_eq!(name.value(), Some("New folder"));
    let selection = name.raw().text_selection().unwrap();
    assert_eq!(selection.anchor.character_index, 0);
    assert_eq!(selection.focus.character_index, "New folder".len());
    app.keys(&["d", "r", "a", "f", "t"]);
    assert_eq!(app.tree().focused().value(), Some("draft"));
    app.click(center(add));
    let tree = app.tree();
    let list = tree.find(Role::List, "Folders");
    assert_eq!(list.items(Role::TextInput).len(), 1);
    assert_eq!(tree.focused().value(), Some("draft"));
    app.key_press("escape");
    let tree = app.tree();
    let list = tree.find(Role::List, "Folders");
    assert!(list.items(Role::TextInput).is_empty());
    assert!(list.items(Role::Button).is_empty());
    app.press(app.tree().find(Role::Button, "New folder").id);
    app.keys(&["w", "o", "r", "k"]);
    app.key_press("enter");
    app.until("the created folder", |tree| {
        tree.try_find(Role::List, "Folders")?
            .try_find(Role::Button, "work")
            .map(|_| ())
    });
    assert_eq!(current_route(&app), Route::Home);
    let tree = app.tree();
    assert!(tree.root().items(Role::Dialog).is_empty());
    assert_eq!(
        tree.find(Role::List, "Folders")
            .items(Role::Button)
            .iter()
            .filter(|button| button.label() != "Folder actions")
            .count(),
        1
    );
}

#[test]
fn the_new_folder_button_opens_from_the_keyboard() {
    let app = Harness::start_with_fixtures(false);
    app.press(app.tree().find(Role::Button, "Show sidebar").id);
    for key in ["enter", "space"] {
        app.keys(&["tab"]);
        let tree = app.tree();
        assert_eq!(tree.focus, tree.find(Role::Button, "New folder").id);
        app.key_press(key);
        let tree = app.tree();
        assert_eq!(tree.focus, tree.find(Role::TextInput, "Folder name").id);
        app.key_press("escape");
    }
}

#[test]
fn the_share_dialog_keeps_tab_inside_and_returns_to_its_button() {
    use desktop_gpui::product::account::{self, Account, Claims, User};

    let app = Harness::start();
    let sign_in = |entitlements: Vec<String>| {
        let user = User {
            id: "7f1c2a9e-3b4d-4e5f-8a6b-9c0d1e2f3a4b".into(),
            email: None,
            created_at: None,
        };
        let account = Account {
            user: Some(user),
            claims: Some(Claims {
                entitlements,
                ..Claims::default()
            }),
            ..Account::default()
        };
        app.app.update(|cx| account::set(account, cx));
        app.settle();
    };
    let press = |key: &'static str| {
        app.key_press(key);
        let tree = app.tree();
        (tree.focused().role(), tree.focused().label().to_owned())
    };
    let route = Route::Folder("f-northwind".into());
    app.open(route.clone());

    sign_in(Vec::new());
    app.focus(app.tree().find(Role::Button, "Share").id);
    let dialog = (Role::Dialog, "Share this folder".to_owned());
    let share = (Role::Button, "Share".to_owned());
    assert_eq!(press("enter"), dialog);
    for key in ["tab", "tab", "shift-tab"] {
        assert_eq!(press(key), (Role::Button, "Upgrade to Pro".into()));
    }
    sign_in(vec!["hyprnote_pro".into()]);
    let tree = app.tree();
    assert_eq!(
        (tree.focused().role(), tree.focused().label().to_owned()),
        dialog,
        "focus stays in the dialog when the focused button goes away"
    );
    let library = (Role::ComboBox, "Team library".to_owned());
    let guest = (Role::TextInput, "Guest access".to_owned());
    let done = (Role::Button, "Done".to_owned());
    assert_eq!(press("shift-tab"), done);
    assert_eq!(press("tab"), library);
    assert_eq!(press("tab"), (Role::Button, "Add".into()));
    assert_eq!(press("tab"), guest);
    assert_eq!(
        press("tab"),
        done,
        "Invite is skipped until an email is typed"
    );
    assert_eq!(press("tab"), library);

    let team = || {
        let tree = app.tree();
        let value = tree.find(Role::ComboBox, "Team library").value();
        value.unwrap().to_owned()
    };
    press("enter");
    assert_eq!(press("down"), (Role::MenuItemCheckBox, "Lumen".into()));
    assert_eq!(press("escape"), library, "Escape closes only the list");
    assert_eq!(team(), "Not shared with a Team");
    press("enter");
    press("down");
    assert_eq!(press("enter"), library);
    assert_eq!(team(), "Lumen");
    press("enter");
    let seed = app
        .runtime
        .submit(|services| async move {
            for sql in [
                "INSERT INTO workspaces (id, kind, name) VALUES ('ws-cedar', 'shared', 'Cedar')",
                "INSERT INTO workspace_memberships (id, workspace_id, user_id)
                 VALUES ('m-cedar', 'ws-cedar', '7f1c2a9e-3b4d-4e5f-8a6b-9c0d1e2f3a4b')",
            ] {
                services
                    .executor
                    .execute(sql.into(), vec![])
                    .await
                    .map_err(|error| {
                        desktop_runtime::ServiceError::Failed(error.to_string().into())
                    })?;
            }
            Ok(())
        })
        .unwrap();
    futures::executor::block_on(seed.receive()).unwrap();
    sign_in(vec!["hyprnote_pro".into(), "refreshed".into()]);
    app.until("the new Team", |tree| {
        tree.try_find(Role::MenuItemCheckBox, "Cedar").map(|_| ())
    });
    press("enter");
    assert_eq!(team(), "Lumen", "a new Team does not move the highlight");
    press("enter");
    sign_in(Vec::new());
    assert_eq!(press("escape"), share, "the open list goes with the form");
    assert_eq!(current_route(&app), route);
}

#[test]
fn a_new_folder_accepts_the_default_and_commits_only_nonempty_names_on_blur() {
    let app = Harness::start_with_fixtures(false);
    app.press(app.tree().find(Role::Button, "Show sidebar").id);
    let begin = || app.press(app.tree().find(Role::Button, "New folder").id);
    let outside = gpui::point(gpui::px(340.), gpui::px(150.));
    begin();
    app.key_press("enter");
    app.until("the default name", |tree| {
        tree.try_find(Role::List, "Folders")?
            .try_find(Role::Button, "New folder")
            .map(|_| ())
    });
    begin();
    assert_eq!(app.tree().focused().value(), Some("New folder 2"));
    app.click(outside);
    app.until("the unique name on blur", |tree| {
        tree.try_find(Role::List, "Folders")?
            .try_find(Role::Button, "New folder 2")
            .map(|_| ())
    });
    begin();
    app.key_press("backspace");
    assert_eq!(app.tree().focused().value(), Some(""));
    app.click(outside);
    let tree = app.tree();
    let folders = tree.find(Role::List, "Folders");
    assert_eq!(
        folders
            .items(Role::Button)
            .iter()
            .filter(|button| button.label() != "Folder actions")
            .count(),
        2
    );
    assert!(folders.items(Role::TextInput).is_empty());
}

#[test]
fn a_case_only_folder_conflict_leaves_the_name_selected_for_correction() {
    let app = Harness::start();
    show_sidebar(&app);
    app.press(app.tree().find(Role::Button, "New folder").id);
    app.keys(&["c", "l", "i", "e", "n", "t", "s"]);
    app.key_press("enter");
    assert_eq!(app.tree().focused().value(), Some("clients"));
    app.keys(&["a", "c", "m", "e"]);
    assert_eq!(app.tree().focused().value(), Some("acme"));
    app.key_press("enter");
    app.until("the corrected folder", |tree| {
        tree.try_find(Role::List, "Folders")?
            .try_find(Role::Button, "acme")
            .map(|_| ())
    });
}

#[test]
fn leaving_a_cleared_draft_by_clicking_a_folder_opens_that_folder() {
    let app = Harness::start();
    show_sidebar(&app);
    app.press(app.tree().find(Role::Button, "New folder").id);
    app.key_press("backspace");
    let tree = app.tree();
    let folder = tree
        .find(Role::List, "Folders")
        .find(Role::Button, "Clients");
    app.click(center(folder.raw().bounds().unwrap()));
    assert_eq!(current_route(&app), Route::Home);
    let tree = app.tree();
    let folders = tree.find(Role::List, "Folders");
    assert_eq!(folders.find(Role::Button, "Clients").expanded(), Some(true));
    folders.find(Role::Button, "Northwind");
    assert!(
        app.tree()
            .find(Role::List, "Folders")
            .items(Role::TextInput)
            .is_empty()
    );
}

#[test]
fn a_scrolled_folder_tree_reveals_the_input_then_the_saved_row() {
    let app = Harness::start();
    let seed = app
        .runtime
        .submit(|services| async move {
            let sql = "WITH RECURSIVE n(i) AS (VALUES (1) UNION ALL SELECT i+1 FROM n WHERE i < 40)
                   INSERT INTO folders (id, path) SELECT 'test-' || i, 'Item ' || i FROM n";
            services
                .executor
                .execute(sql.into(), vec![])
                .await
                .map_err(|error| desktop_runtime::ServiceError::Failed(error.to_string().into()))
        })
        .unwrap();
    futures::executor::block_on(seed.receive()).unwrap();
    show_sidebar(&app);
    app.until("the longer folder list", |tree| {
        tree.try_find(Role::Button, "Item 1").map(|_| ())
    });
    let list = app
        .tree()
        .find(Role::List, "Folders")
        .raw()
        .bounds()
        .unwrap();
    app.scroll_at(center(list), -2000.);
    let visible = |role, name| {
        app.tree()
            .try_find(role, name)
            .and_then(|node| node.raw().bounds())
            .is_some_and(|bounds| bounds.y0 >= list.y0 && bounds.y1 <= list.y1)
    };
    assert!(!visible(Role::Button, "Clients"));
    app.press(app.tree().find(Role::Button, "New folder").id);
    assert!(visible(Role::TextInput, "Folder name"));
    app.keys(&["z", "e", "d"]);
    app.key_press("enter");
    app.until("the saved row in view", |tree| {
        let bounds = tree.try_find(Role::Button, "zed")?.raw().bounds()?;
        (bounds.y0 >= list.y0 && bounds.y1 <= list.y1).then_some(())
    });
}

#[test]
fn the_folder_sidebar_stays_closed_until_requested_as_folders_come_and_go() {
    use desktop_gpui::workspace::folders;
    let app = Harness::start_with_fixtures(false);
    app.tree().find(Role::Button, "Show sidebar");
    app.open(Route::Folders);
    futures::executor::block_on(
        folders::create(&app.runtime, "Ideas".into())
            .unwrap()
            .receive(),
    )
    .unwrap();
    app.until("Ideas in the folder manager", |tree| {
        tree.try_find(Role::List, "Folders")?
            .try_find(Role::Button, "Ideas")
            .map(|_| ())
    });
    app.open(Route::Home);
    let tree = app.tree();
    assert!(tree.try_find(Role::Navigation, "Workspace").is_none());
    app.press(tree.find(Role::Button, "Show sidebar").id);
    app.tree()
        .find(Role::List, "Folders")
        .find(Role::Button, "Ideas");
    futures::executor::block_on(
        folders::delete(&app.runtime, "Ideas".into(), None)
            .unwrap()
            .receive(),
    )
    .unwrap();
    app.until("Ideas gone from the open sidebar", |tree| {
        tree.try_find(Role::List, "Folders")?
            .try_find(Role::Button, "Ideas")
            .is_none()
            .then_some(())
    });
    app.tree().find(Role::Button, "Hide sidebar");
}

#[test]
fn the_delete_folder_dialog_keeps_tab_inside_and_returns_focus() {
    let app = Harness::start();
    let press = |keys: &[&'static str]| {
        for key in keys {
            app.key_press(key);
        }
        let tree = app.tree();
        (tree.focused().role(), tree.focused().label().to_owned())
    };
    let button = |label: &str| (Role::Button, label.to_owned());
    let research = |tree: &crate::tree::Tree| {
        tree.find(Role::List, "Folders")
            .try_find(Role::Button, "Research")
            .map(|row| row.find(Role::Button, "Folder actions").id)
    };
    let ask = || {
        let actions = research(&app.tree()).unwrap();
        app.focus(actions);
        let (role, _) = press(&["enter", "up", "enter", "enter", "space"]);
        assert_eq!(role, Role::Dialog, "opening it chooses nothing");
        actions
    };

    app.open(Route::Folders);
    let actions = ask();
    let warning = desktop_gpui::i18n::t_resolved_for(
        "en",
        "Notes stay in All notes. Materials in this folder will be deleted.",
    );
    assert_eq!(
        app.tree()
            .find(Role::Dialog, "Delete folder")
            .children()
            .iter()
            .map(|node| (node.role(), node.value().unwrap_or(node.label()).to_owned()))
            .collect::<Vec<_>>(),
        [
            (Role::Label, warning.text.to_owned()),
            button("Cancel"),
            button("Delete folder"),
        ]
    );
    assert_eq!(press(&["tab"]), button("Cancel"));
    let cancel = app.tree().focus;
    assert_eq!(press(&["tab"]), button("Delete folder"));
    assert_eq!(press(&["tab"]), button("Cancel"));
    assert_eq!(press(&["shift-tab"]), button("Delete folder"));
    press(&["escape"]);
    assert_eq!(app.tree().focus, actions);

    ask();
    assert_eq!(press(&["tab"]), button("Cancel"));
    assert_ne!(
        app.tree().focus,
        cancel,
        "Orca stays silent on a control that returns under its old ID"
    );
    press(&["enter"]);
    assert_eq!(app.tree().focus, actions);
    assert!(app.tree().root().items(Role::Dialog).is_empty());

    app.open(Route::Home);
    show_sidebar(&app);
    let actions = ask();
    press(&["escape"]);
    assert_eq!(app.tree().focus, actions);
    ask();
    press(&["tab", "tab", "enter"]);
    app.until("the folder to be deleted", |tree| {
        research(tree).is_none().then_some(())
    });
    assert!(app.tree().root().items(Role::Dialog).is_empty());
}

#[test]
fn search_folders_asks_before_deleting_a_folder_before_any_folder_is_open() {
    let app = Harness::start();
    app.open(Route::Folders);
    let research = |app: &Harness| {
        app.tree()
            .find(Role::List, "Folders")
            .find(Role::Button, "Research")
            .raw()
            .bounds()
            .unwrap()
    };
    let delete = |app: &Harness| {
        app.press(app.tree().find(Role::MenuItem, "Delete folder").id);
        let tree = app.tree();
        let dialogs = tree.root().items(Role::Dialog);
        assert_eq!(dialogs.len(), 1);
        dialogs[0].find(Role::Button, "Delete folder");
        assert_eq!(current_route(app), Route::Folders);
    };

    app.press(
        app.tree()
            .find(Role::List, "Folders")
            .find(Role::Button, "Research")
            .find(Role::Button, "Folder actions")
            .id,
    );
    delete(&app);
    app.keys(&["escape"]);
    assert!(app.tree().root().items(Role::Dialog).is_empty());

    app.right_click(center(research(&app)));
    delete(&app);
    app.press(
        app.tree().root().items(Role::Dialog)[0]
            .find(Role::Button, "Cancel")
            .id,
    );
    assert!(app.tree().root().items(Role::Dialog).is_empty());
    app.tree()
        .find(Role::List, "Folders")
        .find(Role::Button, "Research");
    assert_eq!(current_route(&app), Route::Folders);
}

#[test]
fn a_folder_note_blocked_by_unsaved_edits_does_not_keep_the_sidebar_for_a_later_open() {
    let app = Harness::start();
    let set_dirty = |dirty: bool| {
        app.app.update(|cx| {
            app.window
                .update(cx, |root, _, cx| {
                    root.workspace().clone().update(cx, |workspace, cx| {
                        workspace.set_session_dirty(SessionId("s-korean".into()), dirty, cx)
                    })
                })
                .unwrap()
        });
        app.settle();
    };
    show_sidebar(&app);
    app.press(
        app.tree()
            .find(Role::Navigation, "Workspace")
            .find(Role::Button, "Research")
            .id,
    );
    set_dirty(true);
    app.press(
        app.tree()
            .find(Role::Navigation, "Workspace")
            .find(Role::Button, "Weekly product sync")
            .id,
    );
    assert_eq!(current_route(&app), Route::Home);
    set_dirty(false);

    app.open(Route::Session(SessionId("s-sync".into())));
    assert!(app.tree().try_find(Role::Navigation, "Workspace").is_none());
}

#[test]
fn an_open_folder_lists_a_note_moved_into_it() {
    let app = Harness::start();
    show_sidebar(&app);
    app.press(
        app.tree()
            .find(Role::Navigation, "Workspace")
            .find(Role::Button, "Research")
            .id,
    );
    app.until("Research notes", |tree| {
        tree.try_find(Role::Navigation, "Workspace")?
            .try_find(Role::Button, "Weekly product sync")
            .map(|_| ())
    });
    futures::executor::block_on(
        app.runtime
            .submit(|services| async move {
                services
                    .executor
                    .execute(
                        "UPDATE sessions SET folder_path = 'Research' WHERE id = 's-korean'".into(),
                        vec![],
                    )
                    .await
                    .map_err(|error| {
                        desktop_runtime::ServiceError::Failed(error.to_string().into())
                    })
            })
            .unwrap()
            .receive(),
    )
    .unwrap();
    app.until("the moved note in Research", |tree| {
        tree.try_find(Role::Navigation, "Workspace")?
            .try_find(Role::Button, "주간 회의록")
            .map(|_| ())
    });
}

#[test]
fn an_open_folder_catches_up_after_a_refresh_meets_a_full_queue() {
    let app = Harness::start();
    show_sidebar(&app);
    app.press(
        app.tree()
            .find(Role::Navigation, "Workspace")
            .find(Role::Button, "Research")
            .id,
    );
    app.until("Research notes", |tree| {
        tree.try_find(Role::Navigation, "Workspace")?
            .try_find(Role::Button, "Weekly product sync")
            .map(|_| ())
    });
    let mut changes = futures::executor::block_on(
        app.runtime
            .watch_changes(
                "SELECT EXISTS(SELECT 1 FROM sessions) AS sessions".into(),
                vec![],
            )
            .unwrap()
            .receive(),
    )
    .unwrap();
    while changes.snapshots.borrow_and_update().sequence == 0 {
        futures::executor::block_on(changes.snapshots.changed()).unwrap();
    }
    futures::executor::block_on(
        app.runtime
            .submit(|services| async move {
                services
                    .executor
                    .execute(
                        "UPDATE sessions SET folder_path = 'Research' WHERE id = 's-korean'".into(),
                        vec![],
                    )
                    .await
                    .map_err(|error| {
                        desktop_runtime::ServiceError::Failed(error.to_string().into())
                    })
            })
            .unwrap()
            .receive(),
    )
    .unwrap();
    futures::executor::block_on(changes.snapshots.changed()).unwrap();
    let (release, held) = futures::channel::oneshot::channel::<()>();
    let (started, blocking) = futures::channel::oneshot::channel::<()>();
    let blocker = app
        .runtime
        .submit(move |_| async move {
            let _ = started.send(());
            let _ = held.await;
            Ok(())
        })
        .unwrap();
    futures::executor::block_on(blocking).unwrap();
    let mut queued = Vec::new();
    while let Ok(reply) = app.runtime.submit(|_| async { Ok(()) }) {
        queued.push(reply);
    }
    app.settle();
    release.send(()).unwrap();
    futures::executor::block_on(blocker.receive()).unwrap();
    for reply in queued {
        futures::executor::block_on(reply.receive()).unwrap();
    }
    app.until("the moved note in Research", |tree| {
        tree.try_find(Role::Navigation, "Workspace")?
            .try_find(Role::Button, "주간 회의록")
            .map(|_| ())
    });
}

#[test]
fn a_folder_that_cannot_be_read_does_not_hold_up_other_folders() {
    let app = Harness::start();
    futures::executor::block_on(
        app.runtime
            .submit(|services| async move {
                services
                    .executor
                    .execute(
                        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 60)
                         INSERT INTO sessions (id, title, folder_path)
                         SELECT 's-huge-' || i, replace(hex(zeroblob(200000)), '0', 'x'), 'Huge' FROM n"
                            .into(),
                        vec![],
                    )
                    .await
                    .map_err(|error| desktop_runtime::ServiceError::Failed(error.to_string().into()))
            })
            .unwrap()
            .receive(),
    )
    .unwrap();
    show_sidebar(&app);
    let open = |app: &Harness, name: &str| {
        let id = app.until(name, |tree| {
            tree.try_find(Role::Navigation, "Workspace")?
                .try_find(Role::Button, name)
                .map(|node| node.id)
        });
        app.press(id);
    };
    open(&app, "Huge");
    app.settle();
    open(&app, "Research");
    app.until("Research notes", |tree| {
        tree.try_find(Role::Navigation, "Workspace")?
            .try_find(Role::Button, "Weekly product sync")
            .map(|_| ())
    });
    futures::executor::block_on(
        app.runtime
            .submit(|services| async move {
                services
                    .executor
                    .execute(
                        "UPDATE sessions SET folder_path = 'Research' WHERE id = 's-korean'".into(),
                        vec![],
                    )
                    .await
                    .map_err(|error| {
                        desktop_runtime::ServiceError::Failed(error.to_string().into())
                    })
            })
            .unwrap()
            .receive(),
    )
    .unwrap();
    app.until("the moved note in Research", |tree| {
        tree.try_find(Role::Navigation, "Workspace")?
            .try_find(Role::Button, "주간 회의록")
            .map(|_| ())
    });
}

#[test]
fn note_find_does_not_take_focus_from_new_folder() {
    let app = Harness::start();
    let note = Route::Session(SessionId("s-sync".into()));
    app.open(note.clone());
    app.keys(&["secondary-\\"]);
    app.press(app.tree().find(Role::Button, "New folder").id);
    let tree = app.tree();
    assert_eq!(tree.focused().role(), Role::TextInput);
    app.keys(&["secondary-f"]);
    assert_eq!(app.tree().focus, tree.focus);
    app.set_value(tree.focus, "Ideas");
    app.key_press("enter");
    app.until("Ideas in the sidebar", |tree| {
        tree.try_find(Role::List, "Folders")?
            .try_find(Role::Button, "Ideas")
            .map(|_| ())
    });
    assert_eq!(current_route(&app), note);
}

#[test]
fn sidebar_names_its_controls_and_lists_the_timeline() {
    let app = Harness::start();
    let tree = app.tree();
    for name in ["Show sidebar", "Record"] {
        assert!(tree.find(Role::Button, name).clickable(), "{name}");
    }
    assert!(tree.try_find(Role::Navigation, "Workspace").is_none());
    show_sidebar(&app);
    let tree = app.tree();
    let navigation = tree.find(Role::Navigation, "Workspace");
    assert_eq!(
        navigation.find(Role::Button, "Settings").selected(),
        Some(false)
    );
    let timeline = tree.find(Role::List, "Timeline");
    let rows = timeline.items(Role::Button);
    assert!(
        rows.iter()
            .any(|row| row.label().contains("Welcome to Anarlog")),
        "{}",
        timeline.outline()
    );
    tree.find(Role::Heading, "Upcoming");
    timeline.find(Role::Heading, "Today");
    assert!(timeline.try_find(Role::Heading, "Past notes").is_none());
    let upcoming = timeline.find(Role::List, "Upcoming");
    let meetings = upcoming.items(Role::Button);
    assert!(
        meetings[0].label().starts_with("Platform sync, "),
        "{}",
        upcoming.outline()
    );
    assert!(
        meetings
            .iter()
            .any(|meeting| meeting.label().starts_with("Partner check-in, ")),
        "{}",
        upcoming.outline()
    );
    assert!(
        !meetings
            .iter()
            .any(|meeting| meeting.label().contains("Welcome to Anarlog")),
        "a past note stays out of Upcoming"
    );

    let row = rows
        .iter()
        .find(|row| row.label().starts_with("Design standup, "))
        .unwrap()
        .id;
    app.press(row);
    let tree = app.tree();
    assert!(tree.try_find(Role::List, "Timeline").is_none());
    assert!(tree.try_find(Role::Navigation, "Workspace").is_none());
    assert_eq!(
        tree.root().items(Role::TextInput)[0].value(),
        Some("Design standup")
    );
    app.press(tree.find(Role::Button, "Home").id);
    app.tree().find(Role::List, "Timeline");
}

#[test]
fn the_timeline_scenario_passes_either_side_of_midnight() {
    for (hour, minute) in [(23, 59), (0, 30)] {
        let output = desktop_gpui::platform::process::command(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "scenarios::sidebar_names_its_controls_and_lists_the_timeline",
            ])
            .env("TZ", zone_where_it_is(hour, minute))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "at {hour:02}:{minute:02}: {}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
}

fn zone_where_it_is(hour: i64, minute: i64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let west = now % 86_400 - (hour * 3600 + minute * 60);
    let sign = if west < 0 { '-' } else { '+' };
    let west = west.unsigned_abs();
    format!(
        "ANLG{sign}{:02}:{:02}:{:02}",
        west / 3600,
        west / 60 % 60,
        west % 60
    )
}

#[test]
fn the_dock_leads_with_record_on_home_and_stop_on_the_note_it_opens() {
    let _capture_lock = futures::executor::block_on(CAPTURE_TEST_LOCK.lock());
    let app = Harness::start();
    let tree = app.tree();
    for name in ["Search", "Sort notes"] {
        assert!(tree.try_find(Role::Button, name).is_none(), "{name}");
    }
    let bounds = |tree: &crate::tree::Tree, name| {
        tree.find(Role::Button, name)
            .raw()
            .bounds()
            .expect("a laid-out button")
    };
    let (record, ask) = (bounds(&tree, "Record"), bounds(&tree, "Ask anything"));
    assert!(
        ((record.y0 + record.y1) - (ask.y0 + ask.y1)).abs() < 2. && record.x1 <= ask.x0,
        "{record:?} {ask:?}"
    );

    let new_note = || {
        app.keys(&[if cfg!(target_os = "macos") {
            "cmd-n"
        } else {
            "ctrl-n"
        }])
    };
    let notes = note_count(&app);
    new_note();
    assert!(
        matches!(current_route(&app), Route::Session(_)),
        "{:?}",
        current_route(&app)
    );
    assert_eq!(note_count(&app), notes + 1);

    let tree = app.until("the recording", |tree| {
        tree.try_find(Role::Button, "Stop")?;
        Some(app.tree())
    });
    assert!(
        tree.try_find(Role::Button, "Record").is_none(),
        "{}",
        tree.outline()
    );
    let (stop, ask_on_note) = (bounds(&tree, "Stop"), bounds(&tree, "Ask anything"));
    assert!(
        ((stop.y0 + stop.y1) - (ask_on_note.y0 + ask_on_note.y1)).abs() < 2.
            && stop.x1 <= ask_on_note.x0,
        "{stop:?} {ask_on_note:?}"
    );
    new_note();
    assert_eq!(note_count(&app), notes + 2);

    app.chat(|chat, window, cx| {
        chat.event(
            desktop_gpui::chat::state::ChatEvent::OpenRightPanel,
            window,
            cx,
        )
    });
    app.tree().find(Role::Button, "Record");
}

#[test]
fn the_end_of_a_long_note_clears_a_floating_record_bar_and_only_that() {
    use desktop_gpui::chat::state::ChatEvent;

    let app = Harness::start();
    app.open(Route::Session(SessionId("s-typography".into())));
    let end = |event| {
        app.chat(|chat, window, cx| {
            window.resize(gpui::size(gpui::px(910.), gpui::px(400.)));
            window.bounds_changed(cx);
            chat.event(event, window, cx);
        });
        let editor = |tree: &crate::tree::Tree| {
            tree.root().items(Role::MultilineTextInput)[0]
                .raw()
                .bounds()
                .unwrap()
        };
        let at = center(editor(&app.tree()));
        app.scroll_at(at, -2000.);
        app.scroll_at(at, -2000.);
        let tree = app.tree();
        let code = tree
            .find(Role::Code, "let note = open(session);\nnote.save();")
            .raw()
            .bounds()
            .unwrap();
        let record = tree.find(Role::Button, "Record").raw().bounds().unwrap();
        (code.y1, editor(&tree).y1, record)
    };

    let (code, bottom, record) = end(ChatEvent::OpenRightPanel);
    assert!(bottom <= record.y0, "{bottom} {record:?}");
    let tail = bottom - code;
    let (code, _, record) = end(ChatEvent::Close);
    assert!(code + tail <= record.y0, "{code} + {tail} {record:?}");
}

#[test]
fn the_home_dock_names_the_ask_and_record_shortcuts() {
    let app = Harness::start();
    let tree = app.tree();
    let (ask, record) = if cfg!(target_os = "macos") {
        ("⌘J", "⌘N")
    } else {
        ("Ctrl+J", "Ctrl+N")
    };
    assert_eq!(
        tree.find(Role::Button, "Ask anything")
            .raw()
            .keyboard_shortcut(),
        Some(ask)
    );
    assert_eq!(
        tree.find(Role::Button, "Record").raw().keyboard_shortcut(),
        Some(record)
    );

    app.app.update(|cx| {
        app.window
            .update(cx, |root, _, cx| {
                root.workspace().clone().update(cx, |_, cx| {
                    cx.emit(desktop_gpui::workspace::WorkspaceAction::OpenNoteWindow(
                        SessionId("s-sync".into()),
                    ))
                })
            })
            .unwrap()
    });
    app.settle();
    let main: gpui::AnyWindowHandle = app.window.into();
    let note = app
        .app
        .update(|cx| cx.windows().into_iter().find(|window| *window != main))
        .expect("the note window");
    let tree = app.window_tree(note);
    assert_eq!(
        tree.find(Role::Button, "Ask anything")
            .raw()
            .keyboard_shortcut(),
        None,
        "{}",
        tree.outline()
    );
}

#[test]
fn going_home_while_new_note_waits_on_the_title_save_creates_no_note() {
    let _capture_lock = futures::executor::block_on(CAPTURE_TEST_LOCK.lock());
    let app = Harness::start();
    let new_note = if cfg!(target_os = "macos") {
        "cmd-n"
    } else {
        "ctrl-n"
    };
    app.keys(&[new_note]);
    let notes = note_count(&app);
    app.set_value(
        app.tree().find(Role::TextInput, "Session title").id,
        "Vendor sync",
    );
    let (release, held) = futures::channel::oneshot::channel::<()>();
    let hold = app
        .runtime
        .submit(move |_| async move {
            let _ = held.await;
            Ok(())
        })
        .unwrap();
    app.keys(&[new_note]);
    app.open(Route::Home);
    release.send(()).unwrap();
    futures::executor::block_on(hold.receive()).unwrap();
    app.settle();

    assert_eq!(current_route(&app), Route::Home);
    assert_eq!(note_count(&app), notes);
}

#[test]
fn text_typed_in_a_new_note_before_it_is_stored_is_kept_and_saved() {
    for refused in [false, true] {
        let _capture_lock = futures::executor::block_on(CAPTURE_TEST_LOCK.lock());
        let app = Harness::start();
        let sql = |sql: &'static str| {
            let reply = app.runtime.submit(move |services| async move {
                services
                    .executor
                    .execute(sql.into(), vec![])
                    .await
                    .map_err(|error| {
                        desktop_runtime::ServiceError::Failed(error.to_string().into())
                    })
            });
            futures::executor::block_on(reply.unwrap().receive()).unwrap()
        };
        let notes = note_count(&app);
        if refused {
            sql("CREATE TRIGGER refuse_note BEFORE INSERT ON sessions
                 BEGIN SELECT RAISE(ABORT, 'disk is full'); END");
        }
        let (release, held) = futures::channel::oneshot::channel::<()>();
        let hold = app
            .runtime
            .submit(move |_| async move {
                let _ = held.await;
                Ok(())
            })
            .unwrap();
        app.keys(&["secondary-n"]);
        let typed = current_route(&app);
        app.keys(&["b", "u", "d", "g", "e", "t"]);
        assert!(
            app.tree().outline().contains("budget"),
            "{}",
            app.tree().outline()
        );
        release.send(()).unwrap();
        futures::executor::block_on(hold.receive()).unwrap();
        app.settle();
        if refused {
            assert!(app.tree().outline().contains("budget"));
            sql("DROP TRIGGER refuse_note");
            app.keys(&["secondary-n"]);
            assert_ne!(current_route(&app), typed);
            app.until("both notes stored", |_| {
                (note_count(&app) == notes + 2).then_some(())
            });
            app.open(typed);
        }
        app.until("the typed text stored", |tree| {
            if refused && let Some(keep) = tree.try_find(Role::Button, "Keep this version") {
                app.press(keep.id);
            }
            (!sql("SELECT id FROM session_documents WHERE body LIKE '%budget%'").is_empty())
                .then_some(())
        });
    }
}

pub(crate) fn note_count(app: &Harness) -> i64 {
    let reply = app
        .runtime
        .submit(|services| async move {
            services
                .executor
                .execute(
                    "SELECT COUNT(*) AS notes FROM sessions WHERE deleted_at IS NULL".into(),
                    vec![],
                )
                .await
                .map_err(|error| desktop_runtime::ServiceError::Failed(error.to_string().into()))
        })
        .unwrap();
    futures::executor::block_on(reply.receive()).unwrap()[0]["notes"]
        .as_i64()
        .unwrap()
}

#[test]
fn scroll_to_top_shows_past_a_screen_of_notes_and_takes_the_keyboard_back_to_the_top() {
    let app = Harness::start();
    let tree = app.tree();
    tree.find(Role::Heading, "Upcoming");
    assert!(
        tree.try_find(Role::Button, "Scroll to top").is_none(),
        "{}",
        tree.outline()
    );

    let calendar = tree
        .find(Role::Button, "Open calendar")
        .raw()
        .bounds()
        .unwrap();
    app.scroll(-100.);
    app.tree().find(Role::Button, "Open calendar");
    app.scroll(-2000.);
    app.scroll(-2000.);
    let tree = app.tree();
    assert!(tree.try_find(Role::Heading, "Upcoming").is_none());
    let timeline = tree.find(Role::List, "Timeline").id;
    assert!(tree.try_find(Role::Button, "Open calendar").is_none());
    let back = tree.find(Role::Button, "Scroll to top");
    let bounds = back.raw().bounds().unwrap();
    assert_eq!((bounds.x1, bounds.y0), (calendar.x1, calendar.y0));
    let button = back.id;
    app.focus(timeline);
    app.keys(&["tab"]);
    assert_eq!(app.tree().focus, button);
    app.key_press("enter");
    let tree = app.tree();
    tree.find(Role::Heading, "Upcoming");
    assert!(
        tree.try_find(Role::Button, "Scroll to top").is_none(),
        "{}",
        tree.outline()
    );
    assert_eq!(tree.focus, timeline);

    app.scroll(-2000.);
    app.scroll(-2000.);
    app.keys(&["tab"]);
    assert_eq!(app.tree().focus, button);
    app.scroll(2000.);
    let tree = app.tree();
    assert!(tree.try_find(Role::Button, "Scroll to top").is_none());
    assert_eq!(tree.focus, timeline, "{}", tree.outline());
}

#[test]
fn enter_on_scroll_to_top_leaves_the_selected_note_closed() {
    let app = Harness::start();
    app.scroll(-2000.);
    app.scroll(-2000.);
    app.focus(app.tree().find(Role::List, "Timeline").id);
    app.keys(&["shift-down", "tab"]);
    let tree = app.tree();
    assert_eq!(tree.focus, tree.find(Role::Button, "Scroll to top").id);
    app.key_press("enter");
    assert_eq!(current_route(&app), Route::Home);
    app.tree().find(Role::Heading, "Upcoming");
}

#[test]
fn clicking_scroll_to_top_does_not_open_the_note_under_it() {
    let app = Harness::start();
    let timeline = app
        .tree()
        .find(Role::List, "Timeline")
        .raw()
        .bounds()
        .unwrap();
    app.scroll(-timeline.height() as f32 - 10.);
    let button = app
        .tree()
        .find(Role::Button, "Scroll to top")
        .raw()
        .bounds()
        .unwrap();
    let point = center(button);
    scroll_until(&app, center(timeline), |tree| {
        note_at(tree, point).is_some()
    });
    app.click(point);
    assert_eq!(current_route(&app), Route::Home);
    let tree = app.tree();
    tree.find(Role::Heading, "Upcoming");
    tree.find(Role::Button, "Open calendar");
    assert!(tree.try_find(Role::Button, "Scroll to top").is_none());
}

#[test]
fn resizing_deep_in_home_keeps_scroll_to_top_in_the_header() {
    let app = Harness::start();
    app.scroll(-2000.);
    app.scroll(-2000.);
    app.tree().find(Role::Button, "Scroll to top");
    for width in [600., 910.] {
        app.app.update(|cx| {
            app.window
                .update(cx, |_, window, cx| {
                    window.resize(gpui::size(gpui::px(width), gpui::px(601.)));
                    window.bounds_changed(cx);
                })
                .unwrap()
        });
        app.settle();
        app.tree().find(Role::Button, "Scroll to top");
    }
}

#[test]
fn a_meeting_in_upcoming_opens_its_note_which_takes_its_place() {
    let app = Harness::start();
    let meeting = app
        .tree()
        .find(Role::List, "Upcoming")
        .items(Role::Button)
        .iter()
        .find(|meeting| meeting.label().starts_with("Platform sync, "))
        .unwrap()
        .id;
    app.press(meeting);
    let tree = app.tree();
    assert_eq!(
        tree.root()
            .items(Role::TextInput)
            .first()
            .and_then(|title| title.value()),
        Some("Platform sync"),
        "{}",
        tree.outline()
    );
    app.press(tree.find(Role::Button, "Home").id);
    let tree = app.tree();
    let upcoming = tree.find(Role::List, "Upcoming");
    let meetings = upcoming.items(Role::Button);
    assert_eq!(
        meetings
            .iter()
            .filter(|meeting| meeting.label().starts_with("Platform sync, "))
            .count(),
        1,
        "{}",
        upcoming.outline()
    );
}

#[test]
fn a_click_on_the_ask_bar_opens_chat_and_not_the_note_beneath() {
    let app = Harness::start();
    let bar = app
        .tree()
        .find(Role::Button, "Ask anything")
        .raw()
        .bounds()
        .expect("a laid-out Ask bar");
    let x = gpui::px(bar.x0 as f32 + 40.);
    let margin = gpui::point(x, gpui::px(bar.y0 as f32 - 4.));
    let notes = center(
        app.tree()
            .find(Role::List, "Timeline")
            .raw()
            .bounds()
            .unwrap(),
    );
    scroll_until(&app, notes, |tree| note_at(tree, margin).is_some());
    let first = note_at(&app.tree(), margin).unwrap();
    scroll_until(&app, notes, |tree| {
        note_at(tree, margin).is_some_and(|note| note != first)
    });

    app.click(margin);
    assert_eq!(current_route(&app), Route::Home);
    app.click(gpui::point(x, center(bar).y));
    app.tree().find(Role::Complementary, "Chat");
    assert_eq!(current_route(&app), Route::Home);
}

#[test]
fn a_click_on_the_pinned_heading_does_not_open_the_note_under_it() {
    let app = Harness::start();
    let timeline = app
        .tree()
        .find(Role::List, "Timeline")
        .raw()
        .bounds()
        .expect("a laid-out timeline");
    let heading = gpui::point(
        gpui::px(((timeline.x0 + timeline.x1) / 2.) as f32),
        gpui::px(timeline.y0 as f32 - 10.),
    );
    scroll_until(&app, center(timeline), |tree| {
        note_at(tree, heading).is_some_and(|note| {
            tree.try_find(Role::List, "Upcoming")
                .is_none_or(|upcoming| {
                    upcoming
                        .items(Role::Button)
                        .iter()
                        .all(|meeting| meeting.label() != note)
                })
        })
    });
    app.click(heading);
    assert_eq!(current_route(&app), Route::Home);

    let faded = gpui::point(heading.x, heading.y + gpui::px(40.));
    assert!(note_at(&app.tree(), faded).is_some());
    app.click(faded);
    assert_ne!(current_route(&app), Route::Home);
}

#[test]
fn a_click_on_a_stacked_toast_does_not_open_the_note_beneath() {
    let app = Harness::start();
    app.until("the startup notice", |tree| {
        tree.try_find(Role::Status, "Transcription provider needed")
            .map(|_| ())
    });
    app.app.update(|cx| {
        use desktop_gpui::application::toasts;
        toasts::show(toasts::Toast::info("Moved to Archive").sticky(), cx);
        toasts::show(toasts::Toast::info("Saved to Clients").sticky(), cx);
    });
    app.settle();
    let tree = app.tree();
    let behind = tree
        .find(Role::Status, "Moved to Archive")
        .raw()
        .bounds()
        .expect("a laid-out toast");
    let front = tree
        .find(Role::Status, "Saved to Clients")
        .raw()
        .bounds()
        .expect("a laid-out toast");
    assert!(
        behind.y0 < front.y0,
        "the older toast peeks above the newer one"
    );
    let peek = gpui::point(
        gpui::px((front.x0.max(behind.x0) + 24.) as f32),
        gpui::px(((behind.y0 + front.y0) / 2.) as f32),
    );
    let timeline = center(tree.find(Role::List, "Timeline").raw().bounds().unwrap());
    let left = gpui::point(timeline.x - gpui::px(200.), timeline.y);
    scroll_until(&app, left, |tree| note_at(tree, peek).is_some());
    app.click(peek);
    assert_eq!(current_route(&app), Route::Home);

    app.hover(center(front));
    let tree = app.tree();
    let behind = tree
        .find(Role::Status, "Moved to Archive")
        .raw()
        .bounds()
        .unwrap();
    let front = tree
        .find(Role::Status, "Saved to Clients")
        .raw()
        .bounds()
        .unwrap();
    assert!(behind.y1 <= front.y0, "the hovered stack fans out");
}

#[test]
fn a_notice_behind_a_newer_one_is_not_announced_again() {
    use desktop_gpui::application::toasts::{self, Toast};

    let app = Harness::start();
    app.until("the startup notice", |tree| {
        tree.try_find(Role::Status, "Transcription provider needed")
            .map(|_| ())
    });
    let show = |names: &[&'static str]| {
        app.app.update(|cx| {
            toasts::dismiss("missing-stt", cx);
            for name in names {
                toasts::show(Toast::error(*name).id(*name).sticky(), cx);
            }
        })
    };
    let hide = |name: &str| {
        app.app.update(|cx| toasts::dismiss(name, cx));
        app.until("the dismissed notice", |tree| {
            tree.try_find(Role::Alert, name).is_none().then_some(())
        });
    };
    let shown = |name: &str| app.until(name, |tree| Some(tree.try_find(Role::Alert, name)?.id));

    show(&["Older"]);
    let older = shown("Older");
    let focus = app.tree().focus;
    show(&["Newer"]);
    shown("Newer");
    assert_eq!(shown("Older"), older, "behind the newer notice");
    let newer = app.tree().find(Role::Alert, "Newer").raw().bounds();
    app.hover(center(newer.unwrap()));
    assert_eq!(shown("Older"), older, "beside the newer notice");
    hide("Newer");
    assert_eq!(shown("Older"), older, "in front again");
    assert_eq!(app.tree().focus, focus);
    hide("Older");

    app.hover(gpui::point(gpui::px(1.), gpui::px(1.)));
    show(&["Never in front", "In front"]);
    let behind = shown("Never in front");
    hide("In front");
    assert_ne!(
        shown("Never in front"),
        behind,
        "its buttons are offered for the first time"
    );
}

#[test]
fn toasts_rest_near_the_bottom_edge_without_getting_in_the_way_of_chat() {
    use desktop_gpui::{
        application::toasts::{self, Toast},
        chat::state::ChatEvent,
    };
    use gpui::px;
    use std::{
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    const UNDO: &str = "Note deleted";
    const NOTICE: &str = "The interrupted recording could not be recovered";
    const HEIGHT: f32 = 606.;
    let app = Harness::start();
    app.until("the startup notice", |tree| {
        tree.try_find(Role::Status, "Transcription provider needed")
            .map(|_| ())
    });
    app.app.update(|cx| toasts::dismiss("missing-stt", cx));
    let ran = Arc::new(AtomicUsize::new(0));
    let counted = |toast: Toast, action: &'static str| {
        let ran = ran.clone();
        toast
            .id(action)
            .dismissible(false)
            .action(action, move |_, _| {
                ran.fetch_add(1, Ordering::SeqCst);
            })
    };
    let show = || {
        app.app.update(|cx| {
            let notice = Toast::warning(NOTICE).description("Anarlog retries at the next launch.");
            toasts::show(counted(notice.sticky(), "Discard"), cx);
            let undo = Toast::info(UNDO).duration(Duration::from_secs(600));
            toasts::show(counted(undo, "Undo"), cx);
        })
    };
    let hide = |id: &str| app.app.update(|cx| toasts::dismiss(id, cx));
    let bounds = |role, name| app.tree().find(role, name).raw().bounds().unwrap();
    let draft = || {
        let tree = app.tree();
        let field = tree.find(Role::MultilineTextInput, "Chat draft");
        (
            field.raw().bounds().unwrap(),
            field.value().unwrap().to_owned(),
        )
    };
    let start_of = |field: &gpui::accesskit::Rect| {
        gpui::point(px(field.x0 as f32 + 40.), px(field.y0 as f32 + 10.))
    };

    for width in [500., 1280.] {
        app.open(Route::Session(SessionId("s-critique".into())));
        resize(&app, width, HEIGHT);
        for event in [ChatEvent::Open, ChatEvent::OpenRightPanel] {
            for control in ["Edit summary", "Send message"] {
                app.chat(|chat, window, cx| {
                    chat.new_chat(cx);
                    chat.event(event, window, cx)
                });
                app.settle();
                app.click(center(draft().0));
                app.keys(&["x"]);
                app.settle();
                app.hover(gpui::point(px(8.), px(300.)));
                show();
                hide("Undo");
                app.settle();
                let notice = bounds(Role::Status, NOTICE);
                assert_eq!(notice.y1, f64::from(HEIGHT) - 16., "{width}");
                assert_clear_of_draft(&app, notice);
                hide("Discard");
                let (field, _) = draft();
                let start = start_of(&field);
                let middle = gpui::point(center(field).x, start.y);
                let control = center(bounds(Role::Button, control));
                for aimed in [start, middle] {
                    app.hover(aimed);
                    show();
                    app.app.update(|cx| cx.refresh_windows());
                    app.click(aimed);
                    hide("Undo");
                    hide("Discard");
                    app.settle();
                }
                app.hover(control);
                show();
                app.settle();
                assert_eq!(bounds(Role::Status, UNDO).y1, f64::from(HEIGHT) - 16.);
                app.keys(&["y"]);
                assert_eq!(draft(), (field, "xy".into()), "{width}");
                app.click(control);
                assert_eq!(draft().1, "", "{width}");
                hide("Undo");
                app.settle();
                hide("Discard");
            }
        }
        app.chat(|chat, window, cx| chat.event(ChatEvent::Close, window, cx));
        app.open(Route::Session(SessionId("s-typography".into())));
        show();
        hide("Undo");
        app.settle();
        let (notice, record) = (bounds(Role::Status, NOTICE), bounds(Role::Button, "Record"));
        assert_eq!(notice.y1, f64::from(HEIGHT) - 16., "{width}");
        assert!(notice.x0 >= record.x1, "{width}: {notice:?} {record:?}");
        let ask = bounds(Role::Button, "Ask anything");
        app.click(gpui::point(px(ask.x0 as f32 + 40.), center(ask).y));
        assert_eq!(draft().1, "", "{width}");
        app.chat(|chat, window, cx| chat.event(ChatEvent::Close, window, cx));
        app.settle();
        assert_eq!(ran.swap(0, Ordering::SeqCst), 0, "{width}");
        let discard = center(bounds(Role::Button, "Discard"));
        app.hover(discard);
        app.click(discard);
        assert_eq!(ran.swap(0, Ordering::SeqCst), 1, "{width}");

        let ask = bounds(Role::Button, "Ask anything");
        let end = gpui::point(px(ask.x1 as f32 - 40.), center(ask).y);
        app.hover(end);
        show();
        app.app.update(|cx| cx.refresh_windows());
        app.click(end);
        assert_eq!(draft().1, "", "{width}: the press reaches Ask anything");
        assert_eq!(ran.load(Ordering::SeqCst), 0, "{width}");
        app.settle();
        let undo = center(bounds(Role::Button, "Undo"));
        hide("Undo");
        app.settle();
        app.hover(start_of(&draft().0));
        show();
        for _ in 0..2 {
            app.tree().find(Role::Button, "Undo");
        }
        app.platform
            .dispatcher
            .advance_clock(Duration::from_millis(300));
        app.click(undo);
        assert_eq!(ran.swap(0, Ordering::SeqCst), 1, "{width}: a quick Undo");
        hide("Discard");
        app.chat(|chat, window, cx| chat.event(ChatEvent::Close, window, cx));
    }
}

#[test]
fn a_pinned_toast_keeps_the_window_corner_over_chat_until_another_toast_joins_it() {
    use desktop_gpui::{
        application::toasts::{self, Toast},
        chat::state::ChatEvent,
    };
    use std::time::Duration;

    const PINNED: &str = "Updated to Anarlog 2.0.14";
    const HEIGHT: f32 = 606.;
    let app = Harness::start();
    app.until("the startup notice", |tree| {
        tree.try_find(Role::Status, "Transcription provider needed")
            .map(|_| ())
    });
    app.app.update(|cx| toasts::dismiss("missing-stt", cx));
    let show = |toast: Toast| app.app.update(|cx| toasts::show(toast, cx));
    let hide = |id: &str| app.app.update(|cx| toasts::dismiss(id, cx));
    let bounds = |role, name| app.tree().find(role, name).raw().bounds().unwrap();
    let covers = |toast: gpui::accesskit::Rect, control: gpui::accesskit::Rect| {
        toast.x0 < control.x1 && control.x0 < toast.x1 && toast.y0 < control.y1
    };

    app.open(Route::Session(SessionId("s-critique".into())));
    for width in [500., 1280.] {
        resize(&app, width, HEIGHT);
        for event in [ChatEvent::Open, ChatEvent::OpenRightPanel] {
            app.chat(|chat, window, cx| {
                chat.new_chat(cx);
                chat.event(event, window, cx)
            });
            app.keys(&["x"]);
            app.settle();
            let send = bounds(Role::Button, "Send message");
            app.hover(center(send));
            show(
                Toast::info(PINNED)
                    .id("pinned")
                    .duration(Duration::from_secs(600))
                    .action("What's new", |_, _| {})
                    .pinned(),
            );
            app.settle();
            let pinned = bounds(Role::Status, PINNED);
            assert_eq!(
                (pinned.x1, pinned.y1),
                (f64::from(width) - 16., f64::from(HEIGHT) - 16.),
            );
            assert_eq!(bounds(Role::Button, "Send message"), send, "{width}");

            show(
                Toast::info("Note deleted")
                    .id("undo")
                    .duration(Duration::from_secs(600))
                    .action("Undo", |_, _| {}),
            );
            app.settle();
            let undo = bounds(Role::Status, "Note deleted");
            assert!(!covers(undo, send), "{width}: {undo:?} {send:?}");
            hide("undo");
            hide("pinned");
            app.settle();
        }
    }
}

fn assert_clear_of_draft(app: &Harness, notice: gpui::accesskit::Rect) {
    let tree = app.tree();
    let field = tree
        .find(Role::MultilineTextInput, "Chat draft")
        .raw()
        .bounds()
        .unwrap();
    let mut reserved = 0.;
    app.chat(|chat, _, cx| reserved = f64::from(chat.composer().read(cx).padding_right));
    assert!(
        notice.x1 <= field.x0 || field.x1 - reserved <= notice.x0 || field.y1 <= notice.y0,
        "{notice:?} {field:?} {reserved}"
    );
}

#[test]
fn a_long_edit_summary_label_never_covers_the_draft() {
    use desktop_gpui::{chat::state::ChatEvent, i18n};
    let app = Harness::start();
    app.app.update(|cx| i18n::set_locale("de", cx));
    app.open(Route::Session(SessionId("s-critique".into())));
    app.chat(|chat, window, cx| chat.event(ChatEvent::Open, window, cx));
    for (width, labeled) in [(420., false), (500., true), (910., true)] {
        resize(&app, width, 606.);
        app.chat(|chat, _, cx| chat.new_chat(cx));
        app.settle();
        app.keys(&["x"]);
        let bounds = |role, name| app.tree().find(role, name).raw().bounds().unwrap();
        let button = |name| bounds(Role::Button, i18n::t_static("de", name));
        let (voice, edit) = (button("Start voice input"), button("Edit summary"));
        let draft = bounds(Role::MultilineTextInput, "Chat draft");
        let mut reserved = 0.;
        app.chat(|chat, _, cx| reserved = f64::from(chat.composer().read(cx).padding_right));
        let end = draft.x1 - reserved;
        assert!(end <= voice.x0, "{width}: {end} {voice:?}");
        assert!(end - draft.x0 >= 120., "{width}: {end} {draft:?}");
        assert!(voice.x1 <= edit.x0, "{width}: {voice:?} {edit:?}");
        assert_eq!(edit.width() > 28., labeled, "{width}: {edit:?}");
    }
}

#[test]
fn a_notice_without_room_stays_reachable_from_chat_and_runs_only_when_asked() {
    use desktop_gpui::{
        application::toasts::{self, Toast},
        chat::state::ChatEvent,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    const NOTICE: &str = "The interrupted recording could not be recovered";
    let app = Harness::start();
    app.until("the startup notice", |tree| {
        tree.try_find(Role::Status, "Transcription provider needed")
            .map(|_| ())
    });
    app.app.update(|cx| toasts::dismiss("missing-stt", cx));
    let discarded = Arc::new(AtomicUsize::new(0));
    let show = || {
        let discarded = discarded.clone();
        app.app.update(|cx| {
            toasts::show(
                Toast::warning(NOTICE)
                    .id("notice")
                    .description("Anarlog retries at the next launch.")
                    .sticky()
                    .dismissible(false)
                    .action("Discard", move |_, _| {
                        discarded.fetch_add(1, Ordering::SeqCst);
                    }),
                cx,
            )
        });
        app.settle();
    };
    let draft = || {
        let tree = app.tree();
        let field = tree.find(Role::MultilineTextInput, "Chat draft");
        field.value().unwrap().to_owned()
    };
    let focused = || app.tree().focused().label().to_owned();
    let opened = || {
        let tree = app.tree();
        let opened = tree.find(Role::Button, NOTICE).expanded().unwrap();
        assert_eq!(tree.try_find(Role::Button, "Discard").is_some(), opened);
        opened
    };

    for width in [420., 500., 910.] {
        app.open(Route::Session(SessionId("s-critique".into())));
        resize(&app, width, 606.);
        app.chat(|chat, window, cx| {
            chat.new_chat(cx);
            chat.event(ChatEvent::Open, window, cx)
        });
        app.settle();
        app.click(center(
            app.tree()
                .find(Role::MultilineTextInput, "Chat draft")
                .raw()
                .bounds()
                .unwrap(),
        ));
        for _ in 0..24 {
            app.keys(&["w", "o", "r", "d", "space"]);
        }
        let written = draft();
        app.hover(gpui::point(gpui::px(8.), gpui::px(300.)));
        show();
        let compact = app
            .tree()
            .find(Role::Status, NOTICE)
            .raw()
            .bounds()
            .unwrap();
        assert_eq!(
            (compact.x1 - compact.x0, compact.y1),
            (36., 590.),
            "{width}"
        );
        assert_clear_of_draft(&app, compact);
        assert!(!opened());

        app.keys(&["tab"]);
        assert_eq!(focused(), NOTICE);
        app.key_press("enter");
        assert!(opened());
        app.keys(&["tab"]);
        assert_eq!(focused(), "Discard");
        app.keys(&["shift-tab"]);
        assert_eq!(focused(), NOTICE);
        app.keys(&["escape"]);
        assert!(!opened());
        app.keys(&["escape", "x"]);
        assert_eq!(draft(), format!("{written}x"));

        app.click(center(compact));
        assert!(opened());
        let tree = app.tree();
        let card = tree.find(Role::Status, NOTICE).raw().bounds().unwrap();
        let send = tree
            .find(Role::Button, "Send message")
            .raw()
            .bounds()
            .unwrap();
        assert!(
            width == 420. || card.x1 <= send.x0 || send.x1 <= card.x0,
            "{width}: {card:?} {send:?}"
        );
        app.platform
            .dispatcher
            .advance_clock(std::time::Duration::from_millis(600));
        let title = app
            .tree()
            .find(Role::Button, NOTICE)
            .raw()
            .bounds()
            .unwrap();
        app.click(center(title));
        assert!(!opened());
        assert_eq!(discarded.load(Ordering::SeqCst), 0, "{width}");

        app.hover(gpui::point(gpui::px(8.), gpui::px(300.)));
        app.keys(&["tab"]);
        assert_eq!(focused(), NOTICE);
        app.app.update(|cx| {
            toasts::show(
                Toast::info("Note deleted")
                    .id("undo")
                    .action("Undo", |_, _| {}),
                cx,
            )
        });
        show();
        assert!(app.tree().try_find(Role::Button, "Undo").is_some());
        assert!(app.tree().try_find(Role::Button, NOTICE).is_none());
        assert_eq!(focused(), "Chat draft");
        app.app.update(|cx| toasts::dismiss("undo", cx));
        app.settle();

        app.press(app.tree().find(Role::Button, NOTICE).id);
        let discard = app
            .tree()
            .find(Role::Button, "Discard")
            .raw()
            .bounds()
            .unwrap();
        app.press(app.tree().find(Role::Button, NOTICE).id);
        app.hover(center(discard));
        app.press(app.tree().find(Role::Button, NOTICE).id);
        app.press(app.tree().find(Role::Button, "Discard").id);
        assert_eq!(discarded.swap(0, Ordering::SeqCst), 1, "{width}");
        assert_eq!(draft(), format!("{written}x"));

        app.settle();
        show();
        app.keys(&["tab"]);
        app.key_press("enter");
        app.keys(&["tab"]);
        app.key_press("enter");
        assert_eq!(discarded.swap(0, Ordering::SeqCst), 1, "{width}");
        app.keys(&["y"]);
        assert_eq!(draft(), format!("{written}xy"));
        app.chat(|chat, window, cx| chat.event(ChatEvent::Close, window, cx));
    }
}

#[test]
fn the_front_toast_stays_under_the_pointer_when_a_wider_one_fans_out_behind_it() {
    use desktop_gpui::{application::toasts, chat::state::ChatEvent};
    use std::{
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    const WIDER: &str = "Synthetic provider still needed";
    let app = Harness::start();
    app.until("the startup notice", |tree| {
        tree.try_find(Role::Status, "Transcription provider needed")
            .map(|_| ())
    });
    app.app.update(|cx| {
        toasts::dismiss("missing-stt", cx);
        toasts::show(
            toasts::Toast::info(WIDER)
                .duration(Duration::from_secs(600))
                .dismissible(false)
                .action("Add", |_, _| {}),
            cx,
        );
    });
    resize(&app, 1280., 800.);
    app.chat(|chat, window, cx| chat.event(ChatEvent::Open, window, cx));
    let undone = Arc::new(AtomicUsize::new(0));
    app.app.update(|cx| {
        let undone = undone.clone();
        toasts::show(
            toasts::Toast::info("Note deleted")
                .sticky()
                .dismissible(false)
                .action("Undo", move |_, _| {
                    undone.fetch_add(1, Ordering::SeqCst);
                }),
            cx,
        )
    });
    app.settle();
    let bounds = |role, name| app.tree().find(role, name).raw().bounds().unwrap();
    let (front, undo) = (
        bounds(Role::Status, "Note deleted"),
        bounds(Role::Button, "Undo"),
    );
    app.hover(center(undo));
    let wider = bounds(Role::Status, WIDER);
    assert!(wider.y1 <= front.y0);
    assert!(wider.width() > front.width());
    assert_eq!(bounds(Role::Status, "Note deleted"), front);
    app.click(center(undo));
    assert_eq!(undone.load(Ordering::SeqCst), 1);
}

#[cfg(target_os = "macos")]
#[test]
fn a_double_click_on_the_empty_top_row_acts_like_the_macos_title_bar() {
    let app = Harness::start();
    let toggle = app
        .tree()
        .find(Role::Button, "Show sidebar")
        .raw()
        .bounds()
        .unwrap();
    app.double_click(center(toggle));
    app.tree().find(Role::Button, "Show sidebar");
    assert_eq!(app.title_bar_double_clicks(), 0);

    let beside = |x: f64| gpui::point(gpui::px(x as f32), center(toggle).y);
    app.double_click(beside(toggle.x1 + 40.));
    assert_eq!(app.title_bar_double_clicks(), 1);
    let timeline = app
        .tree()
        .find(Role::List, "Timeline")
        .raw()
        .bounds()
        .unwrap();
    app.double_click(beside((timeline.x0 + timeline.x1) / 2.));
    assert_eq!(app.title_bar_double_clicks(), 2);

    app.scroll(-2000.);
    app.scroll(-2000.);
    app.tree().find(Role::Button, "Scroll to top");
    app.double_click(beside((timeline.x0 + timeline.x1) / 2.));
    assert_eq!(app.title_bar_double_clicks(), 3);
}

#[test]
fn home_starts_in_the_title_row_only_clear_of_its_controls() {
    let app = Harness::start();
    let bounds = |role, label| app.tree().find(role, label).raw().bounds().unwrap();
    let toggle = bounds(Role::Button, "Show sidebar");
    let calendar = bounds(Role::Button, "Open calendar");
    let timeline = bounds(Role::List, "Timeline");
    assert_eq!(center(calendar).y, center(toggle).y);
    assert!(calendar.x0 > (timeline.x0 + timeline.x1) / 2.);
    let upcoming = bounds(Role::Heading, "Upcoming");
    assert!(upcoming.y0 < toggle.y1, "{upcoming:?} beside {toggle:?}");
    assert!(upcoming.x0 > toggle.x1, "{upcoming:?} clear of {toggle:?}");
    let row = f32::from(
        app.app
            .update(|cx| desktop_gpui::zoom::title_bar_height(cx)),
    );
    let meetings = bounds(Role::List, "Upcoming");
    assert!(
        meetings.y0 >= f64::from(row),
        "{meetings:?} under the {row}px row"
    );
    let record = bounds(Role::Button, "Record");
    assert!(
        timeline.y0 >= f64::from(row) && timeline.y1 > record.y1,
        "{timeline:?} scrolls from under the {row}px row to behind {record:?}"
    );

    show_sidebar(&app);
    let navigation = bounds(Role::Navigation, "Workspace");
    let upcoming = bounds(Role::Heading, "Upcoming");
    assert!(
        upcoming.x0 > navigation.x1 && upcoming.y0 < toggle.y1,
        "{upcoming:?} stays in the title row beside {navigation:?}"
    );
    assert_eq!(
        center(bounds(Role::Button, "Open calendar")).y,
        center(toggle).y
    );
    app.press(app.tree().find(Role::Button, "Hide sidebar").id);

    resize(&app, 600., 600.);
    let toggle = bounds(Role::Button, "Show sidebar");
    let upcoming = bounds(Role::Heading, "Upcoming");
    assert!(upcoming.y0 < toggle.y1, "{upcoming:?} beside {toggle:?}");
    let calendar = bounds(Role::Button, "Open calendar");
    assert_eq!(center(calendar).y, center(toggle).y);
    assert!(calendar.x0 > toggle.x1, "{calendar:?} clear of {toggle:?}");
    let notes = center(bounds(Role::List, "Timeline"));
    app.wheel(notes, -2000.);
    app.wheel(notes, -2000.);
    let top = bounds(Role::Button, "Scroll to top");
    assert_eq!(center(top).y, center(toggle).y);
    assert!(top.x0 > toggle.x1, "{top:?} clear of {toggle:?}");
    #[cfg(target_os = "macos")]
    {
        let clicks = app.title_bar_double_clicks();
        app.double_click(center(toggle));
        assert_eq!(app.title_bar_double_clicks(), clicks);
        let toggle = bounds(Role::Button, "Show sidebar");
        let top = bounds(Role::Button, "Scroll to top");
        let heading = gpui::px(((toggle.x1 + top.x0) / 2.) as f32);
        app.double_click(gpui::point(heading, center(toggle).y));
        assert_eq!(app.title_bar_double_clicks(), clicks + 1);
    }
    let toggle = bounds(Role::Button, "Show sidebar");
    app.click(center(toggle));
    app.tree().find(Role::Button, "Hide sidebar");
}

#[cfg(target_os = "macos")]
#[test]
fn only_a_drag_from_empty_macos_title_bar_space_moves_the_window() {
    use gpui::{MouseButton, PlatformInput};

    let app = Harness::start();
    let window = app.platform.window(app.window.into());
    let modifiers = gpui::Modifiers::default();
    let down = |button, position| {
        PlatformInput::MouseDown(gpui::MouseDownEvent {
            button,
            position,
            modifiers,
            click_count: 1,
            first_mouse: false,
        })
    };
    let up = |button, position| {
        PlatformInput::MouseUp(gpui::MouseUpEvent {
            button,
            position,
            modifiers,
            click_count: 1,
        })
    };
    let drag = |from, to| {
        app.hover(from);
        app.pointer([
            down(MouseButton::Left, from),
            PlatformInput::MouseMove(gpui::MouseMoveEvent {
                position: to,
                pressed_button: Some(MouseButton::Left),
                modifiers,
            }),
            up(MouseButton::Left, to),
        ]);
    };
    let toggle = app
        .tree()
        .find(Role::Button, "Show sidebar")
        .raw()
        .bounds()
        .unwrap();
    let empty = gpui::point(gpui::px((toggle.x1 + 40.) as f32), center(toggle).y);
    let below = center(
        app.tree()
            .find(Role::List, "Timeline")
            .raw()
            .bounds()
            .unwrap(),
    );

    let middle = gpui::point(below.x, center(toggle).y);
    let calendar = app
        .tree()
        .find(Role::Button, "Open calendar")
        .raw()
        .bounds()
        .unwrap();
    drag(center(calendar), below);
    assert_eq!(window.borrow().moves, 0);
    drag(middle, below);
    assert_eq!(window.borrow().moves, 1);
    drag(empty, below);
    assert_eq!(window.borrow().moves, 2);
    drag(center(toggle), empty);
    assert_eq!(window.borrow().moves, 2);
    app.pointer([
        down(MouseButton::Left, empty),
        up(MouseButton::Right, empty),
    ]);
    drag(center(toggle), empty);
    assert_eq!(window.borrow().moves, 2);

    app.open(Route::Settings("ai".into()));
    let add = app
        .tree()
        .find(Role::Button, "Add model")
        .raw()
        .bounds()
        .unwrap();
    drag(center(add), below);
    assert_eq!(window.borrow().moves, 2);

    let dir = tempfile::tempdir().unwrap();
    let zoom = dir.path().join("zoom.json");
    std::fs::write(&zoom, "0.5").unwrap();
    app.app
        .update(|cx| cx.set_global(desktop_gpui::zoom::Zoom::load(zoom)));
    let search = app
        .tree()
        .find(Role::TextInput, "Search settings")
        .raw()
        .bounds()
        .unwrap();
    drag(center(search), below);
    assert_eq!(window.borrow().moves, 2);
    app.press(app.tree().find(Role::Button, "Go home").id);
    app.open(Route::Session(SessionId("s-sync".into())));
    let tree = app.tree();
    let title = tree
        .find(Role::TextInput, "Session title")
        .raw()
        .bounds()
        .unwrap();
    let home = tree.find(Role::Button, "Home").raw().bounds().unwrap();
    drag(center(title), below);
    assert_eq!(window.borrow().moves, 2);
    drag(
        gpui::point(gpui::px(home.x1 as f32 + 40.), center(home).y),
        below,
    );
    assert_eq!(window.borrow().moves, 3);
}

fn folder_name(tree: &crate::tree::Tree) -> crate::tree::Node<'_> {
    tree.root()
        .items(Role::TextInput)
        .into_iter()
        .find(|input| input.raw().placeholder() == Some("Folder name"))
        .expect("the folder header shows its name")
}

fn open_research_settings(app: &Harness) {
    app.press(
        app.tree()
            .find(Role::List, "Folders")
            .find(Role::Button, "Research")
            .find(Role::Button, "Folder actions")
            .id,
    );
    app.press(app.tree().find(Role::MenuItem, "Folder settings").id);
    app.until("the Research settings", |tree| {
        (folder_name(tree).value() == Some("Research")).then_some(())
    });
}

#[test]
fn folder_settings_are_used_from_the_keyboard() {
    let app = Harness::start();
    let press = |keys: &[&'static str]| {
        for key in keys {
            app.key_press(key);
        }
        let tree = app.tree();
        let node = tree.focused();
        (node.role(), node.label().to_owned())
    };
    let stored = |sql: &'static str| {
        let reply = app.runtime.submit(move |services| async move {
            services
                .executor
                .execute(sql.into(), vec![])
                .await
                .map_err(|error| desktop_runtime::ServiceError::Failed(error.to_string().into()))
        });
        futures::executor::block_on(reply.unwrap().receive()).unwrap()
    };
    let context = || {
        stored("SELECT instructions FROM folders WHERE id = 'f-research'")[0]["instructions"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let button = |label: &str| (Role::Button, label.to_owned());
    let menu = (Role::Menu, "More".to_owned());
    let route = Route::Folder("f-research".into());

    let field = (Role::MultilineTextInput, "Context".to_owned());
    app.open(route.clone());
    assert_eq!(press(&["tab"]), button("Choose folder icon"));
    assert_eq!(press(&["tab"]), (Role::TextInput, "Folder name".into()));
    assert_eq!(press(&["tab"]), button("Share"));
    assert_eq!(press(&["tab"]), button("More"));
    assert_eq!(press(&["tab"]), field);
    let before = context();
    app.keys(&["secondary-a", "a", "enter", "b"]);
    assert_eq!(press(&["ctrl-tab"]).0, Role::MultilineTextInput);
    app.compose(Some("\u{314e}"));
    assert_eq!(
        press(&["tab"]).0,
        Role::MultilineTextInput,
        "Tab belongs to the input method"
    );
    app.compose(None);
    assert_eq!(context(), before);
    assert_eq!(press(&["tab"]), button("Add file"));
    app.until("the saved context", |_| {
        (context() == "a\nb\u{314e}").then_some(())
    });
    assert_eq!(press(&["shift-tab"]).0, Role::MultilineTextInput);
    press(&["tab"]);

    let files = || {
        stored(
            "SELECT filename FROM folder_attachments WHERE folder_path = 'Research' AND deleted_at IS NULL",
        )
    };
    let had = files().len();
    assert_eq!(press(&["enter"]), button("Add file"));
    assert_eq!(app.platform.file_prompts.get(), 1);
    assert_eq!(files().len(), had, "a cancelled dialog adds nothing");
    let picked = tempfile::tempdir().unwrap();
    let file = picked.path().join("keyboard-brief.md");
    std::fs::write(&file, "synthetic").unwrap();
    *app.platform.picked_files.borrow_mut() = Some(vec![file]);
    assert_eq!(press(&["space"]), button("Add file"));
    assert_eq!(app.platform.file_prompts.get(), 2);
    app.until("the added file", |_| {
        let files = files();
        (files.len() == had + 1
            && files
                .iter()
                .any(|file| file["filename"] == "keyboard-brief.md"))
        .then_some(())
    });

    assert_eq!(press(&["shift-tab", "shift-tab"]), button("More"));
    assert_eq!(press(&["enter"]), menu);
    assert_eq!(press(&["enter"]), menu, "nothing is preselected");
    assert_eq!(press(&["down"]), (Role::MenuItem, "New note".into()));
    assert_eq!(press(&["down"]), (Role::MenuItem, "Delete".into()));
    assert_eq!(press(&["down"]), (Role::MenuItem, "New note".into()));
    assert_eq!(press(&["escape"]), button("More"));
    assert!(app.tree().try_find(Role::Menu, "More").is_none());
    assert_eq!(current_route(&app), route);
    assert_eq!(press(&["space", "shift-tab"]), button("Share"));
    assert!(app.tree().try_find(Role::Menu, "More").is_none());

    press(&["tab"]);
    let mut announced = std::collections::HashSet::new();
    for cancel in [&["escape"][..], &["tab", "enter"]] {
        assert_eq!(press(&["enter"]), menu);
        let opened = app.tree().focus;
        assert_eq!(press(&["up"]), (Role::MenuItem, "Delete".into()));
        for id in [opened, app.tree().focus] {
            assert!(
                announced.insert(id),
                "Orca stays silent on a menu that returns under its old ID"
            );
        }
        assert_eq!(
            press(&["enter", "enter", "space"]),
            (Role::Dialog, "Delete folder".into()),
            "opening it chooses nothing"
        );
        assert_eq!(press(cancel), button("More"));
        assert!(app.tree().root().items(Role::Dialog).is_empty());
        assert_eq!(current_route(&app), route);
    }
    assert_eq!(
        stored("SELECT id FROM folders WHERE id = 'f-research' AND deleted_at IS NULL").len(),
        1
    );

    assert_eq!(press(&["enter"]), menu);
    press(&["down", "enter"]);
    assert!(matches!(current_route(&app), Route::Session(_)));
}

#[test]
fn an_abandoned_folder_composition_neither_blocks_tab_nor_loses_text() {
    let app = Harness::start();
    let press = |keys: &[&'static str]| {
        for key in keys {
            app.key_press(key);
        }
        let tree = app.tree();
        (tree.focused().role(), tree.focused().label().to_owned())
    };
    let context = || {
        let tree = app.tree();
        let field = tree
            .root()
            .items(Role::MultilineTextInput)
            .into_iter()
            .find(|field| field.raw().placeholder() == Some("Add context for this folder"))
            .unwrap();
        (
            center(field.raw().bounds().unwrap()),
            field.value().unwrap_or_default().to_owned(),
        )
    };
    let click = |role, label: &str| {
        app.click(center(app.tree().find(role, label).raw().bounds().unwrap()));
    };
    let button = |label: &str| (Role::Button, label.to_owned());

    app.open(Route::Folders);
    open_research_settings(&app);
    app.click(context().0);
    app.keys(&["secondary-a", "a"]);
    let mut text = "a".to_owned();
    for away in ["Share", "More", "Add file", "Research"] {
        app.click(context().0);
        app.keys(&["secondary-a", "right"]);
        app.compose(Some("\u{314e}"));
        text.push('\u{314e}');
        click(Role::Button, away);
        if matches!(away, "Share" | "More") {
            app.key_press("escape");
        }
        assert_eq!(context().1, text, "{away}");
        for (from, key, to) in [
            ("Share", "tab", button("More")),
            ("More", "shift-tab", button("Share")),
            (
                "Add file",
                "shift-tab",
                (Role::MultilineTextInput, "Context".to_owned()),
            ),
        ] {
            app.focus(app.tree().find(Role::Button, from).id);
            assert_eq!(press(&[key]), to, "{away}");
        }
        app.keys(&["secondary-a", "right", "b", "left", "right", "backspace"]);
        assert_eq!(context().1, text, "editing keys work after {away}");
        app.compose(Some("\u{314f}"));
        text.push('\u{314f}');
        assert_eq!(context().1, text, "the next composition keeps {away}'s");
        app.compose(None);
        press(&["tab"]);
    }

    click(Role::TextInput, "Search folders...");
    app.compose(Some("r"));
    click(Role::Button, "Add file");
    assert_eq!(press(&["shift-tab"]).0, Role::MultilineTextInput);
    assert_eq!(press(&["shift-tab"]), button("More"));
}

#[test]
fn folder_context_is_saved_only_when_left_and_kept_when_saving_fails() {
    let app = Harness::start();
    let run = |sql: &'static str| {
        let reply = app.runtime.submit(move |services| async move {
            sqlx::raw_sql(sql)
                .execute(services.db.pool())
                .await
                .map(|_| ())
                .map_err(|error| desktop_runtime::ServiceError::Failed(error.to_string().into()))
        });
        futures::executor::block_on(reply.unwrap().receive()).unwrap();
    };
    let stored = || {
        let reply = app.runtime.submit(|services| async move {
            services
                .executor
                .execute(
                    "SELECT instructions FROM folders WHERE id = 'f-research'".into(),
                    vec![],
                )
                .await
                .map_err(|error| desktop_runtime::ServiceError::Failed(error.to_string().into()))
        });
        let rows = futures::executor::block_on(reply.unwrap().receive()).unwrap();
        rows[0]["instructions"].as_str().unwrap().to_owned()
    };
    app.open(Route::Folder("f-research".into()));
    let before = stored();
    app.keys(&["tab", "tab", "tab", "tab", "tab"]);
    let field = app.tree().focus;
    app.focus(app.tree().find(Role::Button, "Share").id);
    app.set_value(field, "dictated");
    app.keys(&["tab", "shift-tab"]);
    assert_eq!(stored(), before, "Tab between other controls saves nothing");

    run(
        "CREATE TRIGGER refuse_context BEFORE UPDATE OF instructions ON folders
         BEGIN SELECT RAISE(ABORT, 'refused'); END",
    );
    app.keys(&["tab", "tab", "tab"]);
    assert_eq!(app.tree().focused().label(), "Add file");
    let (release, held) = futures::channel::oneshot::channel::<()>();
    let hold = app.runtime.submit(|_| async move {
        held.await.ok();
        Ok(())
    });
    app.keys(&["shift-tab", "a", "tab", "shift-tab", "b", "tab"]);
    release.send(()).unwrap();
    futures::executor::block_on(hold.unwrap().receive()).unwrap();
    app.settle();
    assert_eq!(stored(), before);
    run("DROP TRIGGER refuse_context");
    app.keys(&["shift-tab", "backspace"]);
    app.open(Route::Home);
    app.until("the context saved on leaving", |_| {
        (stored() == "dictateda").then_some(())
    });
}

#[test]
fn tabbing_to_a_folder_setting_scrolls_it_into_view() {
    let app = Harness::start();
    app.open(Route::Folder("f-research".into()));
    resize(&app, 820., 260.);
    app.keys(&["tab", "tab", "tab", "tab"]);
    for (key, role) in [
        ("tab", Role::MultilineTextInput),
        ("tab", Role::Button),
        ("tab", Role::Button),
        ("shift-tab", Role::Button),
        ("shift-tab", Role::MultilineTextInput),
    ] {
        app.key_press(key);
        let tree = app.tree();
        let bounds = tree.focused().raw().bounds().unwrap();
        let header = tree.find(Role::Button, "More").raw().bounds().unwrap();
        assert_eq!(tree.focused().role(), role);
        assert!(bounds.y0 >= header.y1 && bounds.y1 <= 260., "{bounds:?}");
    }
}

fn folder_rows(app: &Harness, sql: &'static str) -> Vec<serde_json::Value> {
    let reply = app.runtime.submit(move |services| async move {
        services
            .executor
            .execute(sql.into(), vec![])
            .await
            .map_err(|error| desktop_runtime::ServiceError::Failed(error.to_string().into()))
    });
    futures::executor::block_on(reply.unwrap().receive()).unwrap()
}

#[test]
fn a_folder_is_renamed_and_given_an_icon_from_the_keyboard() {
    let app = Harness::start();
    let focused = || {
        let tree = app.tree();
        let node = tree.focused();
        (node.role(), node.label().to_owned())
    };
    let folders = || folder_rows(&app, "SELECT * FROM folders ORDER BY id");
    let button = |label: &str| (Role::Button, label.to_owned());
    let before = folders();
    app.open(Route::Folder("f-research".into()));

    app.key_press("tab");
    app.key_press("enter");
    assert_eq!(focused(), (Role::TextInput, "Search icons...".into()));
    app.key_press("escape");
    assert_eq!(focused(), button("Choose folder icon"));
    app.key_press("enter");
    app.key_press("shift-tab");
    for _ in 0..20 {
        if focused() == button("Choose folder icon") {
            break;
        }
        app.key_press("shift-tab");
    }
    assert_eq!(focused(), button("Choose folder icon"));
    assert!(app.tree().root().items(Role::Dialog).is_empty());
    assert_eq!(folders(), before, "looking changes nothing");
    app.key_press("enter");
    app.keys(&["r", "o", "c", "k", "e", "t", "down", "enter", "enter"]);
    app.key_press("enter");
    assert_eq!(focused(), button("Choose folder icon"));
    assert!(app.tree().root().items(Role::Dialog).is_empty());
    app.until("the saved icon", |_| (folders() != before).then_some(()));

    app.key_press("tab");
    app.keys(&["secondary-a", "x"]);
    app.key_press("escape");
    assert_eq!(app.tree().focused().value(), Some("Research"));
    app.compose(Some("\u{314e}"));
    app.key_press("tab");
    assert_eq!(focused(), (Role::TextInput, "Folder name".into()));
    app.click(center(
        app.tree()
            .find(Role::MultilineTextInput, "Context")
            .raw()
            .bounds()
            .unwrap(),
    ));
    app.until("the name composed before clicking away", |_| {
        folders()
            .iter()
            .any(|folder| folder["id"] == "f-research" && folder["path"] == "Research\u{314e}")
            .then_some(())
    });
    app.focus(app.tree().find(Role::TextInput, "Folder name").id);
    app.key_press("shift-tab");
    assert_eq!(focused(), button("Choose folder icon"));
    app.key_press("tab");
    app.keys(&["secondary-a", "l", "a", "b"]);
    app.key_press("enter");
    app.until("the renamed folder", |_| {
        folders()
            .iter()
            .any(|folder| folder["id"] == "f-research" && folder["path"] == "lab")
            .then_some(())
    });
    assert_eq!(focused(), (Role::TextInput, "Folder name".into()));
    app.keys(&["s"]);
    app.key_press("tab");
    assert_eq!(focused(), button("Share"));
    app.until("the folder renamed on leaving", |_| {
        folders()
            .iter()
            .any(|folder| folder["id"] == "f-research" && folder["path"] == "labs")
            .then_some(())
    });
    assert_eq!(focused(), button("Share"));
    assert_eq!(current_route(&app), Route::Folder("f-research".into()));
    app.focus(app.tree().find(Role::TextInput, "Folder name").id);
    app.keys(&["secondary-a", "k", "e", "p", "t"]);
    app.open(Route::Folder("f-hiring".into()));
    app.until("the folder renamed on opening another", |_| {
        folders()
            .iter()
            .any(|folder| folder["id"] == "f-research" && folder["path"] == "kept")
            .then_some(())
    });
    assert_eq!(current_route(&app), Route::Folder("f-hiring".into()));
    assert_eq!(
        app.tree().find(Role::TextInput, "Folder name").value(),
        Some("Hiring")
    );

    let after = folders();
    assert_eq!(after.len(), before.len());
    for (after, before) in after.iter().zip(&before) {
        assert_eq!(after["instructions"], before["instructions"]);
        if before["id"] == "f-research" {
            assert!(after["icon_json"].as_str().unwrap().contains("rocket"));
        } else {
            assert_eq!(after, before);
        }
    }
    assert_eq!(
        folder_rows(
            &app,
            "SELECT id FROM folder_attachments WHERE folder_path = 'kept' AND deleted_at IS NULL"
        )
        .len(),
        2
    );
}

#[test]
fn removing_a_folder_file_never_removes_the_next_one_or_locks_the_page() {
    let app = Harness::start();
    folder_rows(
        &app,
        "INSERT INTO folder_attachments (id, folder_path, filename, relative_path)
         VALUES ('m-a', 'Research', 'a.md', 'materials/m-a'),
                ('m-b', 'Research', 'b.md', 'materials/m-b'),
                ('m-other', 'Hiring', 'a.md', 'materials/m-other')",
    );
    let live = || {
        folder_rows(
            &app,
            "SELECT id FROM folder_attachments WHERE deleted_at IS NULL ORDER BY id",
        )
        .iter()
        .map(|row| row["id"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>()
    };
    let removes = |tree: &crate::tree::Tree| {
        tree.root()
            .items(Role::Button)
            .iter()
            .filter(|button| button.label().starts_with("Remove "))
            .map(|button| button.label().to_owned())
            .collect::<Vec<_>>()
    };
    app.open(Route::Folder("f-research".into()));
    assert_eq!(
        removes(&app.tree()),
        [
            "Remove a.md",
            "Remove b.md",
            "Remove interview-guide.pdf",
            "Remove personas.md"
        ]
    );
    app.focus(app.tree().find(Role::Button, "Add file").id);
    app.key_press("tab");
    assert_eq!(app.tree().focused().label(), "Remove a.md");
    app.key_press("enter");
    app.key_press("enter");
    assert_eq!(app.tree().focused().label(), "Add file");
    assert_eq!(live(), ["m-b", "m-guide", "m-other", "m-personas"]);

    let first = app.tree().find(Role::Button, "Remove b.md").raw().bounds();
    for opener in ["Choose folder icon", "More"] {
        app.press(app.tree().find(Role::Button, opener).id);
        let last = app
            .tree()
            .find(Role::Button, "Remove personas.md")
            .raw()
            .bounds();
        app.click(center(last.unwrap()));
        assert_eq!(live(), ["m-b", "m-guide", "m-other", "m-personas"]);
    }
    app.double_click(center(first.unwrap()));
    assert_eq!(live(), ["m-guide", "m-other", "m-personas"]);

    folder_rows(
        &app,
        "UPDATE folder_attachments SET deleted_at = '2026-12-28T00:00:00Z' WHERE id = 'm-guide'",
    );
    app.press(
        app.tree()
            .find(Role::Button, "Remove interview-guide.pdf")
            .id,
    );
    app.until("the file already removed elsewhere to go", |tree| {
        (removes(tree) == ["Remove personas.md"]).then_some(())
    });
    app.press(app.tree().find(Role::Button, "Remove personas.md").id);
    app.until("the page to still work", |tree| {
        removes(tree).is_empty().then_some(())
    });
    assert_eq!(live(), ["m-other"]);
}

fn folder_problems(tree: &crate::tree::Tree) -> Vec<String> {
    tree.root()
        .items(Role::Alert)
        .iter()
        .map(|alert| alert.label().to_owned())
        .collect()
}

#[test]
fn a_failed_file_removal_stays_until_that_file_is_removed() {
    let app = Harness::start();
    folder_rows(
        &app,
        "CREATE TRIGGER refuse BEFORE UPDATE OF deleted_at ON folder_attachments
         BEGIN SELECT RAISE(ABORT, 'refused'); END",
    );
    pin_language(&app, "ko");
    app.open(Route::Folder("f-research".into()));
    let guide = "interview-guide.pdf 제거 · 문제가 발생했어요. 다시 시도하세요.";
    let personas = "personas.md 제거 · 문제가 발생했어요. 다시 시도하세요.";
    let focused = || app.tree().focused().label().to_owned();

    app.focus(app.tree().find(Role::Button, "interview-guide.pdf 제거").id);
    app.key_press("enter");
    let tree = app.tree();
    assert_eq!(folder_problems(&tree), [guide]);
    let alert = tree.find(Role::Alert, guide);
    assert_eq!(alert.effective_language(), Some("ko"));
    assert_eq!(focused(), "interview-guide.pdf 제거");
    app.key_press("enter");
    let tree = app.tree();
    assert_eq!(folder_problems(&tree), [guide]);
    assert_ne!(
        tree.find(Role::Alert, guide).id,
        alert.id,
        "a repeated failure is announced again"
    );

    app.press(app.tree().find(Role::Button, "personas.md 제거").id);
    assert_eq!(folder_problems(&app.tree()), [guide, personas]);
    folder_rows(&app, "UPDATE folders SET updated_at = 'later'");
    folder_rows(&app, "DROP TRIGGER refuse");
    app.press(app.tree().find(Role::Button, "personas.md 제거").id);
    assert_eq!(
        folder_problems(&app.tree()),
        [guide],
        "another file's success leaves this failure"
    );
    app.focus(app.tree().find(Role::Button, "interview-guide.pdf 제거").id);
    app.key_press("enter");
    assert!(folder_problems(&app.tree()).is_empty());
    assert_eq!(focused(), "파일 추가");
}

#[test]
fn a_file_pushed_off_a_full_page_is_not_reported_as_removed() {
    let app = Harness::start();
    folder_rows(
        &app,
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 98)
         INSERT INTO folder_attachments (id, folder_path, filename)
         SELECT 'extra-' || i, 'Research', 'a-' || i || '.pdf' FROM n",
    );
    folder_rows(
        &app,
        "CREATE TRIGGER refuse BEFORE UPDATE OF deleted_at ON folder_attachments
         BEGIN SELECT RAISE(ABORT, 'refused'); END",
    );
    app.open(Route::Folder("f-research".into()));
    app.focus(app.tree().find(Role::Button, "Remove personas.md").id);
    folder_rows(
        &app,
        "INSERT INTO folder_attachments (id, folder_path, filename)
         VALUES ('later', 'Research', 'a-later.pdf')",
    );
    app.key_press("enter");
    assert_eq!(
        folder_problems(&app.tree()),
        ["Remove personas.md · Something went wrong. Try again."]
    );
}

#[test]
fn a_seen_folder_failure_never_follows_to_another_folder() {
    let app = Harness::start();
    folder_rows(
        &app,
        "CREATE TRIGGER refuse BEFORE UPDATE OF deleted_at ON folder_attachments
         BEGIN SELECT RAISE(ABORT, 'refused'); END",
    );
    app.open(Route::Folder("f-research".into()));
    app.press(
        app.tree()
            .find(Role::Button, "Remove interview-guide.pdf")
            .id,
    );
    assert_eq!(
        folder_problems(&app.tree()),
        ["Remove interview-guide.pdf · Something went wrong. Try again."]
    );
    for folder in ["f-hiring", "f-research"] {
        app.open(Route::Folder(folder.into()));
        assert!(folder_problems(&app.tree()).is_empty(), "{folder}");
    }
}

#[test]
fn context_that_was_not_saved_is_kept_and_named_until_it_is_saved() {
    let app = Harness::start();
    let context = |tree: &crate::tree::Tree| {
        let input = tree.root().items(Role::MultilineTextInput)[0];
        (input.id, input.value().unwrap_or_default().to_owned())
    };
    let stored = || {
        folder_rows(
            &app,
            "SELECT instructions FROM folders WHERE id IN ('f-hiring', 'f-research') ORDER BY id",
        )
        .iter()
        .map(|row| row["instructions"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>()
    };
    let refuse = || {
        folder_rows(
            &app,
            "CREATE TRIGGER refuse BEFORE UPDATE OF instructions ON folders
             BEGIN SELECT RAISE(ABORT, 'refused'); END",
        )
    };
    let before = stored();
    refuse();
    app.open(Route::Folder("f-research".into()));
    app.set_value(context(&app.tree()).0, "New context");
    app.open(Route::Folder("f-hiring".into()));
    assert_eq!(
        folder_problems(&app.tree()),
        ["Research · Context · What you typed isn't saved yet. Copy it before you close Anarlog."]
    );
    assert_eq!(context(&app.tree()).1, "");

    app.open(Route::Folder("f-research".into()));
    assert_eq!(context(&app.tree()).1, "New context");
    assert_eq!(
        folder_problems(&app.tree()),
        ["Context · What you typed isn't saved yet. Copy it before you close Anarlog."]
    );
    assert_eq!(stored(), before);
    folder_rows(&app, "DROP TRIGGER refuse");
    app.focus(app.tree().find(Role::Button, "Retry").id);
    app.key_press("enter");
    assert!(folder_problems(&app.tree()).is_empty());
    assert_eq!(app.tree().focused().label(), "Context");
    assert_eq!(stored(), ["", "New context"]);

    refuse();
    app.set_value(context(&app.tree()).0, "Later context");
    app.open(Route::Folder("f-hiring".into()));
    folder_rows(&app, "DROP TRIGGER refuse");
    app.press(app.tree().find(Role::Button, "Retry").id);
    assert!(folder_problems(&app.tree()).is_empty());
    assert_eq!(context(&app.tree()).1, "");
    assert_eq!(stored(), ["", "Later context"]);
    app.open(Route::Folder("f-research".into()));
    assert_eq!(context(&app.tree()).1, "Later context");
}

#[test]
fn each_context_of_a_replaced_folder_can_be_copied_again_and_is_never_saved_to_the_new_one() {
    let app = Harness::start();
    app.open(Route::Folders);
    let advice =
        "What you typed isn't saved yet. Copy and paste it somewhere else before closing Anarlog.";
    let mut shown = Vec::new();
    for (refuse, reason, draft) in [
        (
            "CREATE TRIGGER refuse BEFORE INSERT ON folders
             BEGIN SELECT RAISE(ABORT, 'refused'); END",
            "",
            "First draft",
        ),
        (
            "CREATE TRIGGER refuse BEFORE INSERT ON folders
             BEGIN SELECT RAISE(ABORT, 'refused'); END",
            "",
            "Second draft",
        ),
        (
            "CREATE TRIGGER refuse BEFORE INSERT ON folders
             BEGIN SELECT RAISE(ABORT, 'database or disk is full'); END",
            "Your disk is full. Free up some space, then try again. ",
            "Third draft",
        ),
    ] {
        seed(
            &app,
            "UPDATE folders SET deleted_at = '2026-01-01T00:00:00Z' WHERE path = 'Inbox'",
        );
        seed(
            &app,
            "INSERT INTO folder_attachments (id, folder_path, filename)
             SELECT 'memo-' || count(*), 'Inbox', 'Memo.pdf' FROM folder_attachments",
        );
        let actions = app.until("the folder without a record", |tree| {
            let inbox = tree
                .try_find(Role::List, "Folders")?
                .try_find(Role::Button, "Inbox")?;
            Some(inbox.try_find(Role::Button, "Folder actions")?.id)
        });
        seed(&app, refuse);
        app.press(actions);
        app.press(app.tree().find(Role::MenuItem, "Folder settings").id);
        let input = app.tree().root().items(Role::MultilineTextInput)[0].id;
        app.set_value(input, draft);
        app.open(Route::Folder("f-research".into()));
        seed(&app, "DROP TRIGGER refuse");
        seed(
            &app,
            "INSERT INTO folders (id, path, instructions)
             SELECT 'replacement-' || count(*), 'Inbox', 'New context' FROM folders",
        );
        shown.push((format!("Inbox · Context · {reason}{advice}"), draft));
        app.until("Copy for each draft", |tree| {
            (copy_buttons(tree).len() == shown.len()).then_some(())
        });
        let replacement = folder_rows(
            &app,
            "SELECT id FROM folders WHERE path = 'Inbox' AND deleted_at IS NULL",
        );
        let id = replacement[0]["id"].as_str().unwrap();
        app.open(Route::Folder(id.into()));
    }
    for _ in 0..2 {
        for (index, (_, draft)) in shown.iter().enumerate() {
            app.app.update(|cx| {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string("other".into()))
            });
            let copy = copy_buttons(&app.tree())[index];
            app.focus(copy);
            app.key_press("enter");
            let copied = app
                .app
                .update(|cx| cx.read_from_clipboard().and_then(|item| item.text()));
            assert_eq!(copied.as_deref(), Some(*draft));
            let tree = app.tree();
            assert_eq!(tree.focused().id, copy);
            assert_eq!(
                folder_problems(&tree),
                shown
                    .iter()
                    .map(|(text, _)| text.clone())
                    .collect::<Vec<_>>()
            );
            assert_eq!(
                tree.root().items(Role::MultilineTextInput)[0].value(),
                Some("New context")
            );
        }
    }
    let stored = folder_rows(
        &app,
        "SELECT DISTINCT instructions FROM folders WHERE path = 'Inbox'",
    );
    assert_eq!(stored, [serde_json::json!({"instructions": "New context"})]);
}

fn copy_buttons(tree: &crate::tree::Tree) -> Vec<gpui::accesskit::NodeId> {
    tree.root()
        .items(Role::Button)
        .iter()
        .filter(|button| button.label() == "Copy")
        .map(|button| button.id)
        .collect()
}

#[test]
fn a_refused_folder_name_says_why_even_after_leaving() {
    let app = Harness::start();
    app.open(Route::Folder("f-research".into()));
    let rename = |name| {
        app.set_value(folder_name(&app.tree()).id, name);
        app.focus(folder_name(&app.tree()).id);
    };
    rename("Hiring");
    app.key_press("enter");
    assert_eq!(
        folder_problems(&app.tree()),
        ["Folder name · A folder with this name already exists."]
    );
    assert_eq!(folder_name(&app.tree()).value(), Some("Research"));
    rename("Hiring");
    app.open(Route::Folder("f-northwind".into()));
    assert_eq!(
        folder_problems(&app.tree()),
        ["Research · Folder name · A folder with this name already exists."]
    );
    app.open(Route::Folder("f-research".into()));
    assert!(folder_problems(&app.tree()).is_empty());
    rename("Studies");
    app.key_press("enter");
    app.until("the new name", |tree| {
        (folder_name(tree).value() == Some("Studies")).then_some(())
    });
    assert!(folder_problems(&app.tree()).is_empty());
}

#[test]
fn a_folder_part_that_did_not_load_is_loaded_again_on_request() {
    let app = Harness::start();
    folder_rows(
        &app,
        "UPDATE folders SET instructions = CAST(x'ff' AS TEXT) WHERE id = 'f-research'",
    );
    folder_rows(
        &app,
        "UPDATE folder_attachments SET filename = CAST(x'ff' AS TEXT) WHERE id = 'm-guide'",
    );
    app.open(Route::Folder("f-research".into()));
    let context = "Context · Something went wrong. Try again.";
    let materials = "Materials · Something went wrong. Try again.";
    assert_eq!(folder_problems(&app.tree()), [context, materials]);
    folder_rows(
        &app,
        "UPDATE folders SET instructions = 'Readable' WHERE id = 'f-research'",
    );
    folder_rows(
        &app,
        "UPDATE folder_attachments SET filename = 'guide.pdf' WHERE id = 'm-guide'",
    );
    let retries = app
        .tree()
        .root()
        .items(Role::Button)
        .iter()
        .filter(|button| button.label() == "Retry")
        .map(|button| button.id)
        .collect::<Vec<_>>();
    app.press(retries[1]);
    assert_eq!(folder_problems(&app.tree()), [context]);
    assert_eq!(app.tree().focused().label(), "Add file");
    app.tree().find(Role::Button, "Remove guide.pdf");
    app.press(app.tree().find(Role::Button, "Retry").id);
    assert!(folder_problems(&app.tree()).is_empty());
    assert_eq!(app.tree().focused().value(), Some("Readable"));
}

#[test]
fn a_file_over_the_limit_is_refused_with_the_limit_and_fits_a_narrow_page() {
    let app = Harness::start();
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("recording.wav");
    std::fs::File::create(&file)
        .unwrap()
        .set_len(32 * 1024 * 1024 + 1)
        .unwrap();
    app.open(Route::Folder("f-research".into()));
    resize(&app, 500., 606.);
    *app.platform.picked_files.borrow_mut() = Some(vec![file]);
    app.press(app.tree().find(Role::Button, "Add file").id);
    let tree = app.until("the refusal", |tree| {
        (!folder_problems(tree).is_empty()).then(|| app.tree())
    });
    assert_eq!(
        folder_problems(&tree),
        ["Add file · Files must be 32 MB or smaller."]
    );
    let alert = tree.root().items(Role::Alert)[0].raw().bounds().unwrap();
    assert!(alert.x0 >= 0. && alert.x1 <= 500. && alert.y1 <= 606.);
    app.press(app.tree().find(Role::Button, "Add file").id);
    assert!(folder_problems(&app.tree()).is_empty());
}

#[test]
fn the_blank_folder_header_is_title_bar_space_and_leaves_rename_to_the_name() {
    let app = Harness::start();
    app.open(Route::Folders);
    open_research_settings(&app);
    #[cfg(target_os = "macos")]
    let window = app.platform.window(app.window.into());
    #[cfg(target_os = "macos")]
    let drag = |from: gpui::Point<gpui::Pixels>| {
        use gpui::{MouseButton, PlatformInput};
        let modifiers = gpui::Modifiers::default();
        let to = gpui::point(from.x + gpui::px(40.), from.y + gpui::px(200.));
        app.hover(from);
        app.pointer([
            PlatformInput::MouseDown(gpui::MouseDownEvent {
                button: MouseButton::Left,
                position: from,
                modifiers,
                click_count: 1,
                first_mouse: false,
            }),
            PlatformInput::MouseMove(gpui::MouseMoveEvent {
                position: to,
                pressed_button: Some(MouseButton::Left),
                modifiers,
            }),
            PlatformInput::MouseUp(gpui::MouseUpEvent {
                button: MouseButton::Left,
                position: to,
                modifiers,
                click_count: 1,
            }),
        ]);
        window.borrow().moves
    };
    for width in [560., 820., 1408.] {
        app.app.update(|cx| {
            app.window
                .update(cx, |_, window, cx| {
                    window.resize(gpui::size(gpui::px(width), gpui::px(620.)));
                    window.bounds_changed(cx);
                })
                .unwrap()
        });
        app.settle();
        let tree = app.tree();
        let name = folder_name(&tree);
        assert_eq!(name.value(), Some("Research"));
        let name = name.raw().bounds().unwrap();
        let share = tree.find(Role::Button, "Share").raw().bounds().unwrap();
        assert!(name.x1 + 24. < share.x0, "{width}: {name:?} {share:?}");
        let blank = gpui::point(
            gpui::px(((name.x1 + share.x0) / 2.) as f32),
            center(share).y,
        );
        app.click(blank);
        let tree = app.tree();
        assert_ne!(tree.focus, folder_name(&tree).id);
        app.click(center(name));
        let tree = app.tree();
        assert_eq!(tree.focus, folder_name(&tree).id);
        app.key_press("escape");
        #[cfg(target_os = "macos")]
        {
            let moves = window.borrow().moves;
            assert_eq!(drag(center(name)), moves, "{width}");
            assert_eq!(drag(center(share)), moves, "{width}");
            assert_eq!(drag(blank), moves + 1, "{width}");
        }
    }
}

#[test]
fn folder_header_actions_line_up_with_the_note_toolbar() {
    let app = Harness::start();
    let actions = |app: &Harness| {
        let tree = app.tree();
        let bounds = |name| tree.find(Role::Button, name).raw().bounds().unwrap();
        (bounds("Share"), bounds("More"))
    };
    let long = "Quarterly research interviews with enterprise customers across regions";
    for width in [560., 820., 1408.] {
        app.app.update(|cx| {
            app.window
                .update(cx, |_, window, cx| {
                    window.resize(gpui::size(gpui::px(width), gpui::px(620.)));
                    window.bounds_changed(cx);
                })
                .unwrap()
        });
        app.open(Route::Session(SessionId("s-critique".into())));
        app.settle();
        let (note_share, note_more) = actions(&app);
        let note_width = window_size(&app).0;
        app.open(Route::Folders);
        open_research_settings(&app);
        let (share, more) = actions(&app);
        let from_right = |button, width| {
            let center = center(button);
            (gpui::px(width) - center.x, center.y)
        };
        let folder_width = window_size(&app).0;
        assert_eq!(
            (share.size(), more.size()),
            (note_share.size(), note_more.size()),
            "{width}"
        );
        assert_eq!(
            [share, more].map(|button| from_right(button, folder_width)),
            [note_share, note_more].map(|button| from_right(button, note_width)),
            "{width}"
        );
        let name = folder_name(&app.tree()).id;
        app.focus(name);
        app.set_value(name, long);
        app.settle();
        let tree = app.tree();
        let name = folder_name(&tree);
        assert_eq!(name.value(), Some(long));
        assert!(name.raw().bounds().unwrap().x1 <= share.x0, "{width}");
        assert_eq!(actions(&app), (share, more), "{width}");
        app.key_press("escape");
    }
}

fn current_route(app: &Harness) -> Route {
    app.app.update(|cx| {
        app.window
            .update(cx, |root, _, cx| root.workspace().read(cx).current_route())
            .unwrap()
    })
}

fn resize(app: &Harness, width: f32, height: f32) {
    app.app.update(|cx| {
        app.window
            .update(cx, |_, window, cx| {
                window.resize(gpui::size(gpui::px(width), gpui::px(height)));
                window.bounds_changed(cx);
            })
            .unwrap()
    });
    app.settle();
}

fn window_size(app: &Harness) -> (f32, f32) {
    app.app.update(|cx| {
        app.window
            .update(cx, |_, window, _| {
                let size = window.viewport_size();
                (f32::from(size.width), f32::from(size.height))
            })
            .unwrap()
    })
}

fn show_sidebar(app: &Harness) {
    app.press(app.tree().find(Role::Button, "Show sidebar").id);
    app.tree().find(Role::Navigation, "Workspace");
}

fn center(bounds: gpui::accesskit::Rect) -> gpui::Point<gpui::Pixels> {
    gpui::point(
        gpui::px(((bounds.x0 + bounds.x1) / 2.) as f32),
        gpui::px(((bounds.y0 + bounds.y1) / 2.) as f32),
    )
}

fn note_at(tree: &crate::tree::Tree, position: gpui::Point<gpui::Pixels>) -> Option<String> {
    let point =
        gpui::accesskit::Point::new(f32::from(position.x).into(), f32::from(position.y).into());
    tree.find(Role::List, "Timeline")
        .items(Role::Button)
        .into_iter()
        .find(|row| row.raw().bounds().is_some_and(|row| row.contains(point)))
        .map(|row| row.label().to_owned())
}

fn scroll_until(
    app: &Harness,
    position: gpui::Point<gpui::Pixels>,
    done: impl Fn(&crate::tree::Tree) -> bool,
) {
    for _ in 0..60 {
        if done(&app.tree()) {
            return;
        }
        app.wheel(position, -10.);
    }
    panic!(
        "the timeline never scrolled there:\n{}",
        app.tree().outline()
    );
}

#[test]
fn navigation_lists_folders_as_a_tree_and_keeps_an_open_folder_selected() {
    let app = Harness::start();
    show_sidebar(&app);
    let tree = app.tree();
    let navigation = tree.find(Role::Navigation, "Workspace");
    assert!(
        navigation.try_find(Role::Button, "Folders").is_none(),
        "{}",
        navigation.outline()
    );
    let folders = navigation.find(Role::List, "Folders");
    let clients = folders.find(Role::Button, "Clients");
    assert_eq!(
        (clients.raw().level(), clients.expanded()),
        (Some(1), Some(false))
    );
    assert!(navigation.try_find(Role::Button, "Northwind").is_none());
    navigation.find(Role::Button, "Research");

    app.press(clients.id);
    let tree = app.tree();
    let navigation = tree.find(Role::Navigation, "Workspace");
    assert_eq!(
        navigation.find(Role::Button, "Clients").expanded(),
        Some(true)
    );
    let northwind = navigation.find(Role::Button, "Northwind");
    assert_eq!(northwind.raw().level(), Some(2));
    assert_eq!(current_route(&app), Route::Home);
    app.press(navigation.find(Role::Button, "Clients").id);
    let tree = app.tree();
    let navigation = tree.find(Role::Navigation, "Workspace");
    assert!(navigation.try_find(Role::Button, "Northwind").is_none());
    app.press(navigation.find(Role::Button, "Clients").id);
    let tree = app.tree();
    let northwind = tree
        .find(Role::Navigation, "Workspace")
        .find(Role::Button, "Northwind");

    app.press(northwind.find(Role::Button, "Folder actions").id);
    app.press(app.tree().find(Role::MenuItem, "Folder settings").id);
    assert!(app.tree().try_find(Role::Navigation, "Workspace").is_none());
    show_sidebar(&app);
    let tree = app.tree();
    let navigation = tree.find(Role::Navigation, "Workspace");
    assert_eq!(
        navigation.find(Role::Button, "Northwind").selected(),
        Some(true)
    );
    assert!(
        tree.root()
            .items(Role::TextInput)
            .iter()
            .any(|input| input.value() == Some("Northwind")),
        "{}",
        tree.outline()
    );
}

#[test]
fn the_navigation_keeps_folders_and_settings_and_the_other_pages_open_elsewhere() {
    let app = Harness::start();
    pin_language(&app, "en");
    show_sidebar(&app);
    let tree = app.tree();
    let navigation = tree.find(Role::Navigation, "Workspace");
    for name in ["Home", "Calendar", "Templates", "Contacts"] {
        assert!(
            navigation.try_find(Role::Button, name).is_none(),
            "{name}\n{}",
            navigation.outline()
        );
    }
    app.press(tree.find(Role::Button, "Hide sidebar").id);
    assert!(app.tree().try_find(Role::Navigation, "Workspace").is_none());

    let calendar = app
        .tree()
        .find(Role::Button, "Open calendar")
        .raw()
        .bounds()
        .unwrap();
    let bar = app
        .tree()
        .find(Role::Button, "Ask anything")
        .raw()
        .bounds()
        .expect("a laid-out Ask bar");
    app.click(gpui::point(gpui::px(bar.x0 as f32 + 40.), center(bar).y));
    app.tree().find(Role::Complementary, "Chat");
    app.click(center(calendar));
    assert_eq!(current_route(&app), Route::Home);
    app.click(center(calendar));
    assert_eq!(current_route(&app), Route::Calendar);
    app.press(app.tree().find(Role::Button, "Go home").id);
    assert_eq!(current_route(&app), Route::Home);
    app.focus(app.tree().find(Role::List, "Timeline").id);
    app.keys(&["tab"]);
    let tree = app.tree();
    assert_eq!(tree.focus, tree.find(Role::Button, "Open calendar").id);
    app.key_press("enter");
    assert_eq!(current_route(&app), Route::Calendar);
    app.press(app.tree().find(Role::Button, "Go home").id);
    show_sidebar(&app);

    let folder = |app: &Harness, name: &str| {
        app.tree()
            .find(Role::Navigation, "Workspace")
            .find(Role::Button, name)
            .id
    };
    app.press(folder(&app, "Clients"));
    assert_eq!(current_route(&app), Route::Home);
    let actions = app
        .tree()
        .find(Role::Navigation, "Workspace")
        .find(Role::Button, "Northwind")
        .find(Role::Button, "Folder actions")
        .id;
    app.press(actions);
    app.press(app.tree().find(Role::MenuItem, "Folder settings").id);
    assert_eq!(current_route(&app), Route::Folder("f-northwind".into()));
    show_sidebar(&app);
    app.press(folder(&app, "Northwind"));
    assert_eq!(current_route(&app), Route::Folder("f-northwind".into()));

    app.open(Route::Session(SessionId("s-sync".into())));
    app.app.update(|cx| {
        app.window
            .update(cx, |root, _, cx| {
                root.workspace().clone().update(cx, |workspace, cx| {
                    if !workspace.sidebar_expanded() {
                        workspace.toggle_sidebar(cx);
                    }
                })
            })
            .unwrap()
    });
    app.settle();
    let tree = app.tree();
    tree.find(Role::Navigation, "Workspace");
    app.press(tree.find(Role::Button, "Hide sidebar").id);
    assert!(app.tree().try_find(Role::Navigation, "Workspace").is_none());
    app.press(app.tree().find(Role::Button, "Home").id);
    assert_eq!(current_route(&app), Route::Home);

    for (name, page) in [
        ("Folders", Route::Folders),
        ("Calendar", Route::Calendar),
        ("Contacts", Route::Contacts),
        ("Templates", Route::Templates),
    ] {
        app.open(Route::settings("app"));
        app.scroll_at(gpui::point(gpui::px(100.), gpui::px(400.)), -600.);
        let tree = app.tree();
        let row = tree
            .find(Role::Navigation, "Settings")
            .find(Role::List, "Library")
            .find(Role::Button, name);
        app.press(row.id);
        assert_eq!(current_route(&app), page, "{name}");
    }
}

#[cfg(debug_assertions)]
#[test]
fn a_failed_native_startup_shows_retry_on_settings_selected_in_the_navigation() {
    let (app, release) = Harness::held_startup();
    app.open(Route::settings("app"));
    release
        .send(Err(desktop_runtime::ServiceError::Failed(
            "disk is full".into(),
        )))
        .unwrap();
    app.until("the startup error", |tree| {
        tree.try_find(Role::Alert, "Native services failed to start: disk is full")
            .map(|_| ())
    });
    let tree = app.tree();
    tree.find(Role::Button, "Retry");
    let navigation = tree.find(Role::Navigation, "Workspace");
    assert_eq!(
        navigation.find(Role::Button, "Settings").selected(),
        Some(true)
    );
    for toggle in ["Hide sidebar", "Show sidebar"] {
        assert!(tree.try_find(Role::Button, toggle).is_none(), "{toggle}");
    }
}

#[test]
fn opening_a_note_from_home_with_the_right_panel_open_keeps_its_sidebar_hidden() {
    use desktop_gpui::chat::state::ChatEvent;
    let app = Harness::start();
    app.chat(|chat, window, cx| chat.event(ChatEvent::OpenRightPanel, window, cx));
    let row = app
        .tree()
        .find(Role::List, "Timeline")
        .items(Role::Button)
        .iter()
        .find(|row| row.label().contains("Welcome to Anarlog"))
        .unwrap()
        .id;
    app.press(row);
    let tree = app.tree();
    assert!(
        tree.try_find(Role::Navigation, "Workspace").is_none(),
        "{}",
        tree.outline()
    );
    tree.find(Role::Button, "Home");
}

#[test]
fn the_sidebar_and_docked_chat_leave_room_for_the_page_between_them() {
    use desktop_gpui::chat::state::ChatEvent;
    let app = Harness::start();
    let bounds = |role, name| app.tree().find(role, name).raw().bounds().unwrap();
    app.chat(|chat, window, cx| chat.event(ChatEvent::OpenRightPanel, window, cx));
    show_sidebar(&app);
    for (width, docked) in [(1280., true), (1029., true), (1028., false), (709., false)] {
        resize(&app, width, 606.);
        let navigation = bounds(Role::Navigation, "Workspace");
        let list = bounds(Role::List, "Timeline");
        let chat = bounds(Role::Complementary, "Chat");
        assert!(list.x0 > navigation.x1 && list.width() > 480., "{list:?}");
        assert!(chat.x0 > navigation.x1, "{chat:?} at {width}");
        assert_eq!(chat.x0 >= list.x1, docked, "{chat:?} at {width}");
    }
    app.press(app.tree().find(Role::Button, "Hide sidebar").id);
    for (width, docked) in [(1280., true), (820., true), (819., false), (500., false)] {
        resize(&app, width, 606.);
        let list = bounds(Role::List, "Timeline");
        let chat = bounds(Role::Complementary, "Chat");
        assert!(list.width() > 480., "{list:?} at {width}");
        assert_eq!(chat.x0 >= list.x1, docked, "{chat:?} at {width}");
    }
    resize(&app, 910., 606.);
    let chat = bounds(Role::Complementary, "Chat");
    let start = gpui::point(gpui::px(chat.x0 as f32 + 1.), center(chat).y);
    app.drag(start, gpui::point(gpui::px(200.), start.y));
    let dragged = bounds(Role::Complementary, "Chat");
    assert!(
        dragged.x0 < chat.x0 && dragged.x0 >= 500.,
        "{dragged:?} was {chat:?}"
    );
}

#[test]
fn the_event_in_a_note_opens_meeting_info_without_a_participant() {
    let app = Harness::start();
    app.open(Route::Session(SessionId("s-hiring".into())));
    let tree = app.tree();
    let event = tree.find(Role::Button, "Hiring debrief");
    assert!(
        event.raw().bounds().unwrap().y0
            > tree.find(Role::Button, "More").raw().bounds().unwrap().y1
    );
    assert_eq!(event.expanded(), Some(false));
    app.press(event.id);
    let tree = app.tree();
    tree.find(Role::Group, "Meeting info");
    assert!(tree.try_find(Role::Menu, "More").is_none());
    assert_eq!(
        tree.find(Role::Button, "Hiring debrief").expanded(),
        Some(true)
    );
    app.keys(&["escape"]);
    assert!(app.tree().try_find(Role::Group, "Meeting info").is_none());
    for key in ["enter", "space"] {
        app.focus(app.tree().find(Role::Button, "Hiring debrief").id);
        app.key_press(key);
        app.tree().find(Role::Group, "Meeting info");
        app.keys(&["escape"]);
        let tree = app.tree();
        assert!(tree.try_find(Role::Group, "Meeting info").is_none());
        assert_eq!(tree.focused().label(), "Hiring debrief", "{key}");
    }
}

#[test]
fn a_press_on_the_event_under_the_format_bar_opens_meeting_info_and_leaves_the_text_plain() {
    let app = Harness::start();
    run_sql(
        &app,
        "INSERT INTO session_documents (id, session_id, kind, body_format, body)
         VALUES ('hiring-summary', 's-hiring', 'summary', 'markdown', 'Strong hire');",
    );
    app.open(Route::Session(SessionId("s-hiring".into())));
    let italic = || {
        !folder_rows(
            &app,
            "SELECT id FROM session_documents WHERE id = 'hiring-summary' AND body LIKE '%italic%'",
        )
        .is_empty()
    };
    let marked = || {
        app.tree()
            .find(Role::Toolbar, "Format selection")
            .items(Role::Button)
            .iter()
            .filter(|mark| mark.toggled() == Some(gpui::Toggled::True))
            .map(|mark| mark.label().to_owned())
            .collect::<Vec<_>>()
    };
    app.focus(app.tree().root().items(Role::MultilineTextInput)[0].id);
    app.keys(&["secondary-a", "left"]);
    let event = (0..10)
        .find_map(|_| {
            app.keys(&["shift-right"]);
            let tree = app.tree();
            let event = tree.find(Role::Button, "Hiring debrief");
            let at = center(event.raw().bounds().unwrap());
            let at = gpui::accesskit::Point::new(f32::from(at.x).into(), f32::from(at.y).into());
            tree.find(Role::Toolbar, "Format selection")
                .items(Role::Button)
                .iter()
                .any(|mark| {
                    let mark = mark.raw().bounds().unwrap();
                    mark.contains(at) && mark.x0 + 2. < at.x && at.x < mark.x1 - 2.
                })
                .then_some(event.id)
        })
        .expect("the event behind a formatting button");

    app.press(event);
    app.tree().find(Role::Group, "Meeting info");
    assert_eq!(marked(), Vec::<String>::new());
    assert!(!italic());
    app.keys(&["escape"]);

    app.press(app.tree().find(Role::Button, "More").id);
    app.press(app.tree().find(Role::Button, "Hiring debrief").id);
    let tree = app.tree();
    tree.find(Role::Menu, "More");
    assert!(tree.try_find(Role::Group, "Meeting info").is_none());
    app.keys(&["escape"]);

    let mark = app.tree().find(Role::Button, "Italic").raw().bounds();
    app.click(center(mark.unwrap()));
    assert!(app.tree().try_find(Role::Group, "Meeting info").is_none());
    assert_eq!(marked(), ["Italic"]);
    app.until("the italic text stored", |_| italic().then_some(()));
}

fn open_two_paragraphs(app: &Harness) {
    run_sql(
        app,
        r#"INSERT INTO session_documents (id, session_id, kind, body_format, body)
         VALUES ('hiring-summary', 's-hiring', 'summary', 'prosemirror_json',
         '{"type":"doc","content":[
            {"type":"paragraph","content":[{"type":"text","text":"Everyone owns one area and reports back on Thursday with open questions for the team to settle before the release day ends, then shares the plan with support."}]},
            {"type":"paragraph","content":[{"type":"text","text":"Pricing stays flat"}]}
         ]}');"#,
    );
    app.open(Route::Session(SessionId("s-hiring".into())));
    app.focus(app.tree().root().items(Role::MultilineTextInput)[0].id);
}

fn format_button(app: &Harness, label: &str) -> Option<gpui::accesskit::Rect> {
    app.tree()
        .try_find(Role::Toolbar, "Format selection")?
        .try_find(Role::Button, label)?
        .raw()
        .bounds()
}

fn summary_contains(app: &Harness, text: &'static str) -> bool {
    folder_rows(
        app,
        "SELECT body FROM session_documents WHERE id = 'hiring-summary'",
    )[0]["body"]
        .as_str()
        .unwrap()
        .contains(text)
}

#[test]
fn the_format_bar_waits_for_release_and_sits_the_same_for_a_reversed_selection() {
    let app = Harness::start();
    open_two_paragraphs(&app);
    let runs = app.tree().root().items(Role::MultilineTextInput)[0]
        .items(Role::TextRun)
        .iter()
        .map(|run| run.raw().bounds().unwrap())
        .collect::<Vec<_>>();
    let (first, last) = (runs[0], runs[runs.len() - 1]);
    let start = gpui::point(
        gpui::px(first.x0 as f32 + 1.),
        gpui::px(first.y0 as f32 + 8.),
    );
    let end = gpui::point(gpui::px(last.x1 as f32 - 1.), gpui::px(last.y1 as f32 - 8.));
    let bars = [(start, end), (end, start)].map(|(from, to)| {
        app.click(from);
        app.pointer([
            gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                position: from,
                click_count: 1,
                ..Default::default()
            }),
            gpui::PlatformInput::MouseMove(gpui::MouseMoveEvent {
                position: to,
                pressed_button: Some(gpui::MouseButton::Left),
                ..Default::default()
            }),
        ]);
        assert_eq!(format_button(&app, "Bold"), None);
        app.pointer([gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
            position: to,
            click_count: 1,
            ..Default::default()
        })]);
        format_button(&app, "Bold").expect("the format bar after release")
    });
    assert_eq!(bars[0], bars[1]);
}

#[test]
fn a_mark_that_rewraps_the_selection_leaves_its_button_under_the_pointer() {
    let app = Harness::start();
    open_two_paragraphs(&app);
    app.keys(&["secondary-a"]);
    app.click(center(format_button(&app, "Show more").unwrap()));
    let code = format_button(&app, "Code").unwrap();
    for on in [true, false, true] {
        app.click(center(code));
        assert_eq!(format_button(&app, "Code"), Some(code));
        app.until("the toggled code", |_| {
            (summary_contains(&app, r#"{"type":"code"}"#) == on).then_some(())
        });
    }
    let italic = format_button(&app, "Italic").unwrap();
    app.click(gpui::point(
        gpui::px(italic.x1 as f32 + 1.),
        center(italic).y,
    ));
    assert_eq!(format_button(&app, "Italic"), Some(italic));
}

#[test]
fn a_double_click_on_show_more_adds_no_mark() {
    let app = Harness::start();
    open_two_paragraphs(&app);
    app.keys(&["secondary-a"]);
    let position = center(format_button(&app, "Show more").unwrap());
    for click_count in [1, 2] {
        app.pointer([
            gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                position,
                click_count,
                ..Default::default()
            }),
            gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
                position,
                click_count,
                ..Default::default()
            }),
        ]);
    }
    assert!(format_button(&app, "Show less").is_some());
    let marked = app
        .tree()
        .find(Role::Toolbar, "Format selection")
        .items(Role::Button)
        .iter()
        .any(|button| button.toggled() == Some(gpui::Toggled::True));
    assert!(!marked);
}

#[test]
fn a_double_click_on_show_less_keeps_the_selection() {
    let app = Harness::start();
    open_two_paragraphs(&app);
    app.keys(&["secondary-a"]);
    let selection = || {
        app.tree().root().items(Role::MultilineTextInput)[0]
            .raw()
            .text_selection()
            .copied()
    };
    let before = selection();
    app.click(center(format_button(&app, "Show more").unwrap()));
    let less = center(format_button(&app, "Show less").unwrap());
    app.double_click(less);
    let more = format_button(&app, "Show more").unwrap();
    assert!(more.x1 < f64::from(less.x), "the bar left the pointer");
    assert_eq!(selection(), before);
}

#[test]
fn a_format_bar_scrolled_away_under_the_pointer_stays_away() {
    let app = Harness::start();
    open_two_paragraphs(&app);
    let long = (0..80)
        .map(|_| r#"{"type":"paragraph","content":[{"type":"text","text":"Background detail"}]}"#)
        .collect::<Vec<_>>()
        .join(",");
    app.open(Route::Home);
    run_sql(
        &app,
        format!(
            r#"UPDATE session_documents SET body = '{{"type":"doc","content":[{long}]}}' WHERE id = 'hiring-summary'"#
        )
        .leak(),
    );
    app.open(Route::Session(SessionId("s-hiring".into())));
    app.focus(app.tree().root().items(Role::MultilineTextInput)[0].id);
    app.keys(&["secondary-home", "shift-down"]);
    let bold = center(format_button(&app, "Bold").unwrap());
    app.pointer([gpui::PlatformInput::MouseMove(gpui::MouseMoveEvent {
        position: bold,
        ..Default::default()
    })]);
    for _ in 0..12 {
        app.pointer([gpui::PlatformInput::Scroll(gpui::ScrollEvent {
            position: bold,
            delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.), gpui::px(-150.))),
            ..Default::default()
        })]);
    }
    assert_eq!(format_button(&app, "Bold"), None);
}

#[test]
fn the_link_button_adds_https_to_a_typed_address_and_reopens_the_link_to_remove_it() {
    let app = Harness::start();
    open_two_paragraphs(&app);
    app.keys(&["secondary-a", "left", "shift-right"]);
    app.click(center(format_button(&app, "Link").unwrap()));
    let tree = app.tree();
    assert_eq!(tree.focused().label(), "Link URL");
    app.set_value(tree.focus, "example.com/plan");
    app.keys(&["enter"]);
    app.until("the stored link", |_| {
        summary_contains(&app, r#""href":"https://example.com/plan""#).then_some(())
    });
    app.click(center(format_button(&app, "Link").unwrap()));
    let tree = app.tree();
    assert_eq!(tree.focused().value(), Some("https://example.com/plan"));
    let remove = tree
        .find(Role::Group, "Link")
        .find(Role::Button, "Remove")
        .raw();
    app.click(center(remove.bounds().unwrap()));
    app.until("the removed link", |_| {
        (!summary_contains(&app, "example.com")).then_some(())
    });
}

#[test]
fn a_press_on_retry_or_merge_under_the_format_bar_saves_the_note_and_leaves_the_text_plain() {
    const RETRY: &str = "Unsaved · Retry save";
    const MERGE: &str = "Merge nonoverlapping remote changes";
    for target in [RETRY, MERGE] {
        let app = Harness::start();
        run_sql(
            &app,
            r#"INSERT INTO session_documents (id, session_id, kind, body_format, body, updated_at)
               SELECT 'hiring-summary', 's-hiring', 'summary', 'prosemirror_json',
                 json_set(json_object('type', 'doc', 'content', json_group_array(json_object(
                   'type', 'paragraph', 'content', json_array(json_object(
                     'type', 'text', 'text', 'Line ' || value || ' of a long summary'))))),
                   '$.content[0].type', 'heading', '$.content[0].attrs', json('{"level":1}'),
                   '$.content[0].content[0].text', 'Hiring debrief'),
                 '2026-01-01T00:00:01.000Z'
               FROM json_each('[1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30]');
               CREATE TRIGGER fail_text BEFORE UPDATE ON session_documents WHEN NEW.body LIKE '%Mine%'
               BEGIN SELECT RAISE(ABORT, 'no such column'); END;"#,
        );
        app.open(Route::Session(SessionId("s-hiring".into())));
        app.focus(app.tree().root().items(Role::MultilineTextInput)[0].id);
        app.keys(&["secondary-a", "left", "down", "M", "i", "n", "e"]);
        app.until("the draft held back", |tree| {
            tree.try_find(Role::Button, RETRY).map(|_| ())
        });
        if target == MERGE {
            run_sql(
                &app,
                "UPDATE session_documents
                 SET body = json_set(body, '$.content[29].content[0].text', 'Theirs'),
                     updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
                 WHERE id = 'hiring-summary';",
            );
            app.until("the other version", |tree| {
                tree.try_find(Role::Button, MERGE).map(|_| ())
            });
        }
        app.keys(&["secondary-a", "left", "shift-right"]);
        let place = || {
            let tree = app.tree();
            let button = tree.find(Role::Button, target);
            let bar = tree
                .try_find(Role::Toolbar, "Format selection")
                .and_then(|bar| bar.raw().bounds());
            (button.id, button.raw().bounds().unwrap(), bar)
        };
        let (button, _, bar) = place();
        let mut seen = vec![bar.expect("the format bar").y0];
        for _ in 0..20 {
            let (_, row, bar) = place();
            if let Some(bar) = bar {
                assert!(bar.x0 < row.x1 && row.x0 < bar.x1);
                assert!(row.y1 <= bar.y0, "{row:?} {bar:?}");
                seen.push(bar.y0);
            }
            app.wheel(gpui::point(gpui::px(450.), gpui::px(300.)), -6.);
        }
        seen.dedup();
        assert!(seen.len() > 3, "the bar never moved in view: {seen:?}");
        run_sql(&app, "DROP TRIGGER fail_text;");
        app.press(button);
        let saved = serde_json::json!({
            "mine": 1,
            "theirs": i32::from(target == MERGE),
            "marks": 0
        });
        app.until("the saved draft", |tree| {
            let stored = folder_rows(
                &app,
                "SELECT body LIKE '%Mine%' AS mine, body LIKE '%Theirs%' AS theirs,
                   body LIKE '%marks%' AS marks
                 FROM session_documents WHERE id = 'hiring-summary'",
            );
            (stored == [saved.clone()] && tree.try_find(Role::Button, target).is_none())
                .then_some(())
        });
    }
}

#[test]
fn a_click_on_merge_in_a_scrolled_note_keeps_the_selection_for_the_next_typing() {
    const MERGE: &str = "Merge nonoverlapping remote changes";
    let app = Harness::start();
    run_sql(
        &app,
        r#"INSERT INTO session_documents (id, session_id, kind, body_format, body, updated_at)
           SELECT 'hiring-summary', 's-hiring', 'summary', 'prosemirror_json',
             json_object('type', 'doc', 'content', json_group_array(json_object(
               'type', 'paragraph', 'content', json_array(json_object(
                 'type', 'text', 'text', 'Line ' || value || ' of a long summary'))))),
             '2026-01-01T00:00:01.000Z'
           FROM json_each('[1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31,32,33,34,35,36,37,38,39,40]');
           CREATE TRIGGER fail_text BEFORE UPDATE ON session_documents WHEN NEW.body LIKE '%Mine%'
           BEGIN SELECT RAISE(ABORT, 'no such column'); END;"#,
    );
    app.open(Route::Session(SessionId("s-hiring".into())));
    app.focus(app.tree().root().items(Role::MultilineTextInput)[0].id);
    app.keys(&["secondary-a", "left"]);
    app.keys(&["down"; 30]);
    app.keys(&["M", "i", "n", "e"]);
    app.until("the draft held back", |tree| {
        tree.try_find(Role::Button, "Unsaved · Retry save")
            .map(|_| ())
    });
    run_sql(
        &app,
        "UPDATE session_documents
         SET body = json_set(body, '$.content[39].content[0].text', 'Theirs'),
             updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         WHERE id = 'hiring-summary';",
    );
    app.until("the other version", |tree| {
        tree.try_find(Role::Button, MERGE).map(|_| ())
    });
    app.keys(&["shift-left"; 4]);
    let selection = || {
        app.tree().root().items(Role::MultilineTextInput)[0]
            .raw()
            .text_selection()
            .copied()
    };
    let selected = selection();
    let merge = app.tree().find(Role::Button, MERGE).raw().bounds();
    let merge = center(merge.unwrap());

    run_sql(&app, "DROP TRIGGER fail_text;");
    app.drag(merge, merge + gpui::point(gpui::px(0.), gpui::px(200.)));
    assert_eq!(selection(), selected);
    app.tree().find(Role::Button, MERGE);

    app.click(merge);
    app.until("the merged draft", |tree| {
        tree.try_find(Role::Button, "Unsaved · Retry save")
            .is_none()
            .then_some(())
    });
    assert_eq!(selection(), selected);
    app.keys(&["O", "u", "r", "s"]);
    app.until("the typing where the draft was", |_| {
        (folder_rows(
            &app,
            r#"SELECT id FROM session_documents
               WHERE id = 'hiring-summary' AND body LIKE '%"OursLine %'
                 AND body LIKE '%Theirs%' AND body NOT LIKE '%Mine%'"#,
        )
        .len()
            == 1)
            .then_some(())
    });
}

#[test]
fn a_failed_participant_removal_keeps_the_person_and_shows_the_error_in_meeting_info() {
    let app = Harness::start();
    let sql = |statement: &'static str| {
        let reply = app
            .runtime
            .submit(move |services| async move {
                sqlx::raw_sql(statement)
                    .execute(services.db.pool())
                    .await
                    .map_err(|error| {
                        desktop_runtime::ServiceError::Failed(error.to_string().into())
                    })?;
                Ok(())
            })
            .unwrap();
        futures::executor::block_on(reply.receive()).unwrap();
        app.settle();
    };
    let removable = |tree: &crate::tree::Tree| {
        tree.root()
            .items(Role::Button)
            .iter()
            .map(|button| button.label().to_owned())
            .filter(|label| label.starts_with("Remove "))
            .collect::<Vec<_>>()
    };
    let everyone = [
        "Remove Alex Rivera",
        "Remove Maya Chen",
        "Remove Priya Patel",
    ];
    let failure = |previous: Option<gpui::accesskit::NodeId>| {
        app.until("the failed removal", |tree| {
            let panel = tree.root().try_find(Role::Group, "Meeting info")?;
            let alert = *panel.items(Role::Alert).first()?;
            if Some(alert.id) == previous {
                return None;
            }
            assert!(alert.label().starts_with("Could not remove participant: "));
            let (panel, shown) = (panel.raw().bounds()?, alert.raw().bounds()?);
            assert!(
                shown.y0 >= panel.y0 && shown.y1 <= panel.y1 && shown.x1 <= panel.x1,
                "{shown:?} leaves {panel:?}"
            );
            assert_eq!(tree.root().items(Role::Alert).len(), 1);
            assert_eq!(removable(tree), everyone);
            assert_eq!(tree.focused().label(), "Remove Alex Rivera");
            Some(alert.id)
        })
    };

    resize(&app, 500., 500.);
    app.open(Route::Session(SessionId("s-hiring".into())));
    app.press(app.tree().find(Role::Button, "Hiring debrief").id);
    sql(
        "CREATE TRIGGER fail_removal BEFORE UPDATE ON session_participants
         BEGIN SELECT RAISE(ABORT, 'synthetic'); END;",
    );
    app.focus(app.tree().find(Role::Button, "Remove Alex Rivera").id);
    app.key_press("enter");
    let first = failure(None);
    app.key_press("enter");
    failure(Some(first));

    sql("DROP TRIGGER fail_removal;");
    app.key_press("enter");
    app.until("the removed participant", |tree| {
        (removable(tree) == everyone[1..] && tree.root().items(Role::Alert).is_empty())
            .then_some(())
    });
    assert_eq!(app.tree().focused().label(), "Remove Maya Chen");
}

#[test]
fn a_participant_removal_that_fails_after_leaving_the_note_is_still_reported() {
    use desktop_gpui::contracts::{ProductRoute, WorkspaceEvent};

    enum Leave {
        Open(Route),
        Settings,
    }

    for leave in [
        Leave::Open(Route::Home),
        Leave::Open(Route::Session(SessionId("s-sync".into()))),
        Leave::Settings,
    ] {
        let app = Harness::start();
        app.open(Route::Session(SessionId("s-hiring".into())));
        app.press(app.tree().find(Role::Button, "Hiring debrief").id);
        let (held, holding) = futures::channel::oneshot::channel();
        let (release, released) = futures::channel::oneshot::channel::<()>();
        let failed =
            |error: sqlx::Error| desktop_runtime::ServiceError::Failed(error.to_string().into());
        let setup = app
            .runtime
            .submit(move |services| async move {
                sqlx::raw_sql(
                    "CREATE TRIGGER fail_removal BEFORE UPDATE ON session_participants
                     BEGIN SELECT RAISE(ABORT, 'synthetic'); END;",
                )
                .execute(services.db.pool())
                .await
                .map_err(failed)?;
                let lock = services
                    .db
                    .pool()
                    .begin_with("BEGIN IMMEDIATE")
                    .await
                    .map_err(failed)?;
                held.send(()).unwrap();
                released.await.unwrap();
                lock.rollback().await.map_err(failed)
            })
            .unwrap();
        futures::executor::block_on(holding).unwrap();
        app.press(app.tree().find(Role::Button, "Remove Alex Rivera").id);
        assert!(
            app.tree()
                .try_find(Role::Button, "Remove Alex Rivera")
                .is_none()
        );
        match leave {
            Leave::Open(route) => app.open(route),
            Leave::Settings => {
                app.app.update(|cx| {
                    app.window
                        .update(cx, |root, _, cx| {
                            root.workspace().clone().update(cx, |_, cx| {
                                cx.emit(WorkspaceEvent::Product(ProductRoute::Settings))
                            })
                        })
                        .unwrap()
                });
                app.settle();
                assert!(
                    app.tree()
                        .try_find(Role::Button, "Hiring debrief")
                        .is_none()
                );
            }
        }
        assert!(app.tree().root().items(Role::Alert).is_empty());
        release.send(()).unwrap();
        futures::executor::block_on(setup.receive()).unwrap();
        app.until("the notice", |tree| {
            tree.root()
                .items(Role::Alert)
                .iter()
                .any(|alert| alert.label().starts_with("Could not remove participant: "))
                .then_some(())
        });
    }
}

#[test]
fn note_actions_stay_in_the_home_row_and_out_of_docked_chat() {
    let app = Harness::start();
    app.open(Route::Session(SessionId("s-critique".into())));
    for (width, docked) in [
        (540., false),
        (620., false),
        (1024., true),
        (540., true),
        (820., true),
    ] {
        #[cfg(target_os = "linux")]
        if width == 820. {
            decorate(
                &app,
                gpui::Decorations::Client {
                    tiling: Default::default(),
                },
                gpui::WindowButtonLayout::linux_default(),
                gpui::WindowControls::default(),
            );
        }
        app.app.update(|cx| {
            app.window
                .update(cx, |_, window, cx| {
                    window.resize(gpui::size(gpui::px(width), gpui::px(620.)));
                    window.bounds_changed(cx);
                })
                .unwrap()
        });
        if width == 1024. {
            app.chat(|chat, window, cx| {
                chat.event(
                    desktop_gpui::chat::state::ChatEvent::OpenRightPanel,
                    window,
                    cx,
                )
            });
        }
        app.settle();
        let tree = app.tree();
        let bounds = |role, name| tree.find(role, name).raw().bounds().unwrap();
        let home = bounds(Role::Button, "Home");
        let tabs = bounds(Role::TabList, "Session note views");
        let share = bounds(Role::Button, "Share");
        let more = bounds(Role::Button, "More");
        assert!(
            home.x1 < tabs.x0 && tabs.x1 <= share.x0 && share.x1 <= more.x0,
            "{home:?} {tabs:?} {share:?} {more:?}"
        );
        for control in [tabs, share, more] {
            assert!(
                (center(home).y - center(control).y).abs() <= gpui::px(1.),
                "{width}: {home:?} {control:?}"
            );
        }
        assert!(more.x1 <= width as f64);
        if cfg!(target_os = "linux") && width == 820. {
            for name in ["Minimize", "Maximize", "Close"] {
                let control = bounds(Role::Button, name);
                assert!(control.y1 <= home.y0 && control.y1 <= tabs.y0);
            }
        } else {
            assert!(tree.try_find(Role::Button, "Minimize").is_none());
            assert!(home.y0 < 32.);
        }
        if width >= 820. {
            let chat = bounds(Role::Complementary, "Chat");
            assert!(more.x1 <= chat.x0);
            let mut edge = chat.x0;
            for name in ["Chat history", "Close chat"] {
                let control = bounds(Role::Button, name);
                assert!(
                    control.x0 >= edge && control.x1 <= chat.x1,
                    "{name}: {control:?} beside {chat:?}"
                );
                assert!(
                    (center(home).y - center(control).y).abs() <= gpui::px(1.),
                    "{name}: {home:?} {control:?}"
                );
                edge = control.x1;
            }
            #[cfg(target_os = "macos")]
            {
                let history = bounds(Role::Button, "Chat history");
                let close = bounds(Role::Button, "Close chat");
                let gap = gpui::px(((history.x1 + close.x0) / 2.) as f32);
                let before = app.title_bar_double_clicks();
                app.double_click(gpui::point(gap, center(history).y));
                assert_eq!(app.title_bar_double_clicks(), before + 1);
            }
        } else if docked {
            assert!(more.y1 <= bounds(Role::Complementary, "Chat").y0);
        }
    }
    let press = |name| app.press(app.tree().find(Role::Button, name).id);
    press("Chat history");
    app.tree().find(Role::Menu, "Recent chats");
    press("Chat history");
    assert!(app.tree().try_find(Role::Menu, "Recent chats").is_none());
    press("Close chat");
    assert!(app.tree().try_find(Role::Complementary, "Chat").is_none());
}

#[test]
fn the_note_picker_blocks_docked_chat_actions() {
    let app = Harness::start();
    app.open(Route::Session(SessionId("s-critique".into())));
    app.chat(|chat, window, cx| {
        chat.event(
            desktop_gpui::chat::state::ChatEvent::OpenRightPanel,
            window,
            cx,
        )
    });
    let close = app
        .tree()
        .find(Role::Button, "Close chat")
        .raw()
        .bounds()
        .unwrap();
    app.keys(&[if cfg!(target_os = "macos") {
        "cmd-k"
    } else {
        "ctrl-k"
    }]);
    app.tree().find(Role::Dialog, "Search notes and pages...");
    app.click(center(close));
    app.tree().find(Role::Complementary, "Chat");
}

#[test]
fn the_docked_chat_divider_resizes_from_the_note_title_row() {
    let app = Harness::start();
    app.open(Route::Session(SessionId("s-critique".into())));
    app.chat(|chat, window, cx| {
        chat.event(
            desktop_gpui::chat::state::ChatEvent::OpenRightPanel,
            window,
            cx,
        )
    });
    let tree = app.tree();
    let chat = tree
        .find(Role::Complementary, "Chat")
        .raw()
        .bounds()
        .unwrap();
    let home = tree.find(Role::Button, "Home").raw().bounds().unwrap();
    let start = gpui::point(gpui::px(chat.x0 as f32 + 1.), center(home).y);
    let end = start - gpui::point(gpui::px(50.), gpui::px(0.));
    app.drag(start, end);
    let tree = app.tree();
    let resized = tree
        .find(Role::Complementary, "Chat")
        .raw()
        .bounds()
        .unwrap();
    assert!(resized.x0 < chat.x0 - 40., "{resized:?} was {chat:?}");
    let history = tree
        .find(Role::Button, "Chat history")
        .raw()
        .bounds()
        .unwrap();
    assert!(history.x0 >= resized.x0 && history.x0 < resized.x0 + 12.);
}

#[test]
fn note_header_has_view_tabs_folder_and_a_more_menu() {
    let app = Harness::start();
    app.open(Route::Session(SessionId("s-critique".into())));
    let tree = app.tree();
    let views = tree.find(Role::TabList, "Session note views");
    let tabs = views.items(Role::Tab);
    assert!(tree.try_find(Role::TextInput, "Session title").is_none());
    let editor = tree.root().items(Role::MultilineTextInput)[0];
    assert_eq!(
        editor.value().unwrap().matches("Design critique").count(),
        1
    );
    tree.find(Role::Link, "Maya Chen");
    tree.find(Role::Link, "Priya Patel");
    assert!(tabs.len() > 1, "{}", views.outline());
    assert_eq!(
        tabs.iter()
            .filter(|tab| tab.selected() == Some(true))
            .count(),
        1
    );
    app.press(views.find(Role::Tab, "Transcript").id);
    let transcript = app.tree();
    assert_eq!(
        transcript.find(Role::TextInput, "Session title").value(),
        Some("Design critique")
    );
    transcript.find(Role::Link, "Maya Chen");
    app.press(transcript.find(Role::Tab, "Memos").id);
    let tree = app.tree();
    assert_eq!(
        tree.find(Role::TextInput, "Session title").value(),
        Some("Design critique")
    );
    assert_eq!(
        tree.find(Role::TabList, "Session note views")
            .find(Role::Tab, "Memos")
            .selected(),
        Some(true)
    );

    app.press(tree.find(Role::Button, "More").id);
    let tree = app.tree();
    assert_eq!(tree.find(Role::Button, "More").expanded(), Some(true));
    let menu = tree.find(Role::Menu, "More");
    assert_eq!(menu.id, tree.focus, "the open menu takes focus");
    for item in ["Move to", "Version history", "Export", "Delete"] {
        menu.find(Role::MenuItem, item);
    }
    assert!(menu.try_find(Role::MenuItem, "Meeting info").is_none());
    menu.find(Role::MenuItemCheckBox, "Always on Top");
    app.keys(&["down"]);
    let tree = app.tree();
    assert_eq!(tree.focused().role(), Role::MenuItem, "{}", tree.outline());
    assert_eq!(tree.focused().label(), "Resume recording");
    app.keys(&["down"]);
    assert_eq!(app.tree().focused().label(), "Move to");
}

#[test]
fn recording_actions_in_the_note_and_transcript_menus_follow_the_app_language() {
    use desktop_gpui::i18n;

    let app = Harness::start();
    app.app.update(|cx| i18n::set_locale("ko", cx));
    let expect = |label: &str| {
        let tree = app.tree();
        let item = tree.find(Role::MenuItem, label);
        assert_eq!(item.effective_language(), Some("ko"), "{label}");
        app.keys(&["escape"]);
    };
    for (session, label) in [("s-hiring", "녹음 시작"), ("s-critique", "녹음 재개")] {
        app.open(Route::Session(SessionId(session.into())));
        app.press(
            app.tree()
                .find(Role::Button, i18n::t_static("ko", "More"))
                .id,
        );
        expect(label);
    }
    let transcript = i18n::t_static("ko", "Transcript");
    app.press(app.tree().find(Role::Tab, transcript).id);
    let tab = app.tree().find(Role::Tab, transcript).raw().bounds();
    app.right_click(center(tab.unwrap()));
    expect("녹음 재개");
}

#[test]
fn note_tasks_are_checkboxes_and_slash_commands_a_listbox() {
    let app = Harness::start();
    app.open(Route::Session(SessionId("s-sync".into())));
    let tree = app.tree();
    let open = tree.find(Role::CheckBox, "Draft the pricing FAQ");
    assert_eq!(open.toggled(), Some(gpui::Toggled::False));
    app.press(open.id);
    assert_eq!(
        app.tree()
            .find(Role::CheckBox, "Draft the pricing FAQ")
            .toggled(),
        Some(gpui::Toggled::True)
    );

    app.keys(&["end", "enter", "/"]);
    let tree = app.tree();
    let commands = tree.find(Role::ListBox, "Commands");
    let options = commands.items(Role::ListBoxOption);
    assert!(options.len() > 3, "{}", commands.outline());
    assert_eq!(
        options
            .iter()
            .filter(|option| option.selected() == Some(true))
            .count(),
        1
    );
}

fn visible_slash_command(app: &Harness) -> (String, gpui::accesskit::Rect) {
    let tree = app.tree();
    let list = tree.find(Role::ListBox, "Commands");
    let area = list.raw().bounds().unwrap();
    let row = list
        .items(Role::ListBoxOption)
        .into_iter()
        .find(|option| option.selected() == Some(true))
        .unwrap();
    let bounds = row.raw().bounds().unwrap();
    assert!(
        bounds.y0 >= area.y0 && bounds.y1 <= area.y1,
        "{} at {bounds:?} is outside {area:?}",
        row.label()
    );
    (row.label().into(), area)
}

#[test]
fn slash_commands_keep_the_selected_row_in_view() {
    let app = Harness::start();
    app.open(Route::Session(SessionId("s-sync".into())));
    let press = |key| {
        app.keys(&[key]);
        visible_slash_command(&app).0
    };

    app.keys(&["end", "enter", "/"]);
    let (first, area) = visible_slash_command(&app);
    assert_eq!(first, "Text");
    let mut down = [""; 10].map(|_| press("down"));
    assert_eq!(down[8..], ["Divider", "Text"]);
    let up = [""; 10].map(|_| press("up"));
    down[..9].reverse();
    assert_eq!(up[..9], down[..9]);
    assert_eq!(up[9], "Text");

    let middle = gpui::point(
        gpui::px((area.x0 + area.x1) as f32 / 2.),
        gpui::px((area.y0 + area.y1) as f32 / 2.),
    );
    app.scroll_at(middle, -1000.);
    assert_eq!(press("down"), "Heading 1");
    assert_eq!([press("up"), press("up")], ["Text", "Divider"]);
    app.keys(&["l", "i"]);
    assert_eq!(visible_slash_command(&app).0, "Bullet List");
}

#[test]
fn slash_commands_stay_inside_the_smallest_window() {
    let app = Harness::start();
    let height = 500.;
    app.app.update(|cx| {
        app.window
            .update(cx, |_, window, _| {
                window.resize(gpui::size(gpui::px(500.), gpui::px(height)))
            })
            .unwrap()
    });
    app.open(Route::Session(SessionId("s-sync".into())));
    app.keys(&["secondary-a", "backspace"]);
    for line in 1..=9 {
        app.keys(&["/", "up"]);
        let (command, area) = visible_slash_command(&app);
        assert_eq!(command, "Divider");
        assert!(
            area.y1 <= f64::from(height),
            "line {line}: the list at {area:?} leaves the window"
        );
        app.keys(&["escape", "backspace", "enter"]);
    }
}

fn open_lines(app: &Harness, count: usize) {
    app.open(Route::Session(SessionId("s-sync".into())));
    app.focus(app.tree().root().items(Role::MultilineTextInput)[0].id);
    app.keys(&["secondary-a", "backspace"]);
    for _ in 0..count {
        app.keys(&["o", "k", "enter"]);
    }
}

fn note_text(app: &Harness) -> String {
    app.tree().root().items(Role::MultilineTextInput)[0]
        .value()
        .unwrap()
        .to_owned()
}

#[test]
fn slash_commands_never_touch_text_the_caret_moved_past() {
    let app = Harness::start();
    open_lines(&app, 4);
    app.keys(&["secondary-home", "end", "space", "/"]);
    let (_, area) = visible_slash_command(&app);
    let below = gpui::point(
        gpui::px(area.x1 as f32 + 40.),
        gpui::px(area.y0 as f32 + 80.),
    );
    app.click(below);
    assert!(app.tree().try_find(Role::ListBox, "Commands").is_none());
    app.keys(&["enter"]);
    assert_eq!(
        note_text(&app).replace('\n', " ").trim_end(),
        "ok / ok ok ok"
    );
}

#[test]
fn slash_commands_close_when_assistive_technology_replaces_the_note() {
    let app = Harness::start();
    open_lines(&app, 0);
    for text in ["Note /code", "Note /"] {
        app.keys(&["secondary-a", "backspace"]);
        app.keys(&["N", "o", "t", "e", "space", "/"]);
        app.tree().find(Role::ListBox, "Commands");
        let note = app.tree().root().items(Role::MultilineTextInput)[0].id;
        app.set_value(note, text);
        assert!(app.tree().try_find(Role::ListBox, "Commands").is_none());
        app.keys(&["enter"]);
        assert_eq!(note_text(&app), format!("{text}\n"));
    }
}

#[test]
fn slash_commands_stay_open_when_a_composition_refuses_a_replaced_note() {
    let app = Harness::start();
    open_lines(&app, 0);
    app.keys(&["N", "o", "t", "e", "space", "/"]);
    app.compose(Some("co"));
    let note = app.tree().root().items(Role::MultilineTextInput)[0].id;
    app.set_value(note, "Other text");
    assert_eq!(visible_slash_command(&app).0, "Code Block");
    app.compose(Some("h2"));
    app.compose(None);
    assert_eq!(note_text(&app), "Note /h2");
    app.keys(&["enter"]);
    assert_eq!(note_text(&app), "Note ");
    assert_eq!(app.tree().root().items(Role::Heading).len(), 1);
}

#[test]
fn slash_commands_sit_by_the_line_and_keep_the_pointer_to_themselves() {
    let app = Harness::start();
    open_lines(&app, 30);
    app.keys(&["/"]);
    let (_, full) = visible_slash_command(&app);
    app.keys(&["h", "2"]);
    let (command, short) = visible_slash_command(&app);
    assert_eq!(command, "Heading 2");
    assert_eq!(short.y1, full.y1, "a shorter list stays beside its line");
    app.keys(&["backspace", "backspace"]);

    let edge = gpui::point(
        gpui::px(full.x0 as f32 + 40.),
        gpui::px(full.y0 as f32 + 2.),
    );
    app.click(edge);
    app.keys(&["down"]);
    assert_eq!(visible_slash_command(&app).0, "Heading 1");
    let middle = center(full);
    app.wheel(middle, 1000.);
    app.wheel(middle, 1000.);
    assert_eq!(visible_slash_command(&app).1.y1, full.y1);

    app.wheel(gpui::point(gpui::px(full.x1 as f32 + 40.), middle.y), 1000.);
    assert!(app.tree().try_find(Role::ListBox, "Commands").is_none());
}

#[test]
fn slash_commands_match_translated_names_and_wait_for_the_composition() {
    let app = Harness::start();
    app.app.update(|cx| {
        desktop_gpui::i18n::set_locale("ko", cx);
    });
    open_lines(&app, 1);
    app.keys(&["/"]);
    app.compose(Some("제"));
    assert_eq!(visible_slash_command(&app).0, "제목 1");
    app.key_press("down");
    app.key_press("enter");
    assert_eq!(visible_slash_command(&app).0, "제목 1");
    assert_eq!(note_text(&app).lines().last(), Some("/제"));
    app.compose(None);
    app.keys(&["down", "enter"]);
    assert!(!note_text(&app).contains('/'));
    assert_eq!(app.tree().root().items(Role::Heading).len(), 1);
}

#[test]
fn chat_mentions_translate_missing_names_and_leave_real_ones_alone() {
    use desktop_gpui::{chat::state::ChatEvent, i18n};

    let app = Harness::start();
    run_sql(
        &app,
        "INSERT INTO sessions (id, title) VALUES ('blank-note', ' '), ('real-note', 'Untitled');
         INSERT INTO session_documents (id, session_id, kind, body_format, body) VALUES
         ('blank-note', 'blank-note', 'note', 'markdown', 'harborlight'),
         ('real-note', 'real-note', 'note', 'markdown', 'harborlight');
         UPDATE humans SET deleted_at = '2026-01-01T00:00:00Z' WHERE name = '';
         INSERT INTO humans (id, name) VALUES ('blank-human', ''), ('real-human', 'Unknown');
         INSERT INTO organizations (id, name) VALUES
         ('blank-org', ''), ('real-org', 'Unknown Organization');",
    );
    futures::executor::block_on(app.runtime.sync_search().unwrap().receive()).unwrap();
    app.chat(|chat, window, cx| chat.event(ChatEvent::Open, window, cx));
    let show_in = |locale| {
        app.app.update(|cx| {
            cx.set_global(i18n::LocaleState::new(locale));
            cx.refresh_windows();
        });
        app.settle();
    };
    let search = |query| {
        app.chat(|chat, _, cx| {
            chat.composer().update(cx, |composer, cx| {
                composer.clear(cx);
                composer.insert_text(query, cx);
            })
        });
    };
    let names = |count| {
        app.until("the matches", |tree| {
            let mut names = tree
                .root()
                .items(Role::ListBoxOption)
                .iter()
                .map(|option| (option.label().to_owned(), option.raw().language().is_some()))
                .collect::<Vec<_>>();
            names.sort();
            (names.len() == count).then_some(names)
        })
    };
    let missing = |locale, name, kind| {
        let name = i18n::t_static(locale, name);
        (format!("{name}, {}", i18n::t_static(locale, kind)), true)
    };
    let real = |name: &str| (name.to_owned(), false);
    let sorted = |mut names: Vec<_>| {
        names.sort();
        names
    };

    show_in("ko");
    search("@harborlight");
    assert_eq!(
        names(2),
        sorted(vec![missing("ko", "Untitled", "Notes"), real("Untitled")])
    );
    search("@unknown");
    for locale in ["ko", "hu"] {
        show_in(locale);
        assert_eq!(
            names(4),
            sorted(vec![
                missing(locale, "Unnamed", "People"),
                missing(locale, "Unnamed", "Organizations"),
                real("Unknown"),
                real("Unknown Organization"),
            ])
        );
    }

    let (organization, _) = missing("hu", "Unnamed", "Organizations");
    app.press(app.tree().find(Role::ListBoxOption, &organization).id);
    app.chat(|chat, _, cx| {
        let composer = chat.composer().read(cx);
        assert_eq!(composer.text(), "@Unknown Organization ");
        assert_eq!(composer.context_refs()[0].id, "blank-org");
    });
}

#[test]
fn chat_panel_names_its_toolbar_history_and_composer() {
    use desktop_gpui::chat::state::ChatEvent;

    let app = Harness::start();
    app.chat(|chat, window, cx| chat.event(ChatEvent::Open, window, cx));
    let tree = app.tree();
    let chat = tree.find(Role::Complementary, "Chat");
    assert!(chat.try_find(Role::Button, "New chat").is_none());
    for name in ["Open in right panel", "Chat history"] {
        chat.find(Role::Button, name);
    }
    let composer = chat.find(Role::MultilineTextInput, "Chat draft");
    assert_eq!(composer.raw().placeholder(), Some("Ask anything"));
    chat.find(Role::Button, "Start voice input");

    app.keys(&["x"]);
    let tree = app.tree();
    assert_eq!(
        tree.find(Role::MultilineTextInput, "Chat draft").value(),
        Some("x")
    );
    assert!(tree.try_find(Role::Button, "New chat").is_none());
    app.press(tree.find(Role::Button, "Chat history").id);
    let tree = app.tree();
    assert_eq!(
        tree.find(Role::Button, "Chat history").expanded(),
        Some(true)
    );
    let history = tree.find(Role::Menu, "Recent chats");
    assert!(
        !history.items(Role::MenuItemCheckBox).is_empty(),
        "{}",
        history.outline()
    );

    app.press(
        history
            .find(Role::MenuItemCheckBox, "Launch plan follow-ups")
            .id,
    );
    let tree = app.tree();
    assert!(tree.try_find(Role::Menu, "Recent chats").is_none());
    tree.find(Role::Button, "New chat");
    let messages = tree.find(Role::List, "Messages");
    let items = messages.items(Role::ListItem);
    assert!(items.iter().any(|item| item.label() == "You"));
    assert!(items.iter().any(|item| {
        item.label() == "Anarlog AI"
            && item
                .raw()
                .description()
                .is_some_and(|text| !text.is_empty())
    }));

    app.press(tree.find(Role::Button, "Open in right panel").id);
    let tree = app.tree();
    tree.find(Role::Button, "Close chat");
    assert!(tree.try_find(Role::Button, "Float chat").is_none());
    app.press(tree.find(Role::Button, "New chat").id);
    let tree = app.tree();
    tree.find(Role::Button, "Close chat");
    assert!(tree.try_find(Role::Button, "New chat").is_none());
}

#[test]
fn chat_history_expands_in_place_and_escape_dismisses_only_the_menu() {
    use desktop_gpui::chat::{state::ChatEvent, store};

    let app = Harness::start();
    let group = store::create_group(&app.runtime, "g-roadmap".into(), "Roadmap".into()).unwrap();
    futures::executor::block_on(group.receive()).unwrap();
    app.open(Route::Task("github_issue:acme/app#42".into()));
    for (mode, width) in [(ChatEvent::Open, 500.), (ChatEvent::OpenRightPanel, 910.)] {
        app.chat(|chat, window, cx| {
            window.resize(gpui::size(gpui::px(width), gpui::px(600.)));
            window.bounds_changed(cx);
            chat.event(mode, window, cx);
        });
        let tree = app.tree();
        let trigger = tree
            .find(Role::Button, "Chat history")
            .raw()
            .bounds()
            .unwrap();
        app.click(center(trigger));
        let tree = app.tree();
        let menu = tree
            .find(Role::Menu, "Recent chats")
            .raw()
            .bounds()
            .unwrap();
        let messages = tree.find(Role::List, "Messages").raw().bounds().unwrap();
        assert!(menu.y1 <= messages.y1, "{menu:?} overflows {messages:?}");
        let header = tree
            .find(Role::Button, "Chat history")
            .raw()
            .bounds()
            .unwrap();
        assert_eq!(header, trigger);
        assert!(menu.x1 <= f64::from(width));
        app.key_press("escape");
        let tree = app.tree();
        assert_eq!(
            tree.find(Role::Button, "Chat history").expanded(),
            Some(false)
        );
        assert!(tree.try_find(Role::Menu, "Recent chats").is_none());
        app.click(center(trigger));
        app.click(center(trigger));
        assert!(app.tree().try_find(Role::Menu, "Recent chats").is_none());
        app.click(center(trigger));
        let tree = app.tree();
        let action = if mode == ChatEvent::Open {
            "Open in right panel"
        } else {
            "Close chat"
        };
        app.click(center(
            tree.find(Role::Button, action).raw().bounds().unwrap(),
        ));
        let tree = app.tree();
        assert!(tree.try_find(Role::Menu, "Recent chats").is_none());
        if mode == ChatEvent::Open {
            tree.find(Role::Button, "Close chat");
            assert!(tree.try_find(Role::Button, "Float chat").is_none());
        } else {
            assert!(tree.try_find(Role::Complementary, "Chat").is_none());
        }
    }
}

#[test]
fn dismissing_history_keeps_a_narrow_docked_chat_open_as_ask() {
    let app = Harness::start();
    app.open(Route::Session(SessionId("s-critique".into())));
    app.chat(|chat, window, cx| {
        window.resize(gpui::size(gpui::px(760.), gpui::px(600.)));
        window.bounds_changed(cx);
        chat.event(
            desktop_gpui::chat::state::ChatEvent::OpenRightPanel,
            window,
            cx,
        );
    });
    app.press(app.tree().find(Role::Button, "Chat history").id);
    app.tree().find(Role::Menu, "Recent chats");
    app.click(gpui::point(gpui::px(20.), gpui::px(420.)));
    let tree = app.tree();
    assert!(tree.try_find(Role::Menu, "Recent chats").is_none());
    tree.find(Role::MultilineTextInput, "Chat draft");
}

#[test]
fn settings_navigation_and_controls_are_named() {
    let app = Harness::start();
    pin_language(&app, "en");
    app.open(Route::Settings("app".into()));
    let tree = app.tree();
    let nav = tree.find(Role::Navigation, "Settings");
    let rows = nav.items(Role::Button);
    assert_eq!(
        rows.iter().map(|row| row.label()).collect::<Vec<_>>(),
        [
            "Alex Rivera, Sign in to Anarlog",
            "Plan and billing",
            "Team, Requires Anarlog Pro",
            "General",
            "Notifications",
            "Permissions",
            "Shortcuts",
            "Meetings",
            "Dictation, Requires Anarlog Pro",
            "Voice",
            "Intelligence",
            "Privacy and data",
            "Sync, Requires Anarlog Pro",
            "Integrations",
            "Folders",
            "Calendar",
            "Contacts",
            "Templates",
        ],
        "{}",
        nav.outline()
    );
    assert_eq!(
        rows.iter()
            .filter(|row| row.selected() == Some(true))
            .count(),
        1
    );
    tree.find(Role::TextInput, "Search settings");
    tree.find(Role::Heading, "General");
    tree.find(Role::Button, "What's new");
    assert!(
        tree.root()
            .items(Role::Button)
            .iter()
            .all(|button| button.label() != "Show release notes")
    );
    let switches = tree.root().items(Role::Switch);
    assert!(!switches.is_empty(), "{}", tree.outline());
    for switch in &switches {
        assert!(!switch.label().is_empty(), "{}", switch.line());
        assert!(switch.toggled().is_some());
    }
    let language = tree.find(Role::Group, "Language");
    let select = language.items(Role::ComboBox)[0];
    assert_eq!(select.expanded(), Some(false));
    assert!(select.value().is_some());
    app.press(select.id);
    let tree = app.tree();
    let options = tree.root().items(Role::ListBoxOption);
    assert!(options.len() > 1, "{}", tree.outline());
    assert_eq!(
        options
            .iter()
            .filter(|option| option.selected() == Some(true))
            .count(),
        1
    );
    app.keys(&["escape"]);
    let theme = app.tree().find(Role::Group, "Theme").items(Role::ComboBox)[0].id;
    app.press(theme);
    let tree = app.tree();
    assert!(
        tree.root()
            .items(Role::ListBoxOption)
            .iter()
            .any(|option| option.label() == "Dark"),
        "a select below the fold opens when pressed: {}",
        tree.outline()
    );

    let reply = app
        .runtime
        .submit(|services| async move {
            services
                .executor
                .execute(
                    "INSERT INTO app_settings (id, value_json) VALUES ('ai_provider:llm:ollama', ?1)"
                        .into(),
                    vec![serde_json::json!(
                        r#"{"type":"llm","base_url":"http://127.0.0.1:1/v1","api_key":""}"#
                    )],
                )
                .await
                .map_err(|error| desktop_runtime::ServiceError::Failed(error.to_string().into()))?;
            Ok(())
        })
        .unwrap();
    futures::executor::block_on(reply.receive()).unwrap();
    app.open(Route::Settings("intelligence".into()));
    let tree = app.tree();
    tree.find(Role::ComboBox, "Default model");
    let custom = center(
        tree.find(Role::Group, "Custom")
            .find(Role::Button, "Set up")
            .raw()
            .bounds()
            .unwrap(),
    );
    app.scroll(300. - f32::from(custom.y));
    app.press(
        app.tree()
            .find(Role::Group, "Custom")
            .find(Role::Button, "Set up")
            .id,
    );
    let tree = app.tree();
    tree.find(Role::TextInput, "Base URL");
    tree.find(Role::PasswordInput, "API Key");
}

fn assert_named(tree: &crate::tree::Tree, place: &str) {
    let controls = [
        Role::Button,
        Role::Link,
        Role::CheckBox,
        Role::Switch,
        Role::RadioButton,
        Role::Tab,
        Role::MenuItem,
        Role::MenuItemCheckBox,
        Role::MenuItemRadio,
        Role::ListBoxOption,
        Role::ComboBox,
        Role::Dialog,
        Role::Heading,
    ];
    let unnamed = tree
        .all()
        .into_iter()
        .filter(|node| controls.contains(&node.role()) && node.label().trim().is_empty())
        .map(|node| node.line())
        .collect::<Vec<_>>();
    assert!(unnamed.is_empty(), "{place}: unnamed {unnamed:#?}");
}

#[test]
fn scheduled_recording_row_toggles_only_for_plans_that_include_it() {
    use desktop_gpui::product::account::{self, Account, Claims, User};

    let app = Harness::start();
    let set_pro = |pro: bool| {
        app.app.update(|cx| {
            account::set(
                Account {
                    user: Some(User {
                        id: "user-pro".into(),
                        email: None,
                        created_at: None,
                    }),
                    claims: Some(Claims {
                        entitlements: if pro {
                            vec!["hyprnote_pro".into()]
                        } else {
                            vec![]
                        },
                        ..Claims::default()
                    }),
                    ..Account::default()
                },
                cx,
            )
        });
        app.settle();
    };
    let label = "Record scheduled meetings automatically";
    let row = || {
        let tree = app.tree();
        let bounds = tree.find(Role::Group, label).raw().bounds().unwrap();
        let toggled = tree.find(Role::Switch, label).toggled();
        (
            gpui::point(gpui::px(bounds.x0 as f32 - 8.), center(bounds).y),
            toggled,
        )
    };
    app.open(Route::Settings("meetings".into()));
    set_pro(true);
    let (_, saved) = row();

    set_pro(false);
    app.click(row().0);
    app.settle();
    set_pro(true);
    assert_eq!(row().1, saved, "a free account can't toggle from the row");

    app.click(row().0);
    app.settle();
    assert_ne!(row().1, saved, "a Pro row click flips its switch");
}

#[test]
fn privacy_consent_rows_change_only_from_their_own_switch() {
    let app = Harness::start();
    app.open(Route::Settings("privacy".into()));
    for label in ["Share usage data", "Share error reports"] {
        let tree = app.tree();
        let row = tree.find(Role::Group, label).raw().bounds().unwrap();
        let switch = tree.find(Role::Switch, label);
        let (saved, target) = (switch.toggled(), center(switch.raw().bounds().unwrap()));

        app.click(gpui::point(gpui::px(row.x0 as f32 - 8.), center(row).y));
        app.settle();
        assert_eq!(
            app.tree().find(Role::Switch, label).toggled(),
            saved,
            "{label} must not change from a row click"
        );

        app.click(target);
        app.settle();
        assert_ne!(app.tree().find(Role::Switch, label).toggled(), saved);
    }
}

#[test]
fn system_permissions_have_a_page_apart_from_privacy_and_data() {
    let app = Harness::start();
    pin_language(&app, "ko");
    let text = |label| desktop_gpui::i18n::t_static("ko", label);
    let microphone = |tree: &crate::tree::Tree| {
        tree.all()
            .iter()
            .any(|node| {
                node.role() == Role::Button
                    && node
                        .label()
                        .starts_with(&format!("{}, ", text("Microphone")))
            })
            .then_some(())
    };

    app.open(Route::Settings("permissions".into()));
    app.until("the microphone permission", microphone);
    let tree = app.tree();
    let headings = tree.root().items(Role::Heading);
    assert_eq!(
        headings.iter().map(|node| node.label()).collect::<Vec<_>>(),
        [text("Permissions")]
    );
    let nav = tree.find(Role::Navigation, text("Settings"));
    assert_eq!(
        nav.items(Role::Button)
            .iter()
            .filter(|row| row.selected() == Some(true))
            .map(|row| row.label())
            .collect::<Vec<_>>(),
        [text("Permissions")]
    );

    app.open(Route::Settings("privacy".into()));
    let tree = app.tree();
    tree.find(Role::Heading, text("Privacy and data"));
    tree.find(Role::Switch, text("Share usage data"));
    assert!(microphone(&tree).is_none(), "{}", tree.outline());
}

#[test]
fn dictation_shortcut_capture_starts_only_from_its_own_button() {
    use desktop_gpui::product::account::{self, Account, Claims, User};

    let app = Harness::start();
    let button = |prefix: &str| {
        app.tree()
            .all()
            .into_iter()
            .find(|node| node.role() == Role::Button && node.label().starts_with(prefix))
            .map(|node| node.id)
            .unwrap_or_else(|| panic!("{prefix}"))
    };
    let focused = || app.tree().focused().label().to_owned();
    let capturing = || {
        app.tree()
            .try_find(Role::Button, "Press shortcut…")
            .is_some()
    };
    app.open(Route::Settings("shortcuts".into()));
    app.focus(button("Dictation shortcut, "));
    app.key_press("enter");
    assert!(!capturing(), "a plan-gated button ignores Enter");
    app.focus(button("Recording shortcut, "));
    app.key_press("shift-tab");
    assert!(
        !focused().starts_with("Dictation shortcut, "),
        "Tab skips a plan-gated button"
    );

    app.app.update(|cx| {
        account::set(
            Account {
                user: Some(User {
                    id: "user-pro".into(),
                    email: None,
                    created_at: None,
                }),
                claims: Some(Claims {
                    entitlements: vec!["hyprnote_pro".into()],
                    ..Claims::default()
                }),
                ..Account::default()
            },
            cx,
        )
    });
    app.app.update(|cx| {
        app.window
            .update(cx, |_, window, cx| {
                window.resize(gpui::size(gpui::px(500.), gpui::px(900.)));
                window.bounds_changed(cx);
            })
            .unwrap()
    });
    app.settle();
    let shortcut = || {
        app.tree()
            .all()
            .into_iter()
            .find(|node| {
                node.role() == Role::Button && node.label().starts_with("Dictation shortcut, ")
            })
            .and_then(|node| node.raw().bounds())
            .expect("the dictation shortcut button")
    };

    for page in ["dictation", "shortcuts"] {
        app.open(Route::Settings(page.into()));
        let button = shortcut();
        assert!(
            button.x1 <= 500.,
            "{page}: the button must fit a 500px window"
        );
        app.click(gpui::point(
            gpui::px(button.x1 as f32 + 8.),
            center(button).y,
        ));
        app.settle();
        assert!(
            !capturing(),
            "{page}: a click beside the button must not record"
        );

        app.click(center(button));
        app.settle();
        assert!(capturing(), "{page}");

        app.keys(&["escape"]);
        assert!(!capturing(), "{page}: Escape cancels recording");
        shortcut();

        app.key_press("tab");
        app.key_press("shift-tab");
        assert!(
            focused().starts_with("Dictation shortcut, "),
            "{page}: Tab reaches the button"
        );
        app.key_press("enter");
        assert!(capturing(), "{page}: Enter starts recording");
        app.key_press("enter");
        assert!(
            !capturing(),
            "{page}: the Enter that ends recording doesn't start it again"
        );
        app.key_press("space");
        assert!(capturing(), "{page}: Space starts recording");
        app.keys(&["escape"]);
        assert!(!capturing(), "{page}: Escape cancels recording");
    }

    app.key_press("tab");
    assert!(focused().starts_with("Recording shortcut, "));
    app.key_press("space");
    assert!(capturing(), "Space starts recording the meeting shortcut");
    app.keys(&["escape"]);
    assert!(!capturing());

    let recording = || {
        app.tree()
            .all()
            .into_iter()
            .find(|node| {
                node.role() == Role::Button && node.label().starts_with("Recording shortcut, ")
            })
            .map(|node| node.label().to_owned())
            .expect("the recording shortcut button")
    };
    let assigned = recording();
    app.press(button("Search shortcuts"));
    app.keys(&["r", "e", "c"]);
    app.focus(button("Recording shortcut, "));
    app.key_press("space");
    assert!(capturing());
    app.focus(app.tree().find(Role::TextInput, "Search shortcuts").id);
    assert!(!capturing(), "focusing the search ends recording");
    let suspended = app.app.update(|cx| {
        desktop_gpui::recording_shortcut::RecordingShortcutStatus::global(cx)
            .is_some_and(|status| status.read(cx).capturing_shortcut)
    });
    assert!(!suspended, "global shortcuts resume");
    app.keys(&["o", "r", "d"]);
    app.keys(&["escape"]);
    assert_eq!(
        recording(),
        assigned,
        "typing into the search assigns nothing"
    );
}

#[test]
fn every_page_names_its_controls() {
    let app = Harness::start();
    assert_named(&app.tree(), "main");
    for route in [
        Route::Session(SessionId("s-sync".into())),
        Route::Session(SessionId("s-critique".into())),
        Route::Calendar,
        Route::Templates,
        Route::Folders,
        Route::Automations,
        Route::Contacts,
    ] {
        let place = format!("{route:?}");
        app.open(route);
        assert_named(&app.tree(), &place);
    }
    for page in [
        "app",
        "profile",
        "plan",
        "account",
        "billing",
        "referrals",
        "insights",
        "team",
        "sync",
        "appearance",
        "notifications",
        "shortcuts",
        "ai",
        "dictation",
        "meetings",
        "imports",
        "crm",
        "privacy",
        "permissions",
        "developers",
    ] {
        app.open(Route::Settings(page.into()));
        assert_named(&app.tree(), page);
    }
    app.open(Route::Settings("account".into()));
    app.tree().find(Role::Button, "Your insights, Open");
}

#[test]
fn onboarding_steps_have_headings_and_named_actions() {
    use desktop_gpui::product::onboarding::{Access, OnDevice, OnboardingPreview, State, Step};

    let app = Harness::start();
    let preview = |step, state: State| {
        app.app.update(|cx| {
            cx.set_global(OnboardingPreview {
                step: Some(step),
                state,
            })
        });
    };
    let granted = State {
        microphone: Access::Authorized,
        system_audio: Access::Authorized,
        accessibility: Access::Authorized,
        enabled_calendars: 1,
        skipped_login: true,
        ..State::default()
    };
    if cfg!(target_os = "macos") {
        preview(Step::Permissions, State::default());
        app.open(Route::Onboarding);
        let tree = app.tree();
        tree.find(Role::Heading, "Start with permissions");
        assert!(
            !tree.root().items(Role::Button).is_empty(),
            "{}",
            tree.outline()
        );
        assert_named(&tree, "permissions");
        tree.find(Role::Button, "Help Anarlog read meeting activity");
        let skip = "Continue without Accessibility";
        assert!(tree.try_find(Role::Button, skip).is_none());
        preview(
            Step::Permissions,
            State {
                microphone: Access::Authorized,
                system_audio: Access::Authorized,
                accessibility: Access::Denied,
                ..State::default()
            },
        );
        app.settle();
        let denied = app.tree();
        let pane = *desktop_gpui::platform::permissions::ACCESSIBILITY_PANE;
        let retry = denied.find(Role::Button, &format!("Open {pane} in System Settings"));
        assert!(retry.clickable() && !retry.disabled());
        assert!(denied.try_find(Role::Button, skip).is_none());
        assert!(denied.try_find(Role::Heading, "Create account").is_none());
    } else {
        preview(Step::Login, granted.clone());
        app.open(Route::Onboarding);
    }
    for step in [Step::Login, Step::Calendar, Step::Imports, Step::Final] {
        preview(step, granted.clone());
        app.settle();
        let tree = app.tree();
        assert_named(&tree, &format!("{step:?}"));
        assert!(!tree.root().items(Role::Heading).is_empty(), "{step:?}");
    }
    app.tree().find(Role::Button, "Open Anarlog");
    preview(
        Step::Final,
        State {
            enabled_calendars: 0,
            ..granted.clone()
        },
    );
    app.settle();
    let done = app.tree();
    for claim in ["Calendar connected", "Meeting history imported"] {
        assert!(
            done.try_find(Role::Heading, claim).is_none(),
            "{}",
            done.outline()
        );
    }
    let skipped = done
        .root()
        .items(Role::Heading)
        .into_iter()
        .filter(|heading| heading.label() == "Skipped")
        .count();
    assert_eq!(skipped, 3, "{}", done.outline());
    preview(
        Step::Final,
        State {
            imported: Some("Meetings imported".into()),
            ..granted.clone()
        },
    );
    app.settle();
    let done = app.tree();
    done.find(Role::Heading, "Calendar connected");
    done.find(Role::Heading, "Meeting history imported");
    preview(
        Step::Calendar,
        State {
            enabled_calendars: 0,
            calendars: vec![desktop_gpui::workspace::calendar_sidebar::CalendarRow {
                id: "work".into(),
                name: "Work".into(),
                enabled: false,
                provider: "google".into(),
                source: "ada@example.com".into(),
                color: "".into(),
                connection: "google-1".into(),
            }],
            google_connected: true,
            ..granted
        },
    );
    app.settle();
    app.tree().find(Role::CheckBox, "Work");
    preview(
        Step::Login,
        State {
            on_device: Some(OnDevice::Offered),
            ..State::default()
        },
    );
    app.settle();
    app.tree().find(Role::Button, "Use on-device AI");
    preview(
        Step::Calendar,
        State {
            on_device: Some(OnDevice::Chosen),
            skipped_login: true,
            ..State::default()
        },
    );
    app.settle();
    app.tree().find(Role::Heading, "Using on-device AI");
}

#[test]
fn the_final_onboarding_step_is_usable_from_the_keyboard() {
    use desktop_gpui::product::onboarding::{OnboardingPreview, State, Step};

    let app = Harness::start();
    app.app.update(|cx| {
        cx.set_global(OnboardingPreview {
            step: Some(Step::Final),
            state: State::default(),
        })
    });
    app.open(Route::Onboarding);
    let press = |key: &'static str| {
        app.key_press(key);
        let tree = app.tree();
        let node = tree.focused();
        (node.role(), node.label().to_owned())
    };
    let button = |label: &str| (Role::Button, label.to_owned());
    let in_view = || {
        let bounds = app.tree().focused().raw().bounds().unwrap();
        assert!(bounds.y0 >= 48. && bounds.y1 <= 150., "{bounds:?}");
    };
    let links = [
        ("Discord", "https://anarlog.so/discord"),
        ("GitHub", "https://github.com/fastrepl/anarlog"),
        ("X", "https://x.com/anarlogapp"),
    ];

    resize(&app, 500., 150.);
    assert_eq!(press("tab"), button("Mute"));
    assert_eq!(press("space"), button("Unmute"));
    assert_eq!(press("enter"), button("Mute"));
    for (label, url) in links {
        assert_eq!(press("tab"), (Role::Link, label.to_owned()));
        in_view();
        press("enter");
        assert_eq!(app.platform.opened_urls.take(), [url]);
    }
    assert_eq!(press("tab"), button("Open Anarlog"));
    in_view();
    assert_eq!(press("tab"), button("Mute"));
    assert_eq!(press("shift-tab"), button("Open Anarlog"));
    assert_eq!(press("shift-tab"), (Role::Link, "X".to_owned()));
    assert_eq!(press("ctrl-tab"), (Role::Link, "X".to_owned()));
}

struct Approvals;

impl desktop_gpui::product::cloud::calls::CloudCalls for Approvals {
    fn rpc(
        &self,
        _: &'static str,
        _: serde_json::Value,
    ) -> futures::future::BoxFuture<'static, desktop_runtime::Result<serde_json::Value>> {
        unreachable!()
    }

    fn api(
        &self,
        _: reqwest::Method,
        _: String,
        _: Option<serde_json::Value>,
    ) -> futures::future::BoxFuture<'static, desktop_runtime::Result<serde_json::Value>> {
        unreachable!()
    }

    fn select(
        &self,
        _: &'static str,
        _: Vec<(&'static str, String)>,
    ) -> futures::future::BoxFuture<'static, desktop_runtime::Result<serde_json::Value>> {
        unreachable!()
    }

    fn open_web(
        &self,
        _: &'static str,
        _: Vec<(&'static str, String)>,
        _: Option<&'static str>,
    ) -> futures::future::BoxFuture<'static, desktop_runtime::Result<()>> {
        unreachable!()
    }

    fn copy_text(
        &self,
        _: zeroize::Zeroizing<String>,
    ) -> futures::future::BoxFuture<'static, desktop_runtime::Result<()>> {
        unreachable!()
    }

    fn invitation_url(&self, _: &str, _: &str) -> desktop_runtime::Result<String> {
        unreachable!()
    }

    fn devices(
        &self,
    ) -> futures::future::BoxFuture<'static, desktop_runtime::Result<serde_json::Value>> {
        unreachable!()
    }

    fn sync_state(
        &self,
    ) -> futures::future::BoxFuture<
        'static,
        desktop_runtime::Result<desktop_gpui::product::cloud::calls::SyncState>,
    > {
        unreachable!()
    }

    fn sync(
        &self,
        _: desktop_gpui::product::cloud::calls::SyncCommand,
    ) -> futures::future::BoxFuture<
        'static,
        desktop_runtime::Result<Option<zeroize::Zeroizing<String>>>,
    > {
        panic!("a key reached the approval dialog")
    }

    fn refresh_account(&self, _: &mut gpui::App) {}
}

const TRIAL_KEYS: [(&str, &str); 5] = [
    ("enter", "Your Pro trial just started"),
    ("space", "Your Pro trial just started"),
    ("tab", "Got it"),
    ("tab", "Got it"),
    ("shift-tab", "Got it"),
];

fn show_trial_dialog(app: &Harness, user: &str, days: i64) {
    use desktop_gpui::product::account::{self, Account, Claims, User};

    app.app.update(|cx| {
        account::set(
            Account {
                user: Some(User {
                    id: user.into(),
                    email: None,
                    created_at: None,
                }),
                claims: Some(Claims {
                    subscription_status: (days > 0).then(|| "trialing".into()),
                    trial_end: Some(account::now() + days * 86_400 - 60),
                    ..Claims::default()
                }),
                workspaces: Some(Vec::new().into()),
                ..Account::default()
            },
            cx,
        )
    });
    app.until("the trial dialog", |tree| {
        tree.root().items(Role::Dialog).first().map(|_| ())
    });
}

fn show_device_approval(app: &Harness, request: &str) {
    use desktop_gpui::product::cloud::{
        calls::{AccountCloud, DeviceRequest},
        device_approval_view,
    };

    app.app.update(|cx| {
        cx.set_global(AccountCloud(std::sync::Arc::new(Approvals)));
        device_approval_view::ask(
            vec![DeviceRequest {
                request_id: request.into(),
                commitment: request.into(),
                name: None,
                platform: None,
                created_at: None,
            }],
            cx,
        )
    });
    app.settle();
}

#[test]
fn a_dialog_over_onboarding_keeps_keys_from_the_controls_behind_it() {
    use desktop_gpui::product::onboarding::{OnboardingPreview, State, Step};

    let app = Harness::start();
    app.app.update(|cx| {
        cx.set_global(OnboardingPreview {
            step: Some(Step::Final),
            state: State::default(),
        });
    });
    app.open(Route::Onboarding);
    let focused = || app.tree().focused().label().to_owned();
    let ignores_keys = || {
        let before = focused();
        for key in ["tab", "shift-tab", "enter", "space"] {
            app.key_press(key);
            assert_eq!(focused(), before, "{key}");
        }
        assert!(app.platform.opened_urls.borrow().is_empty());
    };

    show_trial_dialog(&app, "synthetic", 10);
    for (key, focus) in TRIAL_KEYS {
        app.key_press(key);
        assert_eq!(focused(), focus, "{key}");
    }
    assert!(app.platform.opened_urls.borrow().is_empty());
    app.click(gpui::point(gpui::px(5.), gpui::px(300.)));
    assert!(app.tree().root().items(Role::Dialog).is_empty());
    app.key_press("tab");
    assert_eq!(focused(), "Mute");

    show_device_approval(&app, "synthetic");
    ignores_keys();
}

#[test]
fn a_dialog_over_an_earlier_onboarding_step_pauses_keys_until_it_closes() {
    use desktop_gpui::product::onboarding::{OnboardingPreview, State, Step};

    let app = Harness::start();
    app.app.update(|cx| {
        cx.set_global(OnboardingPreview {
            step: Some(Step::Login),
            state: State::default(),
        });
    });
    app.open(Route::Onboarding);
    let focused = || app.tree().focused().label().to_owned();
    let ignores_keys = |step: &str| {
        let before = focused();
        for key in [
            "tab",
            "shift-tab",
            "enter",
            "enter",
            "space",
            "down",
            "escape",
        ] {
            app.key_press(key);
            assert_eq!(focused(), before, "{key}");
            app.tree().find(Role::Heading, step);
        }
    };
    let use_trial_dialog = |step: &str, close: &dyn Fn()| {
        show_trial_dialog(&app, step, 10);
        for (key, focus) in TRIAL_KEYS {
            app.key_press(key);
            assert_eq!(focused(), focus, "{key}");
            app.tree().find(Role::Heading, step);
        }
        close();
        assert!(app.tree().root().items(Role::Dialog).is_empty());
    };
    let click = || app.click(gpui::point(gpui::px(5.), gpui::px(300.)));
    let escape = || app.key_press("escape");

    for (step, next, close) in [
        ("Create account", "Connect calendar", &click as &dyn Fn()),
        ("Connect calendar", "Bring your meeting history", &escape),
    ] {
        while focused() != "Skip" {
            app.key_press("tab");
        }
        use_trial_dialog(step, close);
        assert_eq!(focused(), "Skip");
        app.key_press("enter");
        assert_eq!(focused(), next);
    }

    while focused() != "More import options" {
        app.key_press("tab");
    }
    app.key_press("enter");
    app.key_press("down");
    use_trial_dialog("Bring your meeting history", &escape);
    assert_eq!(focused(), "Use files");
    app.key_press("escape");
    assert_eq!(focused(), "More import options");

    show_device_approval(&app, "synthetic");
    ignores_keys("Bring your meeting history");
}

#[test]
fn the_earlier_onboarding_steps_are_usable_from_the_keyboard() {
    use desktop_gpui::{
        product::onboarding::{OnboardingPreview, State, Step},
        workspace::calendar_sidebar::CalendarRow,
    };

    let app = Harness::start();
    app.app.update(|cx| {
        cx.set_global(OnboardingPreview {
            step: Some(Step::Login),
            state: State {
                enabled_calendars: 1,
                calendars: vec![CalendarRow {
                    id: "work".into(),
                    name: "Work".into(),
                    enabled: true,
                    provider: "google".into(),
                    source: "ada@example.com".into(),
                    color: "".into(),
                    connection: "google-1".into(),
                }],
                imported: Some("Meetings imported".into()),
                ..State::default()
            },
        })
    });
    app.open(Route::Onboarding);
    let press = |key: &'static str| {
        app.key_press(key);
        let tree = app.tree();
        let node = tree.focused();
        (node.role(), node.label().to_owned())
    };
    let button = |label: &str| (Role::Button, label.to_owned());
    let heading = |label: &str| (Role::Heading, label.to_owned());
    let tab = |expected: (Role, String)| {
        assert_eq!(press("tab"), expected);
        let bounds = app.tree().focused().raw().bounds().unwrap();
        assert!(
            bounds.y0 >= 48. && bounds.y1 <= 200.,
            "{expected:?} {bounds:?}"
        );
    };

    resize(&app, 500., 200.);
    assert_eq!(press("tab"), button("Mute"));
    tab(button("Skip"));
    tab(button("Get started"));
    assert_eq!(press("tab"), button("Mute"));
    assert_eq!(press("shift-tab"), button("Get started"));
    assert_eq!(press("shift-tab"), button("Skip"));

    for key in ["enter", "enter", "space"] {
        assert_eq!(press(key), heading("Connect calendar"));
    }
    tab(button("Skip"));
    if cfg!(target_os = "macos") {
        tab(button("Connect Apple Calendar"));
    }
    tab(button("Connect Google Calendar"));
    tab(button("Connect Outlook"));
    tab((Role::CheckBox, "Work".to_owned()));
    tab(button("Continue"));

    for _ in 0..2 {
        assert_eq!(press("enter"), heading("Bring your meeting history"));
    }
    tab(button("Skip"));
    tab(button("Google Meet"));
    press("space");
    app.tree().find(Role::Button, "Google Meet");
    tab(button("Sign in to connect"));
    let more = button("More import options");
    tab(more.clone());
    let menu_open = || app.tree().try_find(Role::Button, "Use files").is_some();
    assert_eq!(press("enter").0, Role::ListBox);
    assert_eq!(press("enter").0, Role::ListBox);
    assert_eq!(press("down"), button("Use files"));
    assert_eq!(press("escape"), more);
    assert!(!menu_open());
    press("space");
    press("up");
    assert_eq!(press("enter"), more);
    assert!(!menu_open());
    press("enter");
    tab(button("Continue"));
    assert!(!menu_open());
    tab(button("Skip for now"));
    assert_eq!(press("enter"), heading("Ready to go"));
    assert_eq!(press("shift-tab"), button("Mute"));
}

#[derive(Clone, Copy)]
enum KeyEvent {
    Down,
    Repeat,
    Up,
}

fn key_event(app: &Harness, key: &'static str, event: KeyEvent) {
    use gpui::AppContext as _;

    let keystroke = gpui::Keystroke::parse(key).unwrap();
    let input = match event {
        KeyEvent::Up => gpui::PlatformInput::KeyUp(gpui::KeyUpEvent { keystroke }),
        KeyEvent::Down | KeyEvent::Repeat => gpui::PlatformInput::KeyDown(gpui::KeyDownEvent {
            keystroke,
            is_held: matches!(event, KeyEvent::Repeat),
            prefer_character_input: false,
        }),
    };
    app.app.update(|cx| {
        cx.update_window(app.window.into(), |_, window, cx| {
            window.dispatch_event(input, cx)
        })
        .unwrap()
    });
}

#[test]
fn a_trial_dialog_takes_the_keyboard_and_gives_it_back_unless_a_device_request_covers_it() {
    let app = Harness::start();
    app.open(Route::Templates);
    app.key_press("tab");
    let focused = || app.tree().focused().label().to_owned();
    let behind = focused();
    let hold = |key: &'static str| {
        key_event(&app, key, KeyEvent::Repeat);
        app.settle();
    };
    let press = |key: &'static str| {
        app.key_press(key);
        focused()
    };

    show_trial_dialog(&app, "sam", 5);
    assert_eq!(focused(), "Your Pro trial just started");
    hold("enter");
    assert_eq!(press("enter"), "Your Pro trial just started");
    assert_eq!(press("tab"), "Got it");
    assert_eq!(press("enter"), "Your Pro trial ends in 5 days");
    hold("escape");
    assert_eq!(focused(), "Your Pro trial ends in 5 days");
    assert_eq!(press("tab"), "Not now");
    assert_eq!(press("tab"), "Add payment method");
    assert_eq!(press("tab"), "Not now");
    assert_eq!(press("shift-tab"), "Add payment method");
    assert_eq!(press("escape"), behind);
    assert!(app.tree().root().items(Role::Dialog).is_empty());
    assert_eq!(current_route(&app), Route::Templates);

    resize(&app, 500., 150.);
    show_trial_dialog(&app, "lee", -1);
    assert_eq!(press("tab"), "Maybe later");
    let bounds = app.tree().focused().raw().bounds().unwrap();
    assert!(bounds.y0 >= 0. && bounds.y1 <= 150., "{bounds:?}");
    assert_eq!(press("escape"), behind);
    resize(&app, 910., 600.);

    show_trial_dialog(&app, "kim", 14);
    assert_eq!(press("tab"), "Got it");
    show_device_approval(&app, "synthetic");
    let covered = app.tree().find(Role::Button, "Got it").id;
    app.press(covered);
    for key in ["tab", "shift-tab", "enter", "space", "escape"] {
        assert_eq!(press(key), "Got it", "{key}");
    }
}

#[test]
fn a_key_held_while_a_device_request_or_trial_dialog_closes_presses_nothing() {
    use KeyEvent::{Down, Repeat, Up};

    let app = Harness::start();
    app.open(Route::Templates);
    app.key_press("tab");
    let focused = || app.tree().focused().label().to_owned();
    let behind = focused();
    let send = |key: &'static str, events: &[KeyEvent]| {
        for event in events {
            key_event(&app, key, *event);
        }
    };
    let got_it = || {
        let tree = app.tree();
        let bounds = tree.find(Role::Button, "Got it").raw().bounds().unwrap();
        let center = |a: f64, b: f64| gpui::px(((a + b) / 2.) as f32);
        gpui::point(center(bounds.x0, bounds.x1), center(bounds.y0, bounds.y1))
    };

    for (user, key) in [("lea", "enter"), ("max", "space")] {
        show_trial_dialog(&app, user, 5);
        let request_button = got_it();
        app.key_press("escape");
        app.key_press("tab");
        app.key_press("tab");
        assert_eq!(focused(), "Add payment method");
        app.settle();
        send(key, &[Down]);
        show_device_approval(&app, user);
        app.click(request_button);
        send(key, &[Up]);
        app.settle();
        assert_eq!(focused(), "Add payment method", "{user}");
        app.key_press("tab");
        assert_eq!(focused(), "Not now", "{user}");
        app.key_press(key);
        assert_eq!(focused(), behind, "{user}");
    }

    for (user, key, during, after) in [
        ("ann", "enter", &[][..], &[Up][..]),
        ("bea", "space", &[], &[Up]),
        ("cam", "enter", &[Repeat], &[Repeat, Up]),
        ("dee", "enter", &[], &[Up, Down, Up, Down, Up]),
        ("eli", "enter", &[Up, Down], &[Up, Down, Up]),
        ("flo", "enter", &[Down], &[Down, Up]),
    ] {
        show_trial_dialog(&app, user, 14);
        let request_button = got_it();
        app.key_press("tab");
        assert_eq!(focused(), "Got it");
        app.settle();
        send(key, &[Down]);
        show_device_approval(&app, user);
        send(key, during);
        app.click(request_button);
        send(key, after);
        app.settle();
        assert_eq!(focused(), "Got it", "{user}");
        app.key_press("tab");
        assert_eq!(focused(), "Got it", "{user}");
        app.key_press(key);
        assert_eq!(focused(), behind, "{user}");
        assert_eq!(current_route(&app), Route::Templates, "{user}");
    }

    show_trial_dialog(&app, "kai", 14);
    let request_button = got_it();
    app.key_press("tab");
    send("enter", &[Down]);
    send("space", &[Down]);
    show_device_approval(&app, "kai");
    app.click(request_button);
    send("enter", &[Up]);
    send("space", &[Up]);
    app.settle();
    assert_eq!(focused(), "Got it");
    app.key_press("escape");
    assert_eq!(focused(), behind);

    for (user, key, events) in [
        ("gil", "enter", &[Down, Up, Down, Up, Down, Up][..]),
        ("hal", "escape", &[Down, Repeat, Repeat, Up]),
        ("ivy", "escape", &[Down, Down, Up, Down, Up]),
    ] {
        show_trial_dialog(&app, user, 14);
        app.key_press("tab");
        send(key, events);
        app.settle();
        assert_eq!(focused(), behind, "{user}");
        assert_eq!(current_route(&app), Route::Templates, "{user}");
    }
    app.key_press("enter");
    assert_eq!(current_route(&app), Route::Home);

    send("escape", &[Down]);
    show_trial_dialog(&app, "jan", 5);
    send("escape", &[Down, Up]);
    app.settle();
    assert_eq!(focused(), "Your Pro trial just started");
    send("escape", &[Down, Down, Up, Down, Up]);
    app.settle();
    assert_eq!(focused(), "Your Pro trial ends in 5 days");
    app.key_press("escape");
    assert!(app.tree().root().items(Role::Dialog).is_empty());
}

#[test]
fn quick_presses_after_a_trial_dialog_closes_reach_the_page() {
    use KeyEvent::{Down, Up};

    let app = Harness::start();
    app.open(Route::Folders);
    for _ in 0..3 {
        app.key_press("tab");
    }
    let focused = || app.tree().focused().label().to_owned();
    let search = "Search folders...";
    assert_eq!(focused(), search);
    let tap = |key: &'static str| {
        app.platform
            .dispatcher
            .advance_clock(std::time::Duration::from_millis(60));
        app.app.update(|cx| {
            gpui::AppContext::update_window(cx, app.window.into(), |_, window, cx| {
                window.dispatch_keystroke(gpui::Keystroke::parse(key).unwrap(), cx);
            })
            .unwrap()
        });
        app.tree();
        key_event(&app, key, Up);
        app.tree();
    };

    show_trial_dialog(&app, "ned", 14);
    app.key_press("tab");
    tap("space");
    assert_eq!(focused(), search);
    for _ in 0..3 {
        tap("space");
    }
    assert_eq!(app.tree().focused().value(), Some("   "));

    show_trial_dialog(&app, "oda", 5);
    tap("escape");
    assert_eq!(focused(), "Your Pro trial ends in 5 days");
    tap("escape");
    assert_eq!(focused(), search);

    show_trial_dialog(&app, "rae", 5);
    app.settle();
    key_event(&app, "escape", Down);
    for _ in 0..3 {
        app.settle();
    }
    tap("escape");
    assert_eq!(focused(), search);

    app.open(Route::Templates);
    app.key_press("tab");
    assert_eq!(focused(), "Go home");
    show_trial_dialog(&app, "quin", 14);
    app.key_press("tab");
    tap("enter");
    assert_eq!(focused(), "Go home");
    tap("enter");
    assert_ne!(current_route(&app), Route::Templates);
}

#[test]
fn onboarding_reports_its_errors_and_the_actions_it_is_ignoring() {
    use desktop_gpui::{
        i18n,
        product::onboarding::{OnDevice, OnboardingPreview, Permission, State, Step, TrialPhase},
    };

    let signed_in = State {
        signed_in: true,
        ..State::default()
    };
    let setup = "Couldn't set up on-device AI. Please try again.";
    let switch = "Couldn't switch accounts. Please try again.";
    let google = "Connect Google Calendar";
    let outlook = "Connect Outlook";
    let import = "Sign in to connect";
    let choose = Some(TrialPhase::Choose { email: None });
    type Labels = Vec<&'static str>;
    let cases: Vec<(Step, State, Labels, Labels, Labels)> = vec![
        (
            Step::Login,
            State {
                on_device: Some(OnDevice::Failed),
                switch_failed: true,
                ..State::default()
            },
            vec![setup, switch],
            vec![],
            vec!["Get started", "Use on-device AI"],
        ),
        (
            Step::Login,
            State {
                trial: choose.clone(),
                switch_failed: true,
                ..signed_in.clone()
            },
            vec![switch],
            vec![],
            vec!["Use work email"],
        ),
        (
            Step::Login,
            State {
                trial: Some(TrialPhase::Failed),
                ..signed_in.clone()
            },
            vec!["Could not start trial"],
            vec![],
            vec![],
        ),
        (
            Step::Login,
            State {
                trial: Some(TrialPhase::Starting),
                ..signed_in.clone()
            },
            vec![],
            vec![],
            vec![],
        ),
        (
            Step::Login,
            State {
                signing_in: true,
                ..State::default()
            },
            vec![],
            vec!["Get started"],
            vec![],
        ),
        (
            Step::Calendar,
            State {
                calendar_opening: Some("google"),
                ..signed_in.clone()
            },
            vec![],
            vec![google, outlook],
            vec![],
        ),
        (
            Step::Calendar,
            State {
                signing_in: true,
                ..State::default()
            },
            vec![],
            vec![],
            vec![google, outlook],
        ),
        (
            Step::Calendar,
            State {
                troubleshooting: true,
                pending: Some(Permission::Calendar),
                ..signed_in.clone()
            },
            vec![],
            vec!["Request"],
            vec!["Open", "Back"],
        ),
        (
            Step::Imports,
            State {
                signing_in: true,
                importing: true,
                ..State::default()
            },
            vec![],
            vec![import, "Use files"],
            vec!["More import options", "Skip for now"],
        ),
        (
            Step::Imports,
            State::default(),
            vec![],
            vec![],
            vec![import, "Use files"],
        ),
        (
            Step::Final,
            State {
                finish_failed: true,
                ..State::default()
            },
            vec!["Couldn't open Anarlog. Please try again."],
            vec![],
            vec!["Open Anarlog"],
        ),
        (
            Step::Final,
            State {
                finishing: true,
                ..State::default()
            },
            vec![],
            vec!["Open Anarlog"],
            vec![],
        ),
    ];

    let locale = "ko";
    let app = Harness::start();
    pin_language(&app, locale);
    for (step, state, errors, ignored, available) in &cases {
        app.app.update(|cx| {
            cx.set_global(OnboardingPreview {
                step: Some(*step),
                state: state.clone(),
            })
        });
        app.open(Route::Onboarding);
        let press = |label: &'static str| {
            if let Some(button) = app
                .tree()
                .try_find(Role::Button, i18n::t_static(locale, label))
            {
                app.press(button.id);
                app.settle();
            }
        };
        if state.troubleshooting {
            press("Having trouble?");
        }
        if *step == Step::Imports {
            press("More import options");
        }
        let tree = app.tree();
        let alerts = tree.root().items(Role::Alert);
        assert_eq!(
            alerts.iter().map(|alert| alert.label()).collect::<Vec<_>>(),
            errors
                .iter()
                .map(|error| i18n::t_static(locale, error))
                .collect::<Vec<_>>(),
            "{step:?}"
        );
        for alert in alerts {
            assert_eq!(alert.raw().live(), Some(gpui::accesskit::Live::Assertive));
            assert_eq!(alert.effective_language(), Some(locale));
        }
        for (labels, disabled) in [(ignored, true), (available, false)] {
            for label in labels {
                let button = tree.find(Role::Button, i18n::t_static(locale, label));
                assert_eq!(button.disabled(), disabled, "{step:?} {label}");
                assert_eq!(button.effective_language(), Some(locale), "{label}");
            }
        }
    }
}

#[test]
fn calendar_names_its_navigation_days_and_events() {
    let app = Harness::start();
    app.open(Route::Calendar);
    let tree = app.tree();
    for name in ["Previous", "Today", "Next"] {
        tree.find(Role::Button, name);
    }
    assert!(!tree.root().items(Role::Heading).is_empty());
    let days = tree
        .root()
        .items(Role::Group)
        .into_iter()
        .filter(|group| group.label().contains(", "))
        .collect::<Vec<_>>();
    assert!(days.len() >= 28, "{}", tree.outline());
    assert!(days.iter().any(|day| day.label().starts_with("Today, ")));
    let event = days
        .iter()
        .flat_map(|day| day.items(Role::Button))
        .next()
        .expect("a seeded event");
    let label = event.label().to_owned();
    app.press(event.id);
    let tree = app.tree();
    let chip = tree.find(Role::Button, &label);
    assert_eq!(chip.expanded(), Some(true));
    assert!(
        !tree.root().items(Role::Dialog).is_empty(),
        "{}",
        tree.outline()
    );
}

#[test]
fn contacts_list_people_and_open_a_named_profile() {
    let app = Harness::start();
    app.open(Route::Contacts);
    let tree = app.tree();
    tree.find(Role::TextInput, "Search contacts");
    for name in ["Go home", "Add contact"] {
        tree.find(Role::Button, name);
    }
    let rows = tree
        .root()
        .items(Role::Button)
        .into_iter()
        .filter(|row| row.selected().is_some())
        .collect::<Vec<_>>();
    assert!(!rows.is_empty(), "{}", tree.outline());
    let pin_actions: Vec<_> = tree
        .root()
        .items(Role::Button)
        .into_iter()
        .filter(|button| button.label() == "Pin contact")
        .collect();
    assert!(!pin_actions.is_empty(), "{}", tree.outline());
    let unpin_before = tree
        .root()
        .items(Role::Button)
        .into_iter()
        .filter(|button| button.label() == "Unpin contact")
        .count();
    app.press(pin_actions[0].id);
    let after_pin = app.tree();
    let unpin_after = after_pin
        .root()
        .items(Role::Button)
        .into_iter()
        .filter(|button| button.label() == "Unpin contact")
        .count();
    assert_eq!(unpin_after, unpin_before + 1, "{}", after_pin.outline());

    let first = rows[0].id;
    app.press(first);
    let tree = app.tree();
    let selected = tree
        .root()
        .items(Role::Button)
        .into_iter()
        .filter(|row| row.selected() == Some(true))
        .count();
    assert_eq!(selected, 1, "{}", tree.outline());
    assert_named(&tree, "contact");
}

#[test]
fn escape_closes_a_right_click_menu_before_leaving_contacts_or_automations() {
    let app = Harness::start();
    let open_menus = || app.tree().root().items(Role::Menu).len();
    let search = || {
        let tree = app.tree();
        let input = tree.root().items(Role::TextInput)[0];
        (input.id, input.value().map(str::to_owned))
    };
    for (route, row, action) in [
        (Route::Contacts, "Fabrikam Studio", "Delete Organization"),
        (Route::Automations, "Post standup recaps, Enabled", "Delete"),
    ] {
        app.open(route.clone());
        let right_click = || {
            let bounds = app.tree().find(Role::Button, row).raw().bounds().unwrap();
            app.right_click(center(bounds));
            app.tree().find(Role::MenuItem, action);
        };

        right_click();
        app.key_press("escape");
        assert_eq!(open_menus(), 0, "{row}");
        assert_eq!(current_route(&app), route);
        app.key_press("escape");
        assert_ne!(current_route(&app), route);
        app.open(route.clone());

        app.focus(search().0);
        app.keys(&["s", "t"]);
        let typed = search();
        assert_eq!(typed.1.as_deref(), Some("st"));
        right_click();
        app.key_press("escape");
        assert_eq!(open_menus(), 0, "{row}");
        assert_eq!(current_route(&app), route);
        assert_eq!(search(), typed, "the menu's Escape leaves the search alone");
        assert_eq!(app.tree().focused().id, typed.0);

        right_click();
        assert_eq!(app.tree().focused().role(), Role::Menu, "{row}");
        app.key_press("enter");
        app.key_press("tab");
        assert_eq!(open_menus(), 0, "{row}");
        assert_eq!(app.tree().focused().id, typed.0);

        right_click();
        app.open(Route::Home);
        app.open(route.clone());
        assert_eq!(open_menus(), 0, "a menu does not outlive its page");
        app.tree().find(Role::Button, row);
    }
}

#[test]
fn right_click_menus_in_contacts_and_automations_are_chosen_from_the_keyboard() {
    let app = Harness::start();
    let press = |keys: &[&'static str]| {
        for key in keys {
            app.key_press(key);
        }
        let tree = app.tree();
        (tree.focused().role(), tree.focused().label().to_owned())
    };
    for (route, row, other, first, then, delete) in [
        (
            Route::Contacts,
            "Fabrikam Studio",
            "Contoso",
            "Pin Organization",
            "Unpin Organization",
            "Delete Organization",
        ),
        (
            Route::Automations,
            "Post standup recaps, Enabled",
            "Export every meeting as Markdown",
            "Edit",
            "Edit",
            "Delete",
        ),
    ] {
        app.open(route.clone());
        let mut seen = std::collections::HashSet::new();
        let mut right_click = |row| {
            let bounds = app.tree().find(Role::Button, row).raw().bounds().unwrap();
            app.right_click(center(bounds));
            assert_eq!(app.tree().focused().role(), Role::Menu, "{row}");
            assert!(
                seen.insert(app.tree().focus),
                "{row} reopens under an old ID"
            );
        };
        let item = |name: &str| (Role::MenuItem, name.to_owned());
        app.focus(app.tree().root().items(Role::TextInput)[0].id);
        let searching = press(&[]);

        right_click(row);
        assert_eq!(press(&["enter"]).0, Role::Menu, "nothing is preselected");
        assert_eq!(press(&["down"]), item(first));
        assert_eq!(press(&["up"]), item(delete));
        assert_eq!(press(&["down"]), item(first));
        right_click(other);
        assert_eq!(press(&["escape"]), searching);
        app.tree().find(Role::Button, other);

        right_click(row);
        assert_eq!(press(&["down", "enter"]), searching);
        assert_eq!(current_route(&app), route);
        app.tree().find(Role::Button, row);

        right_click(row);
        assert_eq!(press(&["down"]), item(then));
        assert_eq!(press(&["up", "enter"]), searching);
        app.until("the deleted row to leave", |tree| {
            tree.try_find(Role::Button, row).is_none().then_some(())
        });
        app.tree().find(Role::Button, other);
    }
}

#[test]
fn holding_escape_closes_only_the_menu_in_contacts_and_automations() {
    let app = Harness::start();
    resize(&app, 910., 1000.);
    for (route, row, button, right_click_from_search) in [
        (Route::Contacts, "Maya Chen", "Contact options", false),
        (Route::Automations, "Post standup recaps", "More", true),
    ] {
        for (searching, held) in [(true, true), (false, false)] {
            let right_click = searching == right_click_from_search;
            app.open(Route::Home);
            app.open(route.clone());
            let at = |name: &str| {
                let tree = app.tree();
                let button = tree
                    .root()
                    .items(Role::Button)
                    .into_iter()
                    .find(|node| node.label().starts_with(name))
                    .unwrap();
                center(button.raw().bounds().unwrap())
            };
            let before = app.tree().focus;
            app.click(at(row));
            if searching {
                app.focus(app.tree().root().items(Role::TextInput)[0].id);
                app.keys(&["a"]);
            } else {
                assert_eq!(app.tree().focus, before);
            }
            let focused = || {
                let tree = app.tree();
                (tree.focus, tree.focused().value().map(str::to_owned))
            };
            let start = focused();

            if right_click {
                app.right_click(at(row));
            } else {
                app.click(at(button));
            }
            assert_ne!(focused(), start);
            app.key_down("escape", &[false, held, held, held]);
            assert!(app.tree().root().items(Role::Menu).is_empty());
            assert_eq!(current_route(&app), route);
            app.key_up("escape");
            assert_eq!(focused(), start, "{row} {right_click} {searching}");

            if searching {
                app.key_press("escape");
                assert_eq!(focused(), (start.0, Some(String::new())));
            } else {
                for _ in 0..2 {
                    assert_eq!(current_route(&app), route);
                    app.key_press("escape");
                }
                assert_ne!(current_route(&app), route);
            }
        }

        app.open(route.clone());
        let bounds = app.tree().find(Role::Button, button).raw().bounds();
        app.focus(app.tree().root().items(Role::TextInput)[0].id);
        app.keys(&["a"]);
        app.click(center(bounds.unwrap()));
        app.key_down("escape", &[false]);
        app.open(Route::Home);
        app.key_up("escape");
        app.open(route);
        app.focus(app.tree().root().items(Role::TextInput)[0].id);
        assert_eq!(app.tree().focused().value(), Some("a"), "{button}");
        app.key_press("escape");
        assert_eq!(app.tree().focused().value(), Some(""), "{button}");
    }

    app.open(Route::Contacts);
    let click = |name: &str| {
        let bounds = app.tree().find(Role::Button, name).raw().bounds();
        app.click(center(bounds.unwrap()));
    };
    app.click(
        app.tree()
            .root()
            .items(Role::Button)
            .into_iter()
            .find(|node| node.label().starts_with("Maya Chen"))
            .map(|node| center(node.raw().bounds().unwrap()))
            .unwrap(),
    );
    click("Add email");
    click("Contact options");
    app.key_down("escape", &[false, true]);
    assert!(app.tree().root().items(Role::Menu).is_empty());
    assert_eq!(current_route(&app), Route::Contacts);
    app.key_up("escape");
    app.key_press("escape");
    assert_ne!(current_route(&app), Route::Contacts);
}

#[test]
fn keys_pressed_before_escape_is_released_still_work() {
    use desktop_gpui::chat::state::ChatEvent;

    let app = Harness::start();
    resize(&app, 1100., 1000.);
    for (route, row, place) in [
        (Route::Contacts, "Fabrikam Studio", "search"),
        (Route::Contacts, "Fabrikam Studio", "new contact"),
        (Route::Automations, "Post standup recaps", "search"),
        (Route::Automations, "Post standup recaps", "chat"),
    ] {
        app.open(Route::Home);
        app.open(route.clone());
        let button = |name: &str| {
            let tree = app.tree();
            let button = tree
                .root()
                .items(Role::Button)
                .into_iter()
                .find(|node| node.label().starts_with(name))
                .unwrap();
            center(button.raw().bounds().unwrap())
        };
        match place {
            "new contact" => app.click(button("Add contact")),
            "chat" => {
                app.chat(|chat, window, cx| chat.event(ChatEvent::OpenRightPanel, window, cx));
                app.focus(app.tree().root().items(Role::MultilineTextInput)[0].id);
            }
            _ => app.focus(app.tree().root().items(Role::TextInput)[0].id),
        }
        let field = app.tree().focus;

        app.right_click(button(row));
        assert_ne!(app.tree().focus, field);
        app.key_down("escape", &[false]);
        app.keys(&["a"]);
        if place != "chat" {
            app.key_down("escape", &[true]);
        }
        app.key_up("escape");
        app.keys(&["b"]);
        assert_eq!(current_route(&app), route);
        let tree = app.tree();
        assert_eq!(tree.focus, field, "{place}");
        assert_eq!(tree.focused().value(), Some("ab"), "{place}");
        app.keys(&["backspace", "backspace"]);
    }

    let tree = app.tree();
    let row = tree.find(Role::Button, "Post standup recaps, Enabled");
    let row = center(row.raw().bounds().unwrap());
    let tab = |menu: bool| {
        app.click(row);
        if menu {
            app.right_click(row);
            app.key_down("escape", &[false]);
        }
        app.key_press("tab");
        app.key_up("escape");
        app.tree().focused().label().to_owned()
    };
    let next = tab(false);
    assert!(!next.is_empty());
    assert_eq!(tab(true), next, "Tab moves on while Escape is down");
}

#[test]
fn leaving_a_page_right_after_escape_does_not_block_the_next_escape() {
    use desktop_gpui::chat::state::ChatEvent;

    let app = Harness::start();
    resize(&app, 1100., 1000.);
    for (route, row) in [
        (Route::Contacts, "Fabrikam Studio"),
        (Route::Automations, "Post standup recaps"),
    ] {
        app.open(route.clone());
        app.chat(|chat, window, cx| chat.event(ChatEvent::OpenRightPanel, window, cx));
        let tree = app.tree();
        let row = tree
            .root()
            .items(Role::Button)
            .into_iter()
            .find(|node| node.label().starts_with(row))
            .unwrap();
        let row = center(row.raw().bounds().unwrap());
        let chat = tree.root().items(Role::MultilineTextInput)[0];
        let (chat, composer) = (chat.id, center(chat.raw().bounds().unwrap()));
        let search = tree.root().items(Role::TextInput)[0].id;
        app.focus(search);
        app.keys(&["a"]);
        app.right_click(row);

        let button = gpui::MouseButton::Left;
        for event in [
            gpui::PlatformInput::KeyDown(gpui::KeyDownEvent {
                keystroke: gpui::Keystroke::parse("escape").unwrap(),
                is_held: false,
                prefer_character_input: false,
            }),
            gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                button,
                position: composer,
                click_count: 1,
                ..Default::default()
            }),
            gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
                button,
                position: composer,
                click_count: 1,
                ..Default::default()
            }),
        ] {
            app.app.update(|cx| {
                gpui::AnyWindowHandle::from(app.window)
                    .update(cx, |_, window, cx| window.dispatch_event(event, cx))
                    .unwrap()
            });
        }
        app.key_up("escape");
        assert_eq!(app.tree().focus, chat, "{route:?}");

        app.focus(search);
        assert_eq!(app.tree().focused().value(), Some("a"), "{route:?}");
        app.key_press("escape");
        assert_eq!(app.tree().focused().value(), Some(""), "{route:?}");
        assert_eq!(current_route(&app), route);
    }
}

#[test]
fn escape_closes_a_dropdown_before_leaving_contacts_or_automations() {
    let app = Harness::start();
    resize(&app, 910., 1100.);
    let contacts = (Route::Contacts, "Maya Chen");
    let automations = (Route::Automations, "Post standup recaps");
    for ((route, row), role, trigger) in [
        (contacts.clone(), Role::Button, "Contact options"),
        (contacts, Role::Button, "Sort options"),
        (automations.clone(), Role::Button, "More"),
        (automations.clone(), Role::ComboBox, "Trigger"),
        (automations, Role::Button, "Add step"),
    ] {
        app.open(route.clone());
        let click = |role, name: &str| {
            let tree = app.tree();
            let node = tree
                .root()
                .items(role)
                .into_iter()
                .find(|node| node.label().starts_with(name))
                .unwrap_or_else(|| panic!("{name}: {}", tree.outline()));
            app.click(center(node.raw().bounds().unwrap()));
        };
        let menus = || {
            let tree = app.tree();
            tree.root().items(Role::Menu).len() + tree.root().items(Role::ListBox).len()
        };
        let focused = || {
            let tree = app.tree();
            let focused = tree.focused();
            (focused.id, focused.value().map(str::to_owned))
        };
        click(Role::Button, row);
        let search = app.tree().root().items(Role::TextInput)[0].id;
        app.focus(search);
        app.keys(&["a"]);
        let searching = (search, Some("a".to_owned()));
        assert_eq!(focused(), searching);

        let mut seen = std::collections::HashSet::new();
        for close in ["escape", "tab"] {
            click(role, trigger);
            assert_eq!(menus(), 1, "{trigger}");
            assert_eq!(
                app.tree().focused().label(),
                trigger,
                "the open list takes focus"
            );
            assert!(
                seen.insert(app.tree().focus),
                "{trigger} reopens under an old ID"
            );
            app.key_press(close);
            assert_eq!(menus(), 0, "{close} on {trigger}");
            assert_eq!(current_route(&app), route);
            assert_eq!(focused(), searching, "{close} on {trigger}");
        }
        click(role, trigger);
        click(role, trigger);
        assert_eq!(menus(), 0, "{trigger}");
        assert_eq!(focused(), searching, "{trigger}");
        app.key_press("escape");
        assert_eq!(focused(), (search, Some(String::new())));
    }
}

#[test]
fn contacts_announces_each_load_failure_until_that_load_recovers() {
    use desktop_gpui::i18n;

    let app = Harness::start();
    app.app.update(|cx| i18n::set_locale("ko", cx));
    let sql = |statement: &'static str| {
        let reply = app
            .runtime
            .submit(move |services| async move {
                sqlx::raw_sql(statement)
                    .execute(services.db.pool())
                    .await
                    .map_err(|error| {
                        desktop_runtime::ServiceError::Failed(error.to_string().into())
                    })?;
                Ok(())
            })
            .unwrap();
        futures::executor::block_on(reply.receive()).unwrap();
    };
    let failures = |tree: &crate::tree::Tree| {
        ["Contacts", "Related Notes"].map(|source| {
            let label = format!(
                "{} · {}",
                i18n::t_for("ko", source),
                i18n::t_for("ko", "Something went wrong")
            );
            tree.try_find(Role::Alert, &label).map(|alert| {
                assert_eq!(alert.effective_language(), Some("ko"));
                assert_eq!(alert.raw().live(), Some(gpui::accesskit::Live::Assertive));
            })
        })
    };
    let shows = |contacts: bool, notes: bool| {
        app.until("the expected load failures", |tree| {
            (failures(tree).map(|failure| failure.is_some()) == [contacts, notes]).then_some(())
        })
    };

    sql("ALTER TABLE session_participants RENAME TO session_participants_gone;");
    app.open(Route::Human("h-maya".into()));
    shows(false, true);
    sql("ALTER TABLE session_participants_gone RENAME TO session_participants;");
    shows(false, false);

    sql("ALTER TABLE session_participants RENAME TO session_participants_gone;");
    sql(
        "ALTER TABLE humans RENAME COLUMN linkedin_username TO linkedin_gone;
         UPDATE humans SET memo = memo || ' ' WHERE id = 'h-taylor';",
    );
    app.open(Route::Human("h-taylor".into()));
    shows(true, true);
    app.open(Route::Organization("org-northwind".into()));
    assert_eq!(
        failures(&app.tree()).map(|failure| failure.is_some()),
        [true, false],
        "{}",
        app.tree().outline()
    );

    app.open(Route::Home);
    sql("ALTER TABLE humans RENAME COLUMN linkedin_gone TO linkedin_username;");
    app.open(Route::Human("h-maya".into()));
    shows(false, true);
}

#[test]
fn a_failed_library_watch_is_announced_without_database_text_and_recovers() {
    use desktop_gpui::i18n;

    let app = Harness::start();
    app.app.update(|cx| i18n::set_locale("ko", cx));
    app.open(Route::Home);
    let sql = |statement: &'static str| {
        let reply = app
            .runtime
            .submit(move |services| async move {
                sqlx::raw_sql(statement)
                    .execute(services.db.pool())
                    .await
                    .map_err(|error| {
                        desktop_runtime::ServiceError::Failed(error.to_string().into())
                    })?;
                Ok(())
            })
            .unwrap();
        futures::executor::block_on(reply.receive()).unwrap();
    };
    let notice = format!(
        "{} · {}",
        i18n::t_for("ko", "Library"),
        i18n::t_for("ko", "Something went wrong")
    );

    sql(
        "ALTER TABLE session_participants RENAME TO session_participants_gone;
         UPDATE sessions SET title = 'Renamed while failing' WHERE id = 's-standup';",
    );
    app.until("the library failure", |tree| {
        assert!(
            !tree.outline().contains("session_participants"),
            "{}",
            tree.outline()
        );
        tree.try_find(Role::Alert, &notice).map(|alert| {
            assert_eq!(alert.effective_language(), Some("ko"));
        })
    });

    sql(
        "ALTER TABLE session_participants_gone RENAME TO session_participants;
         UPDATE sessions SET title = 'Renamed after recovery' WHERE id = 's-standup';",
    );
    app.until("the recovered library", |tree| {
        (tree.outline().contains("Renamed after recovery")
            && tree.try_find(Role::Alert, &notice).is_none())
        .then_some(())
    });
}

#[test]
fn failed_note_details_list_and_calendar_loads_hide_database_text_and_recover() {
    use desktop_gpui::i18n;

    let app = Harness::start();
    app.app.update(|cx| i18n::set_locale("ko", cx));
    let sql = |statement: &'static str| {
        let reply = app
            .runtime
            .submit(move |services| async move {
                sqlx::raw_sql(statement)
                    .execute(services.db.pool())
                    .await
                    .map_err(|error| {
                        desktop_runtime::ServiceError::Failed(error.to_string().into())
                    })?;
                Ok(())
            })
            .unwrap();
        futures::executor::block_on(reply.receive()).unwrap();
    };
    let shown = |what: &str, role: Role, text: &str, count: usize| {
        app.until(what, |tree| {
            let outline = tree.outline();
            assert!(!outline.contains("no such"), "{outline}");
            let found: Vec<_> = tree
                .root()
                .items(role)
                .into_iter()
                .filter(|item| item.label() == text)
                .collect();
            (found.len() == count
                && found
                    .iter()
                    .all(|item| item.effective_language() == Some("ko")))
            .then_some(())
        })
    };
    let details = i18n::t_for(
        "ko",
        "Couldn't load the latest note details. Reopen this note to try again.",
    );
    let list = i18n::t_for(
        "ko",
        "Couldn't refresh the notes list. It may be out of date.",
    );
    let unopened = i18n::t_for(
        "ko",
        "Could not open the destination. The current tab is unchanged.",
    );
    let calendar = format!(
        "{} · {}",
        i18n::t_for("ko", "Calendar"),
        i18n::t_for("ko", "Something went wrong")
    );

    app.open(Route::Session(SessionId("s-hiring".into())));
    app.press(app.tree().find(Role::Button, "Hiring debrief").id);
    sql(
        "ALTER TABLE session_participants RENAME TO session_participants_gone;
         UPDATE sessions SET title = title;",
    );
    shown("both failed note views", Role::Status, &details, 2);

    app.open(Route::Session(SessionId("s-standup".into())));
    shown("the note that did not open", Role::Alert, &unopened, 1);

    sql("ALTER TABLE session_participants_gone RENAME TO session_participants;");
    app.open(Route::Home);
    app.open(Route::Session(SessionId("s-hiring".into())));
    shown("the recovered note", Role::Status, &details, 0);

    app.open(Route::Home);
    sql(
        "ALTER TABLE session_meeting_kinds RENAME COLUMN kind TO kind_gone;
         UPDATE sessions SET title = 'Renamed while failing' WHERE id = 's-hiring';",
    );
    shown("the failed list refresh", Role::Alert, &list, 1);
    sql(
        "ALTER TABLE session_meeting_kinds RENAME COLUMN kind_gone TO kind;
         UPDATE sessions SET title = 'Renamed after recovery' WHERE id = 's-hiring';",
    );
    app.until("the refreshed list", |tree| {
        tree.outline()
            .contains("Renamed after recovery")
            .then_some(())
    });

    sql("ALTER TABLE calendars RENAME TO calendars_gone; UPDATE sessions SET title = title;");
    shown("the failed calendar load", Role::Alert, &calendar, 1);
}

fn run_sql(app: &Harness, statement: &'static str) {
    let reply = app
        .runtime
        .submit(move |services| async move {
            sqlx::raw_sql(statement)
                .execute(services.db.pool())
                .await
                .map_err(|error| desktop_runtime::ServiceError::Failed(error.to_string().into()))?;
            Ok(())
        })
        .unwrap();
    futures::executor::block_on(reply.receive()).unwrap();
    app.settle();
}

fn expect_korean(app: &Harness, role: Role, msgid: &str, reason: Option<(&str, &str)>) {
    use desktop_gpui::i18n;

    let reason = reason.map(|(name, value)| (name, i18n::t_for("ko", value)));
    let args: Vec<(&str, &str)> = reason
        .iter()
        .map(|(name, value)| (*name, value.as_ref()))
        .collect();
    let (text, locale) = i18n::tf_resolved_for("ko", msgid, &args);
    assert_eq!(locale, "ko", "{msgid}");
    app.until(msgid, |tree| {
        let outline = tree.outline();
        assert!(!outline.contains("no such"), "{outline}");
        tree.root()
            .items(role)
            .iter()
            .any(|item| item.label() == text && item.effective_language() == Some("ko"))
            .then_some(())
    });
}

const TRY_AGAIN: Option<(&str, &str)> = Some(("error", "Something went wrong. Try again."));

#[test]
fn failed_title_summary_and_conflict_actions_hide_database_text_and_can_be_retried() {
    use desktop_gpui::i18n;

    let app = Harness::start();
    app.app.update(|cx| i18n::set_locale("ko", cx));
    let press = |name: &str| {
        app.press(
            app.tree()
                .find(Role::Button, i18n::t_for("ko", name).as_ref())
                .id,
        )
    };
    let title = || {
        app.tree().root().items(Role::TextInput)[0]
            .value()
            .unwrap()
            .to_owned()
    };
    let conflicted = "The note was changed or deleted, so the title wasn't saved. {restore} will replace what you typed with the saved title.";

    const FAIL: &str = "INSERT INTO failing VALUES (1);";
    const RECOVER: &str = "DELETE FROM failing;";
    run_sql(
        &app,
        "CREATE TABLE failing (id INTEGER);
         CREATE TRIGGER fail_title BEFORE UPDATE OF title ON sessions
         WHEN EXISTS (SELECT 1 FROM failing)
         BEGIN SELECT RAISE(ABORT, 'no such column'); END;
         CREATE TRIGGER fail_summary BEFORE UPDATE OF deleted_at ON session_documents
         WHEN EXISTS (SELECT 1 FROM failing)
         BEGIN SELECT RAISE(ABORT, 'no such column'); END;
         CREATE TRIGGER fail_conflict BEFORE UPDATE ON e2ee_field_conflicts
         WHEN EXISTS (SELECT 1 FROM failing)
         BEGIN SELECT RAISE(ABORT, 'no such column'); END;
         INSERT INTO session_documents (id, session_id, kind, title, body_format, body, sort_order)
         SELECT 'second', session_id, 'template_output', 'Second', body_format, body, 1
         FROM session_documents WHERE id = 's-critique-summary';",
    );

    app.open(Route::Session(SessionId("s-hiring".into())));
    run_sql(&app, FAIL);
    let field = app.tree().root().items(Role::TextInput)[0].id;
    app.focus(field);
    app.set_value(field, "Mine");
    app.keys(&["enter"]);
    expect_korean(&app, Role::Alert, "Title not saved: {error}", TRY_AGAIN);
    assert_eq!(title(), "Mine");

    run_sql(&app, RECOVER);
    run_sql(
        &app,
        "UPDATE sessions SET title = 'Theirs' WHERE id = 's-hiring';",
    );
    press("Retry");
    expect_korean(&app, Role::Alert, conflicted, Some(("restore", "Restore")));
    assert_eq!(title(), "Mine");

    run_sql(
        &app,
        "ALTER TABLE session_participants RENAME TO session_participants_gone;",
    );
    press("Restore");
    expect_korean(
        &app,
        Role::Alert,
        "Couldn't load the saved title. {restore} will replace what you typed with the saved title.",
        Some(("restore", "Restore")),
    );
    assert_eq!(title(), "Mine");
    run_sql(
        &app,
        "ALTER TABLE session_participants_gone RENAME TO session_participants;",
    );
    let release = hold_runtime(&app);
    press("Restore");
    let loading = app
        .tree()
        .find(Role::Alert, "Loading saved title…")
        .effective_language()
        .map(str::to_owned);
    assert_eq!(loading.as_deref(), Some("en"));
    release();
    app.until("the saved title", |_| (title() == "Theirs").then_some(()));

    run_sql(&app, FAIL);
    app.open(Route::Session(SessionId("s-critique".into())));
    let remove = || {
        let tree = app.tree();
        let tab = tree.find(Role::Tab, "Second");
        app.press(tab.id);
        app.right_click(center(tab.raw().bounds().unwrap()));
        app.press(
            app.tree()
                .find(Role::MenuItem, i18n::t_for("ko", "Remove").as_ref())
                .id,
        );
    };
    remove();
    expect_korean(
        &app,
        Role::Status,
        "Could not remove the summary: {error}",
        TRY_AGAIN,
    );
    run_sql(&app, RECOVER);
    remove();
    app.until("the removed summary", |tree| {
        tree.try_find(Role::Tab, "Second").is_none().then_some(())
    });

    run_sql(&app, FAIL);
    app.open(Route::Session(SessionId("s-offsite".into())));
    press("Dismiss");
    let conflict = "Could not resolve the conflict: {error}";
    expect_korean(&app, Role::Status, conflict, TRY_AGAIN);
    run_sql(&app, RECOVER);
    press("Dismiss");
    let resolved = i18n::t_for("ko", conflict).replace("{error}", "");
    app.until("the resolved conflict", |tree| {
        (!tree.outline().contains(resolved.trim())).then_some(())
    });
}

#[test]
fn a_note_window_announces_every_close_refused_until_the_title_saves() {
    use gpui::{
        AppContext as _,
        accesskit::{Action, ActionData, ActionRequest, NodeId, TreeId},
    };

    const REFUSED: &str = "Close paused; the title was not saved.";
    const UNSAVED: &str = "Close paused; draft retained: What you typed isn't saved yet. Copy it before you close Anarlog.";

    let app = Harness::start();
    app.app.update(|cx| {
        app.window
            .update(cx, |root, _, cx| {
                root.workspace().clone().update(cx, |_, cx| {
                    cx.emit(desktop_gpui::workspace::WorkspaceAction::OpenNoteWindow(
                        SessionId("s-sync".into()),
                    ))
                })
            })
            .unwrap()
    });
    app.settle();
    let main: gpui::AnyWindowHandle = app.window.into();
    let note = app
        .app
        .update(|cx| cx.windows().into_iter().find(|window| *window != main))
        .expect("the note window");
    let act = |target_node: NodeId, action: Action, data: Option<ActionData>| {
        let state = app.platform.window(note);
        (state.borrow().callbacks.as_ref().unwrap().action)(ActionRequest {
            action,
            target_tree: TreeId::ROOT,
            target_node,
            data,
        });
        app.platform.dispatcher.run_until_parked();
    };
    let close = || {
        let memo = app.window_tree(note).root().items(Role::MultilineTextInput)[0].id;
        act(memo, Action::Focus, None);
        app.app.update(|cx| {
            cx.update_window(note, |_, window, cx| {
                window.draw(cx).clear(cx);
                window.dispatch_keystroke(gpui::Keystroke::parse("escape").unwrap(), cx);
            })
            .unwrap()
        });
    };
    let refused = |warning: &str, earlier: Option<NodeId>| {
        for _ in 0..50 {
            futures::executor::block_on(app.runtime.flush().unwrap().receive()).unwrap();
            app.platform.dispatcher.run_until_parked();
            let tree = app.window_tree(note);
            let alerts = tree
                .root()
                .items(Role::Alert)
                .into_iter()
                .filter(|alert| alert.label() == warning)
                .map(|alert| alert.id)
                .collect::<Vec<_>>();
            if let [alert] = alerts[..]
                && Some(alert) != earlier
            {
                return alert;
            }
        }
        panic!(
            "the refused close was never announced:\n{}",
            app.window_tree(note).outline()
        );
    };

    run_sql(
        &app,
        "CREATE TRIGGER fail_title BEFORE UPDATE OF title ON sessions
         BEGIN SELECT RAISE(ABORT, 'no such column'); END;",
    );
    let title = app
        .window_tree(note)
        .find(Role::TextInput, "Session title")
        .id;
    act(
        title,
        Action::SetValue,
        Some(ActionData::Value("Mine".into())),
    );
    close();
    let first = refused(REFUSED, None);
    close();
    refused(REFUSED, Some(first));
    let tree = app.window_tree(note);
    let draft = tree.find(Role::TextInput, "Session title");
    assert_eq!(draft.value(), Some("Mine"));

    run_sql(&app, "DROP TRIGGER fail_title;");
    act(tree.find(Role::Button, "Retry").id, Action::Click, None);
    app.until("the saved title", |_| {
        (app.platform.window(note).borrow().title == "Mine").then_some(())
    });
    assert!(
        app.window_tree(note)
            .try_find(Role::Alert, REFUSED)
            .is_none()
    );

    run_sql(
        &app,
        "CREATE TRIGGER fail_text BEFORE UPDATE ON session_documents
         BEGIN SELECT RAISE(ABORT, 'no such column'); END;",
    );
    let memo = app.window_tree(note).root().items(Role::MultilineTextInput)[0].id;
    act(
        memo,
        Action::SetValue,
        Some(ActionData::Value("Kept".into())),
    );
    close();
    let first = refused(UNSAVED, None);
    close();
    refused(UNSAVED, Some(first));
    let tree = app.window_tree(note);
    assert!(!tree.outline().contains("no such column"));
    run_sql(&app, "DROP TRIGGER fail_text;");
    act(
        tree.find(Role::Button, "Unsaved · Retry save").id,
        Action::Click,
        None,
    );
    app.until("the saved text", |_| {
        app.window_tree(note)
            .try_find(Role::Alert, UNSAVED)
            .is_none()
            .then_some(())
    });

    act(
        title,
        Action::SetValue,
        Some(ActionData::Value("Ours".into())),
    );
    close();
    app.until("the note window to close", |_| {
        app.app
            .update(|cx| !cx.windows().contains(&note))
            .then_some(())
    });
}

#[test]
fn tab_returns_to_the_note_text_without_editing_it_in_each_window() {
    use gpui::{
        AppContext as _,
        accesskit::{Action, ActionRequest, NodeId, TreeId},
    };

    let app = Harness::start();
    run_sql(
        &app,
        r#"INSERT INTO session_documents (id, session_id, kind, body_format, body)
           VALUES ('s-sync', 's-sync', 'note', 'prosemirror_json',
             '{"type":"doc","content":[{"type":"bulletList","content":[
               {"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":"First"}]}]},
               {"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":"Second"}]}]}]}]}')
           ON CONFLICT (id) DO UPDATE SET body_format = excluded.body_format, body = excluded.body"#,
    );
    let main: gpui::AnyWindowHandle = app.window.into();
    app.app.update(|cx| {
        app.window
            .update(cx, |root, _, cx| {
                root.workspace().clone().update(cx, |workspace, cx| {
                    workspace.open_session(SessionId("s-sync".into()), cx);
                    cx.emit(desktop_gpui::workspace::WorkspaceAction::OpenNoteWindow(
                        SessionId("s-sync".into()),
                    ))
                })
            })
            .unwrap()
    });
    app.settle();
    let separate = app
        .app
        .update(|cx| cx.windows().into_iter().find(|window| *window != main))
        .expect("the note window");
    app.until("the list in both windows", |_| {
        [main, separate]
            .into_iter()
            .all(|window| {
                app.window_tree(window)
                    .root()
                    .items(Role::MultilineTextInput)
                    .first()
                    .is_some_and(|text| text.value().is_some_and(|text| text.contains("Second")))
            })
            .then_some(())
    });
    for window in [main, separate] {
        let act = |target_node: NodeId, action: Action| {
            let state = app.platform.window(window);
            (state.borrow().callbacks.as_ref().unwrap().action)(ActionRequest {
                action,
                target_tree: TreeId::ROOT,
                target_node,
                data: None,
            });
            app.platform.dispatcher.run_until_parked();
        };
        let keys = |keys: &[&str]| {
            for key in keys {
                app.app.update(|cx| {
                    cx.update_window(window, |_, window, cx| {
                        window.draw(cx).clear(cx);
                        let stroke =
                            gpui::Keystroke::parse_with_os(key, cx.platform_info().os).unwrap();
                        window.dispatch_keystroke(stroke, cx);
                        window.draw(cx).clear(cx);
                    })
                    .unwrap()
                });
                app.platform.dispatcher.run_until_parked();
            }
        };
        let copied = || {
            app.app
                .update(|cx| cx.write_to_clipboard(gpui::ClipboardItem::new_string("Old".into())));
            keys(&["secondary-a", "secondary-c"]);
            app.app
                .update(|cx| cx.read_from_clipboard().and_then(|item| item.text()))
                .unwrap()
        };
        let text = app
            .window_tree(window)
            .root()
            .items(Role::MultilineTextInput)[0]
            .id;
        act(text, Action::Focus);
        let whole = copied();
        assert_ne!(whole, "Old");
        let list = || {
            let tree = app.window_tree(window);
            tree.root().items(Role::MultilineTextInput)[0].outline()
        };
        let unedited = list();

        let more = app.window_tree(window).find(Role::Button, "More").id;
        act(more, Action::Click);
        keys(&["escape"]);
        assert_eq!(copied(), "Old", "nothing outside the text is copied");
        keys(&["tab"]);
        assert_eq!(app.window_tree(window).focused().id, text);
        keys(&["tab"]);
        assert_eq!(list(), unedited, "a held Tab does not indent the list");
        assert_eq!(copied(), whole);
    }
}

#[test]
fn tab_back_to_the_note_text_keeps_an_unfinished_composition() {
    let app = Harness::start();
    app.open(Route::Session(SessionId("s-sync".into())));
    let text = || {
        let tree = app.tree();
        let text = tree.root().items(Role::MultilineTextInput)[0];
        (text.id, text.value().unwrap_or_default().to_owned())
    };
    app.focus(text().0);
    app.keys(&["secondary-a", "right"]);
    let before = text().1;
    app.compose(Some("\u{d55c}"));
    app.press(app.tree().find(Role::Button, "More").id);
    app.keys(&["escape"]);
    app.key_press("tab");
    assert_eq!(app.tree().focused().id, text().0);
    app.compose(Some("\u{ae00}"));
    app.compose(None);
    assert_eq!(text().1, format!("{before}\u{d55c}\u{ae00}"));
}

#[test]
fn a_tab_released_outside_the_note_does_not_swallow_the_next_one() {
    let app = Harness::start();
    app.open(Route::Session(SessionId("s-sync".into())));
    let text = || {
        let tree = app.tree();
        let text = tree.root().items(Role::MultilineTextInput)[0];
        (text.id, text.outline())
    };
    app.focus(text().0);
    app.keys(&["secondary-a", "right"]);
    let unedited = text().1;
    app.press(app.tree().find(Role::Button, "More").id);
    app.keys(&["escape"]);
    app.key_down("tab", &[false, true]);
    app.keys(&["right"]);
    app.key_down("tab", &[true]);
    assert_eq!(app.tree().focused().id, text().0);
    assert_eq!(text().1, unedited);
    app.press(app.tree().find(Role::Button, "Ask anything").id);
    assert_ne!(app.tree().focused().id, text().0);
    app.key_up("tab");
    app.focus(text().0);
    app.key_press("tab");
    assert_ne!(text().1, unedited);
}

#[test]
fn the_note_text_is_beside_the_window_and_after_the_sidebar_in_the_tab_order() {
    let app = Harness::start();
    app.open(Route::Session(SessionId("s-sync".into())));
    app.keys(&["secondary-\\"]);
    app.tree().find(Role::Navigation, "Workspace");
    app.press(app.tree().find(Role::Button, "More").id);
    app.keys(&["escape"]);
    for stop in ["New folder", "Clients"] {
        app.key_press("tab");
        assert_eq!(app.tree().focused().label(), stop);
    }
    let on_text = || {
        let tree = app.tree();
        tree.focused().id == tree.root().items(Role::MultilineTextInput)[0].id
    };
    assert!((0..20).any(|_| {
        app.key_press("tab");
        on_text()
    }));
    app.press(app.tree().find(Role::Button, "More").id);
    app.keys(&["escape"]);
    app.key_press("shift-tab");
    assert!(on_text());
}

#[test]
fn tab_does_not_reach_the_transcript_behind_its_menu() {
    let app = Harness::start();
    app.open(Route::Session(SessionId("s-critique".into())));
    let tab = || {
        let tree = app.tree();
        let tab = tree
            .find(Role::TabList, "Session note views")
            .find(Role::Tab, "Transcript");
        (tab.id, center(tab.raw().bounds().unwrap()))
    };
    app.press(tab().0);
    app.until("the transcript", |tree| {
        tree.try_find(Role::List, "Transcript").map(|_| ())
    });
    app.press(tab().0);
    let window = app.tree().focused().id;
    assert_eq!(app.tree().focused().role(), Role::Window);
    app.right_click(tab().1);
    assert_eq!(app.tree().root().items(Role::Menu).len(), 1);
    app.key_press("tab");
    assert_eq!(app.tree().focused().id, window);
}

fn hold_database(app: &Harness) -> futures::channel::oneshot::Sender<()> {
    let (held, holding) = futures::channel::oneshot::channel();
    let (release, released) = futures::channel::oneshot::channel::<()>();
    app.runtime
        .submit(move |_| async move {
            held.send(()).unwrap();
            let _ = released.await;
            Ok(())
        })
        .unwrap();
    futures::executor::block_on(holding).unwrap();
    release
}

#[test]
fn tab_does_not_reach_a_note_being_left_while_its_title_saves() {
    use gpui::{
        AppContext as _,
        accesskit::{Action, ActionData, ActionRequest, NodeId, TreeId},
    };

    for (separate, leave) in [(true, "escape"), (false, "secondary-[")] {
        let app = Harness::start();
        app.open(Route::Session(SessionId("s-critique".into())));
        app.open(Route::Session(SessionId("s-sync".into())));
        let mut window: gpui::AnyWindowHandle = app.window.into();
        if separate {
            app.app.update(|cx| {
                app.window
                    .update(cx, |root, _, cx| {
                        root.workspace().clone().update(cx, |_, cx| {
                            cx.emit(desktop_gpui::workspace::WorkspaceAction::OpenNoteWindow(
                                SessionId("s-sync".into()),
                            ))
                        })
                    })
                    .unwrap()
            });
            app.settle();
            window = app
                .app
                .update(|cx| cx.windows().into_iter().find(|other| *other != window))
                .expect("the note window");
        }
        let shows = |value: &str| {
            let tree = app.window_tree(window);
            let texts = tree.root().items(Role::MultilineTextInput);
            let text = texts.first().and_then(|text| text.value());
            text.is_some_and(|text| text.contains(value))
        };
        let act = |target_node: NodeId, action: Action, data: Option<ActionData>| {
            let state = app.platform.window(window);
            (state.borrow().callbacks.as_ref().unwrap().action)(ActionRequest {
                action,
                target_tree: TreeId::ROOT,
                target_node,
                data,
            });
            app.platform.dispatcher.run_until_parked();
        };
        let key = |key: &str| {
            app.app.update(|cx| {
                cx.update_window(window, |_, window, cx| {
                    window.draw(cx).clear(cx);
                    let stroke =
                        gpui::Keystroke::parse_with_os(key, cx.platform_info().os).unwrap();
                    window.dispatch_keystroke(stroke, cx);
                })
                .unwrap()
            });
            app.platform.dispatcher.run_until_parked();
        };
        app.until("the note", |_| shows("Agenda").then_some(()));
        let release = hold_database(&app);
        let tree = app.window_tree(window);
        act(
            tree.root().items(Role::TextInput)[0].id,
            Action::SetValue,
            Some(ActionData::Value("Renamed".into())),
        );
        act(tree.find(Role::Button, "More").id, Action::Click, None);
        key("escape");
        key(leave);
        for tab in ["tab", "shift-tab"] {
            key(tab);
            assert_eq!(app.window_tree(window).focused().role(), Role::Window);
        }
        release.send(()).unwrap();
        app.until("the note left", |_| {
            let left = if separate {
                !app.app.update(|cx| cx.windows().contains(&window))
            } else {
                shows("Decision")
            };
            left.then_some(())
        });
    }
}

#[test]
fn tab_does_not_reach_the_previous_note_while_another_opens() {
    let app = Harness::start();
    app.open(Route::Session(SessionId("s-critique".into())));
    app.open(Route::Session(SessionId("s-sync".into())));
    let text = || {
        let tree = app.tree();
        let text = tree.root().items(Role::MultilineTextInput)[0];
        text.value().unwrap_or_default().to_owned()
    };
    let previous = text();
    app.press(app.tree().find(Role::Button, "More").id);
    app.keys(&["escape"]);
    let (held, holding) = futures::channel::oneshot::channel();
    let (release, released) = futures::channel::oneshot::channel::<()>();
    let reads = app
        .runtime
        .submit(move |services| async move {
            let pool = services.db.pool();
            let mut connections = Vec::new();
            for _ in 0..pool.options().get_max_connections() {
                connections.push(pool.acquire().await.map_err(|error| {
                    desktop_runtime::ServiceError::Failed(error.to_string().into())
                })?);
            }
            held.send(()).unwrap();
            released.await.unwrap();
            Ok(())
        })
        .unwrap();
    futures::executor::block_on(holding).unwrap();
    app.keys(&["secondary-["]);
    assert!(app.tree().try_find(Role::Button, "More").is_none());
    for key in ["tab", "shift-tab"] {
        app.key_press(key);
        app.keys(&["z"]);
        assert_eq!(app.tree().focused().role(), Role::Window);
        assert_eq!(text(), previous);
    }
    release.send(()).unwrap();
    futures::executor::block_on(reads.receive()).unwrap();
    app.until("the next note", |tree| {
        tree.root()
            .items(Role::MultilineTextInput)
            .first()
            .is_some_and(|text| text.value().is_some_and(|text| text.contains("Decision")))
            .then_some(())
    });
}

#[test]
fn retry_save_behind_an_open_chat_saves_the_note_and_nothing_else_there_takes_clicks() {
    use gpui::{
        AppContext as _, MouseButton, MouseDownEvent, MouseUpEvent, Pixels, PlatformInput, Point,
        accesskit::{Action, ActionData, ActionRequest, TreeId},
    };

    const RETRY: &str = "Unsaved · Retry save";
    const DRAFT: &str = "Chat draft";

    let app = Harness::start();
    app.open(Route::Session(SessionId("s-hiring".into())));
    app.app.update(|cx| {
        app.window
            .update(cx, |root, _, cx| {
                root.workspace().clone().update(cx, |_, cx| {
                    cx.emit(desktop_gpui::workspace::WorkspaceAction::OpenNoteWindow(
                        SessionId("s-sync".into()),
                    ))
                })
            })
            .unwrap()
    });
    app.settle();
    let main: gpui::AnyWindowHandle = app.window.into();
    let note = app
        .app
        .update(|cx| cx.windows().into_iter().find(|window| *window != main))
        .expect("the note window");

    for (window, clicks, text) in [
        (note, true, "Clicked in the note window"),
        (note, false, "Pressed in the note window"),
        (main, true, "Clicked in the main window"),
    ] {
        let tree = || app.window_tree(window);
        let act = |role: Role, label: &str, action: Action, value: Option<&str>| {
            let target_node = tree().find(role, label).id;
            let state = app.platform.window(window);
            (state.borrow().callbacks.as_ref().unwrap().action)(ActionRequest {
                action,
                target_tree: TreeId::ROOT,
                target_node,
                data: value.map(|value| ActionData::Value(value.into())),
            });
            app.settle();
        };
        let press = |down: Point<Pixels>, up: Point<Pixels>| {
            for event in [
                PlatformInput::MouseDown(MouseDownEvent {
                    button: MouseButton::Left,
                    position: down,
                    click_count: 1,
                    ..Default::default()
                }),
                PlatformInput::MouseUp(MouseUpEvent {
                    button: MouseButton::Left,
                    position: up,
                    click_count: 1,
                    ..Default::default()
                }),
            ] {
                app.app.update(|cx| {
                    cx.update_window(window, |_, window, cx| {
                        window.draw(cx).clear(cx);
                        window.dispatch_event(event, cx);
                    })
                    .unwrap()
                });
            }
            app.settle();
        };
        let stored = || {
            folder_rows(&app, "SELECT body FROM session_documents")
                .iter()
                .any(|row| row["body"].as_str().unwrap().contains(text))
        };
        run_sql(
            &app,
            "CREATE TRIGGER hold_new BEFORE INSERT ON session_documents
             BEGIN SELECT RAISE(ABORT, 'held'); END;
             CREATE TRIGGER hold_text BEFORE UPDATE ON session_documents
             BEGIN SELECT RAISE(ABORT, 'held'); END;",
        );
        let memo = tree().root().items(Role::MultilineTextInput)[0]
            .label()
            .to_owned();
        act(
            Role::MultilineTextInput,
            &memo,
            Action::SetValue,
            Some(text),
        );
        if tree().try_find(Role::Complementary, "Chat").is_none() {
            act(Role::Button, "Ask anything", Action::Click, None);
        }
        act(Role::MultilineTextInput, DRAFT, Action::Focus, None);
        app.app.update(|cx| {
            cx.update_window(window, |_, window, cx| {
                window.draw(cx).clear(cx);
                window.dispatch_keystroke(gpui::Keystroke::parse("q").unwrap(), cx);
            })
            .unwrap()
        });
        let question = || {
            tree()
                .find(Role::MultilineTextInput, DRAFT)
                .value()
                .unwrap()
                .to_owned()
        };
        let asked = question();
        assert!(asked.ends_with('q'), "{asked}");
        let retry = app.until("the unsaved text", |_| {
            tree()
                .try_find(Role::Button, RETRY)
                .map(|retry| center(retry.raw().bounds().unwrap()))
        });
        run_sql(&app, "DROP TRIGGER hold_new; DROP TRIGGER hold_text;");

        if clicks {
            press(retry, retry + gpui::point(gpui::px(0.), gpui::px(60.)));
            assert!(
                tree().try_find(Role::Button, RETRY).is_some(),
                "released off the button"
            );
            press(retry, retry);
        } else {
            act(Role::Button, RETRY, Action::Click, None);
        }
        app.until(text, |_| stored().then_some(()));
        app.until("the settled note", |_| {
            tree().try_find(Role::Button, RETRY).is_none().then_some(())
        });
        assert_eq!(question(), asked);

        assert_eq!(tree().focused().label(), DRAFT);
        press(retry, retry);
        assert_eq!(tree().focused().label(), DRAFT, "the button is gone");
    }
}

fn hold_runtime(app: &Harness) -> impl FnOnce() {
    let (release, held) = futures::channel::oneshot::channel::<()>();
    let hold = app
        .runtime
        .submit(move |_| async move {
            let _ = held.await;
            Ok(())
        })
        .unwrap();
    move || {
        release.send(()).unwrap();
        futures::executor::block_on(hold.receive()).unwrap();
    }
}

struct DeletedNote(Harness);

impl DeletedNote {
    const NOT_SAVED: &str = "This note is unavailable. What you typed isn't saved yet. Copy it before you close Anarlog.";

    fn start() -> Self {
        let app = Harness::start();
        app.open(Route::Session(SessionId("s-hiring".into())));
        Self(app)
    }

    fn delete(&self) {
        run_sql(
            &self.0,
            "UPDATE sessions SET deleted_at = '2026-12-28T00:00:00.000Z' WHERE id = 's-hiring';",
        );
    }

    fn stored(&self) -> (String, Option<String>) {
        let row = self
            .0
            .runtime
            .submit(|services| async move {
                sqlx::query_as("SELECT title, deleted_at FROM sessions WHERE id = 's-hiring'")
                    .fetch_one(services.db.pool())
                    .await
                    .map_err(|error| {
                        desktop_runtime::ServiceError::Failed(error.to_string().into())
                    })
            })
            .unwrap();
        futures::executor::block_on(row.receive()).unwrap()
    }

    fn stored_new(&self) -> Option<String> {
        let title = self
            .0
            .runtime
            .submit(|services| async move {
                sqlx::query_scalar("SELECT title FROM sessions WHERE id NOT LIKE 's-%'")
                    .fetch_optional(services.db.pool())
                    .await
                    .map_err(|error| {
                        desktop_runtime::ServiceError::Failed(error.to_string().into())
                    })
            })
            .unwrap();
        futures::executor::block_on(title.receive()).unwrap()
    }

    fn title(&self) -> String {
        let tree = self.0.tree();
        let title = tree.find(Role::TextInput, "Session title").value();
        title.unwrap().to_owned()
    }

    fn focus_title(&self) {
        let title = self.0.tree().find(Role::TextInput, "Session title").id;
        self.0.focus(title);
    }

    fn type_title(&self, text: &str) {
        self.focus_title();
        let title = self.0.tree().find(Role::TextInput, "Session title").id;
        self.0.set_value(title, text);
    }

    fn press(&self, name: &str) {
        self.0.press(self.0.tree().find(Role::Button, name).id);
    }

    fn quit(&self) {
        self.0.app.update(|cx| {
            self.0
                .window
                .update(cx, |root, _, cx| root.request_quit(cx))
                .unwrap()
        });
        self.0.settle();
    }

    fn refuse_title(&self, typed: &str) {
        self.type_title(typed);
        self.delete();
        self.quit();
        self.0.until("the unsaved title", |tree| {
            tree.try_find(Role::Button, "Restore").map(|_| ())
        });
        assert!(self.0.tree().try_find(Role::Button, "Don't save").is_none());
    }

    fn offered(&self, typed: &str) {
        self.0.until("the choice to not save the title", |tree| {
            tree.try_find(Role::Alert, Self::NOT_SAVED)?;
            tree.try_find(Role::Button, "Restore")?;
            tree.try_find(Role::Button, "Don't save").map(|_| ())
        });
        assert_eq!(self.title(), typed);
    }

    fn released(&self) {
        self.0.until("the last saved title", |tree| {
            tree.try_find(Role::Button, "Don't save")
                .is_none()
                .then_some(())
        });
    }

    fn quits(&self) {
        self.quit();
        for _ in 0..50 {
            if self.0.platform.quit.get() {
                break;
            }
            self.0.settle();
        }
        assert!(self.0.platform.quit.get(), "{}", self.0.tree().outline());
    }
}

#[test]
fn an_unsaved_title_of_a_note_deleted_elsewhere_can_be_dropped_so_the_app_quits() {
    let note = DeletedNote::start();
    let app = &note.0;

    note.refuse_title("Mine");
    note.press("Retry");
    note.press("Restore");
    note.offered("Mine");
    note.focus_title();
    app.keys(&["escape"]);
    note.offered("Mine");
    note.press("Retry");
    note.offered("Mine");
    note.quit();
    note.offered("Mine");

    for (action, sent) in [("Restore", "Mine"), ("Don't save", "Longer")] {
        let release = hold_runtime(app);
        note.press(action);
        note.type_title(&format!("{sent} typed meanwhile"));
        release();
        app.settle();
        note.offered(&format!("{sent} typed meanwhile"));
    }

    let release = hold_runtime(app);
    note.press("Don't save");
    note.focus_title();
    app.compose(Some("か"));
    let composing = note.title();
    release();
    app.settle();
    note.offered(&composing);
    app.compose(None);

    run_sql(app, "ALTER TABLE sessions RENAME TO unreadable_sessions;");
    note.press("Don't save");
    note.released();
    assert_eq!(note.title(), composing);
    run_sql(app, "ALTER TABLE unreadable_sessions RENAME TO sessions;");
    note.press("Restore");
    note.offered(&composing);

    note.press("Don't save");
    note.released();
    assert_ne!(note.title(), composing);
    assert_eq!(
        note.stored(),
        (note.title(), Some("2026-12-28T00:00:00.000Z".into()))
    );
    note.quits();
}

#[test]
fn not_saving_the_title_of_a_note_that_came_back_keeps_what_was_typed() {
    let note = DeletedNote::start();
    let app = &note.0;

    note.refuse_title("Mine");
    note.press("Restore");
    note.offered("Mine");
    run_sql(
        app,
        "UPDATE sessions SET deleted_at = NULL, title = 'Theirs' WHERE id = 's-hiring';",
    );
    note.press("Don't save");
    note.released();
    assert_eq!(note.title(), "Mine");
    note.press("Retry");
    app.until("the refused title", |tree| {
        tree.try_find(Role::Button, "Restore").map(|_| ())
    });
    assert_eq!(note.title(), "Mine");
    note.press("Restore");
    app.until("the stored title", |_| {
        (note.title() == "Theirs").then_some(())
    });
}

#[test]
fn repeating_restore_never_drops_the_title_and_tab_reaches_every_choice() {
    let note = DeletedNote::start();
    let app = &note.0;
    let bounds = |name: &str| app.tree().find(Role::Button, name).raw().bounds().unwrap();
    let focused = || app.tree().focused().label().to_owned();

    note.refuse_title("Mine");
    app.double_click(center(bounds("Restore")));
    note.offered("Mine");
    let (restore, drop) = (bounds("Restore"), bounds("Don't save"));
    assert!(drop.x0 > restore.x1, "{restore:?} {drop:?}");
    for _ in 0..3 {
        app.double_click(center(bounds("Restore")));
        note.offered("Mine");
    }

    note.press("Don't save");
    note.released();
    for key in ["enter", "space"] {
        note.refuse_title("Mine");
        note.focus_title();
        app.key_press("tab");
        assert_eq!(focused(), "Retry");
        app.key_press("tab");
        assert_eq!(focused(), "Restore");
        app.key_down(key, &[false, true, true]);
        app.key_up(key);
        note.offered("Mine");
        app.key_down(key, &[true, true]);
        app.key_up(key);
        app.key_press(key);
        note.offered("Mine");
        assert_eq!(focused(), "Restore");
        app.key_press("shift-tab");
        app.key_press(key);
        note.offered("Mine");
        assert_eq!(focused(), "Retry");
        app.key_press("shift-tab");
        assert_eq!(focused(), "Session title");
        for _ in 0..3 {
            app.key_press("tab");
        }
        assert_eq!(focused(), "Don't save");
        note.offered("Mine");
        app.key_press(key);
        note.released();
        assert_eq!(focused(), "Session title");
        assert_ne!(note.title(), "Mine");
    }
}

#[test]
fn restoring_a_title_never_saves_what_was_typed() {
    let note = DeletedNote::start();
    let app = &note.0;
    let saved = note.title();
    run_sql(
        app,
        "CREATE TABLE failing (id INTEGER);
         CREATE TRIGGER fail_title BEFORE UPDATE OF title ON sessions
         WHEN EXISTS (SELECT 1 FROM failing)
         BEGIN SELECT RAISE(ABORT, 'synthetic'); END;",
    );
    let refuse = || {
        run_sql(app, "INSERT INTO failing VALUES (1);");
        note.type_title("Mine");
        note.quit();
        app.until("the refused title", |tree| {
            tree.try_find(Role::Button, "Restore").map(|_| ())
        });
        note.focus_title();
        run_sql(app, "DELETE FROM failing;");
    };
    let restored = |stored: &str| {
        app.until("the saved title", |tree| {
            tree.try_find(Role::Button, "Restore")
                .is_none()
                .then_some(())
        });
        assert_eq!(
            (note.title(), note.stored().0),
            (stored.into(), stored.into())
        );
    };
    let leave = || app.focus(app.tree().root().items(Role::MultilineTextInput)[0].id);

    refuse();
    let position = center(
        app.tree()
            .find(Role::Button, "Restore")
            .raw()
            .bounds()
            .unwrap(),
    );
    app.pointer([gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
        button: gpui::MouseButton::Left,
        position,
        click_count: 1,
        ..Default::default()
    })]);
    assert_eq!(note.stored().0, saved);
    app.pointer([gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
        button: gpui::MouseButton::Left,
        position,
        click_count: 1,
        ..Default::default()
    })]);
    restored(&saved);

    for escape in [true, false] {
        refuse();
        let release = hold_runtime(app);
        if escape {
            app.keys(&["escape"]);
        } else {
            note.press("Restore");
        }
        leave();
        release();
        restored(&saved);
    }

    refuse();
    run_sql(app, "ALTER TABLE sessions RENAME TO unreadable_sessions;");
    let release = hold_runtime(app);
    note.press("Restore");
    leave();
    release();
    app.settle();
    run_sql(app, "ALTER TABLE unreadable_sessions RENAME TO sessions;");
    app.tree().find(Role::Button, "Restore");
    assert_eq!(
        (note.title(), note.stored().0),
        ("Mine".into(), saved.clone())
    );

    let release = hold_runtime(app);
    note.press("Restore");
    note.type_title("Newer");
    leave();
    release();
    restored("Newer");

    refuse();
    let release = hold_runtime(app);
    note.press("Restore");
    note.press("Retry");
    release();
    restored("Mine");

    run_sql(app, "INSERT INTO failing VALUES (1);");
    note.type_title("Dropped");
    note.quit();
    app.until("the refused title", |tree| {
        tree.try_find(Role::Button, "Restore").map(|_| ())
    });
    run_sql(app, "DELETE FROM failing;");
    let release = hold_runtime(app);
    note.press("Restore");
    note.quit();
    release();
    note.quits();
    assert_eq!(note.title(), "Mine");
}

#[test]
fn the_title_of_a_new_note_deleted_elsewhere_can_be_dropped() {
    for late in [false, true] {
        let note = DeletedNote::start();
        let app = &note.0;
        if late {
            run_sql(
                app,
                "CREATE TRIGGER fail_note BEFORE INSERT ON sessions
                 BEGIN SELECT RAISE(ABORT, 'synthetic'); END;",
            );
        }
        let release = hold_runtime(app);
        app.keys(&["secondary-n"]);
        if late {
            note.type_title("Mine");
        }
        release();
        app.settle();
        if late {
            note.quit();
            app.until("the refused title", |tree| {
                tree.try_find(Role::Button, "Restore").map(|_| ())
            });
            run_sql(app, "DROP TRIGGER fail_note;");
        }
        app.until("the stored note", |_| note.stored_new());
        run_sql(
            app,
            "UPDATE sessions SET deleted_at = '2026-12-28T00:00:00.000Z';",
        );
        note.type_title("Mine too");
        app.keys(&["enter"]);
        app.until("the refused title", |tree| {
            tree.try_find(Role::Button, "Restore").map(|_| ())
        });
        note.press("Restore");
        note.offered("Mine too");
        note.press("Don't save");
        note.released();
        assert_eq!(Some(note.title()), note.stored_new());
    }
}

#[test]
fn a_new_note_waiting_to_be_stored_does_not_offer_to_drop_its_title() {
    let note = DeletedNote::start();
    let app = &note.0;
    run_sql(
        app,
        "CREATE TRIGGER fail_note BEFORE INSERT ON sessions
         BEGIN SELECT RAISE(ABORT, 'synthetic'); END;",
    );
    let release = hold_runtime(app);
    app.keys(&["secondary-n"]);
    note.type_title("Mine");
    release();
    note.quit();
    for _ in 0..2 {
        app.until("the refused title", |tree| {
            tree.try_find(Role::Button, "Restore").map(|_| ())
        });
        note.press("Restore");
        app.until("the failed reload", |tree| {
            tree.try_find(Role::Alert, "This note is unavailable.")
                .map(|_| ())
        });
        assert!(app.tree().try_find(Role::Button, "Don't save").is_none());
        assert_eq!(note.title(), "Mine");
    }
}

#[test]
fn a_new_note_that_cannot_be_saved_says_what_was_typed_is_unsaved_and_why() {
    use desktop_gpui::i18n;

    let unsaved = i18n::t_for(
        "ko",
        "What you typed isn't saved yet. Copy it before you close Anarlog.",
    );
    let full = i18n::t_for(
        "ko",
        "Your disk is full. Free up some space, then try again.",
    );
    let denied = i18n::t_for(
        "ko",
        "Anarlog can't use its data folder. Check the folder's permissions, then try again.",
    );
    for (fail, reason) in [
        (
            "CREATE TRIGGER fail_note BEFORE INSERT ON sessions
             BEGIN SELECT RAISE(ABORT, 'no such column'); END;",
            unsaved.to_string(),
        ),
        (
            "CREATE TRIGGER fail_note BEFORE INSERT ON sessions
             BEGIN SELECT RAISE(ABORT, 'database or disk is full'); END;",
            format!("{full} {unsaved}"),
        ),
        (
            "CREATE TRIGGER fail_note BEFORE INSERT ON sessions
             BEGIN SELECT RAISE(ABORT, 'attempt to write a readonly database'); END;",
            format!("{denied} {unsaved}"),
        ),
    ] {
        let app = Harness::start();
        app.app.update(|cx| i18n::set_locale("ko", cx));
        run_sql(&app, fail);
        let release = hold_runtime(&app);
        app.keys(&["secondary-n", "h", "i"]);
        release();
        expect_korean(
            &app,
            Role::Alert,
            "Note not created: {error}",
            Some(("error", &reason)),
        );
    }
}

#[test]
fn save_warnings_beside_a_draft_are_read_without_repeating_alerts_or_database_text() {
    use desktop_gpui::i18n;
    use gpui::accesskit::{Live, NodeId};

    const FAIL: &str = "CREATE TRIGGER fail_note BEFORE INSERT ON sessions
         BEGIN SELECT RAISE(ABORT, 'no such column'); END;
         CREATE TRIGGER fail_text BEFORE UPDATE ON session_documents
         BEGIN SELECT RAISE(ABORT, 'no such column'); END;";
    const RECOVER: &str = "DROP TRIGGER fail_note; DROP TRIGGER fail_text;";
    let warning = |app: &Harness, text: &str, locale: &str, previous: Option<NodeId>| {
        app.until(text, |tree| {
            let outline = tree.outline();
            assert!(!outline.contains("no such"), "{outline}");
            tree.root()
                .items(Role::Status)
                .into_iter()
                .find(|item| item.label() == text && Some(item.id) != previous)
                .map(|item| {
                    assert_eq!(item.effective_language(), Some(locale));
                    (item.id, item.raw().live())
                })
        })
    };
    let retry = |app: &Harness| {
        app.press(app.tree().find(Role::Button, "Unsaved · Retry save").id);
    };
    let recovered = |app: &Harness, text: &str| {
        app.until("the saved draft", |tree| {
            (!tree.outline().contains(text)).then_some(())
        });
    };

    let unsaved = "What you typed isn't saved yet. Copy it before you close Anarlog.";
    for (locale, spoken) in [("ko", "ko"), ("ar", "en")] {
        let (unsaved, tag) = i18n::tf_resolved_for(locale, unsaved, &[]);
        assert_eq!(tag, spoken);
        let app = Harness::start();
        app.app.update(|cx| i18n::set_locale(locale, cx));
        run_sql(&app, FAIL);
        let release = hold_runtime(&app);
        app.keys(&["secondary-n", "h", "i"]);
        release();
        let first = warning(&app, &unsaved, spoken, None);
        assert_eq!(first.1, None, "the alert already says it");
        for _ in 0..3 {
            app.settle();
        }
        assert_eq!(warning(&app, &unsaved, spoken, None), first);
        let focus = app.tree().focus;
        retry(&app);
        let retried = warning(&app, &unsaved, spoken, Some(first.0));
        assert_eq!(retried.1, Some(Live::Polite));
        assert_eq!(app.tree().focus, focus);
        run_sql(&app, RECOVER);
        recovered(&app, &unsaved);
    }

    let app = Harness::start();
    app.app.update(|cx| i18n::set_locale("ko", cx));
    app.open(Route::Session(SessionId("s-hiring".into())));
    run_sql(&app, FAIL);
    app.focus(app.tree().root().items(Role::MultilineTextInput)[0].id);
    app.keys(&["h", "i"]);
    let (unsaved, tag) = i18n::tf_resolved_for("ko", unsaved, &[]);
    let first = warning(&app, &unsaved, tag, None);
    assert_eq!(first.1, Some(Live::Polite));
    retry(&app);
    let retried = warning(&app, &unsaved, tag, Some(first.0));
    assert_eq!(retried.1, Some(Live::Polite));
    run_sql(&app, RECOVER);
    retry(&app);
    recovered(&app, &unsaved);

    let app = Harness::start();
    app.open(Route::Session(SessionId("s-hiring".into())));
    run_sql(
        &app,
        "INSERT INTO session_documents (id, session_id, kind, body_format, body)
         VALUES ('elsewhere', 's-hiring', 'note', 'markdown', 'Written elsewhere');
         ALTER TABLE session_participants RENAME TO session_participants_gone;",
    );
    app.focus(app.tree().root().items(Role::MultilineTextInput)[0].id);
    app.keys(&["h", "i"]);
    let not_loaded = "Draft retained. Cannot load the conflicting revision.";
    let first = warning(&app, not_loaded, "en", None);
    assert_eq!(first.1, Some(Live::Polite));
    run_sql(
        &app,
        "ALTER TABLE session_participants_gone RENAME TO session_participants;",
    );
    retry(&app);
    app.until("the conflict choice", |tree| {
        tree.try_find(
            Role::Status,
            "This note was changed somewhere else while you were editing. Your edits are not saved yet.",
        )
        .map(|_| ())
    });
    recovered(&app, not_loaded);
}

#[test]
fn a_failed_save_keeps_its_warning_while_typing_until_the_draft_is_saved_or_in_conflict() {
    const UNSAVED: &str = "What you typed isn't saved yet. Copy it before you close Anarlog.";
    const CONFLICT: &str = "This note was changed somewhere else while you were editing. Your edits are not saved yet.";
    const HOLD: &str = "CREATE TRIGGER hold_text BEFORE UPDATE ON session_documents
         BEGIN SELECT RAISE(ABORT, 'held'); END;";
    let app = Harness::start();
    app.open(Route::Session(SessionId("s-critique".into())));
    app.focus(app.tree().root().items(Role::MultilineTextInput)[0].id);
    let shown = |text: &str| app.tree().try_find(Role::Status, text).map(|item| item.id);
    let retry = || app.press(app.tree().find(Role::Button, "Unsaved · Retry save").id);
    let mut seen = Vec::new();

    run_sql(&app, HOLD);
    app.keys(&["down", "h"]);
    announced_as_new(&app, UNSAVED, &mut seen);
    for key in ["i", "backspace", "enter", "secondary-z"] {
        app.keys(&[key]);
        assert_eq!(shown(UNSAVED), seen.last().copied(), "{key}");
    }
    app.app.update(|cx| {
        cx.write_to_clipboard(gpui::ClipboardItem::new_string("x".repeat(1024 * 1024 + 1)))
    });
    app.keys(&["secondary-v"]);
    app.until("the refused paste", |_| {
        shown(UNSAVED).is_none().then_some(())
    });
    app.keys(&["j"]);
    announced_as_new(&app, UNSAVED, &mut seen);

    run_sql(&app, "DROP TRIGGER hold_text;");
    app.keys(&["k"]);
    assert_eq!(shown(UNSAVED), seen.last().copied(), "still not saved");
    retry();
    app.until("the saved draft", |tree| {
        (!tree.outline().contains("nsaved")).then_some(())
    });
    app.keys(&["l"]);
    assert_eq!(shown(UNSAVED), None);

    run_sql(&app, HOLD);
    app.keys(&["m"]);
    announced_as_new(&app, UNSAVED, &mut seen);
    run_sql(
        &app,
        "DROP TRIGGER hold_text;
         UPDATE session_documents
         SET body = json_set(body, '$.content[0].content[0].text', 'Elsewhere'),
             updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', max(updated_at, strftime('%Y-%m-%dT%H:%M:%fZ', 'now')), '+0.001 seconds')
         WHERE id = 's-critique-summary';",
    );
    retry();
    app.until("the conflict", |_| shown(CONFLICT));
    app.keys(&["n"]);
    assert!(shown(CONFLICT).is_some());
    assert_eq!(shown(UNSAVED), None);
}

fn announced_as_new(app: &Harness, text: &str, seen: &mut Vec<gpui::accesskit::NodeId>) {
    let id = app.until("a notice with an ID not seen before", |tree| {
        let notices = tree.root().items(Role::Status);
        let notice = notices.into_iter().find(|item| item.label() == text)?;
        assert_eq!(notice.raw().live(), Some(gpui::accesskit::Live::Polite));
        (!seen.contains(&notice.id)).then_some(notice.id)
    });
    seen.push(id);
}

#[test]
fn text_nested_too_deeply_is_refused_aloud_each_time_and_fits_one_level_out() {
    let app = Harness::start();
    app.app
        .update(|cx| desktop_gpui::i18n::set_locale("ko", cx));
    app.keys(&["secondary-n"]);
    app.keys(&[">", "space"].repeat(62));
    let refusal = desktop_gpui::i18n::t_for(
        "ko",
        "Nothing changed because that would be nested too deeply. Use fewer levels, then try again.",
    );
    let mut seen = Vec::new();
    for _ in 0..2 {
        app.keys(&["a"]);
        announced_as_new(&app, &refusal, &mut seen);
        let tree = app.tree();
        let notice = tree.find(Role::Status, &refusal);
        assert_eq!(notice.effective_language(), Some("ko"));
    }

    app.keys(&["backspace", "h", "i"]);
    let tree = app.tree();
    assert!(tree.try_find(Role::Status, &refusal).is_none());
    let editor = &tree.root().items(Role::MultilineTextInput)[0];
    assert_eq!(editor.value().map(str::trim), Some("> hi"));
}

#[test]
fn each_save_conflict_in_a_note_is_announced_once() {
    const NOTICE: &str = "This note was changed somewhere else while you were editing. Your edits are not saved yet.";
    const ELSEWHERE: &str = "DROP TRIGGER IF EXISTS hold_text;
         UPDATE session_documents
         SET body = json_set(body, '$.content[0].content[0].text', 'Elsewhere ' || hex(randomblob(4))),
             updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', max(updated_at, strftime('%Y-%m-%dT%H:%M:%fZ', 'now')), '+0.001 seconds')
         WHERE id IN ('s-hiring', 's-pricing', 's-critique-summary');";
    let app = Harness::start();
    run_sql(
        &app,
        r#"INSERT INTO session_documents (id, session_id, kind, body_format, body)
           SELECT id, id, 'note', 'prosemirror_json',
             '{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Mine"}]}]}'
           FROM sessions WHERE id IN ('s-hiring', 's-pricing');"#,
    );
    let notices = || {
        app.tree()
            .root()
            .items(Role::Status)
            .into_iter()
            .filter(|item| item.label() == NOTICE)
            .map(|item| item.id)
            .collect::<Vec<_>>()
    };

    let open = |session: &str| app.open(Route::Session(SessionId(session.into())));
    let start_conflict = |session, seen: &mut Vec<_>| {
        open(session);
        app.focus(app.tree().root().items(Role::MultilineTextInput)[0].id);
        run_sql(
            &app,
            "CREATE TRIGGER hold_text BEFORE UPDATE ON session_documents
             BEGIN SELECT RAISE(ABORT, 'held'); END;",
        );
        app.keys(&["down", "h"]);
        let retry = app.until("the draft held back", |tree| {
            tree.try_find(Role::Button, "Unsaved · Retry save")
                .map(|retry| retry.id)
        });
        run_sql(&app, ELSEWHERE);
        app.press(retry);
        announced_as_new(&app, NOTICE, seen);
        [*seen.last().unwrap()]
    };

    let mut seen = Vec::new();
    for (session, action) in [
        ("s-hiring", "Keep this version"),
        ("s-hiring", "Use the other version"),
        ("s-hiring", "Keep this version"),
        ("s-critique", "Keep this version"),
        ("s-critique", "Keep this version"),
    ] {
        let shown = start_conflict(session, &mut seen);
        let focus = app.tree().focus;

        app.keys(&["down", "i"]);
        assert_eq!(notices(), shown, "typing");
        run_sql(&app, ELSEWHERE);
        assert_eq!(notices(), shown, "a newer version elsewhere");
        assert_eq!(app.tree().focus, focus);

        app.press(app.tree().find(Role::Button, action).id);
        app.until("the settled conflict", |_| {
            notices().is_empty().then_some(())
        });
    }

    let hiring = start_conflict("s-hiring", &mut seen);
    start_conflict("s-pricing", &mut seen);
    open("s-hiring");
    app.until("the same conflict after another note", |_| {
        (notices() == hiring).then_some(())
    });
}

#[test]
fn each_version_kept_from_another_device_is_announced_once() {
    const NOTICE: &str = "Also edited on another device";
    const KEPT: &str = "INSERT INTO e2ee_field_conflicts
           (id, table_name, row_id, field_name, edited_at_ms, value_json)
         SELECT 'kept-' || count(*), 'sessions', 's-hiring', 'title', -count(*), '\"Theirs\"'
         FROM e2ee_field_conflicts;";
    let app = Harness::start();
    app.open(Route::Session(SessionId("s-hiring".into())));
    let mut seen = Vec::new();
    for _ in 0..3 {
        run_sql(&app, KEPT);
        announced_as_new(&app, NOTICE, &mut seen);
        run_sql(&app, KEPT);
        assert_eq!(
            app.tree().find(Role::Status, NOTICE).id,
            *seen.last().unwrap(),
            "another version while the notice is up"
        );
        app.press(app.tree().find(Role::Button, "Dismiss").id);
        app.until("the dismissed notice", |tree| {
            tree.try_find(Role::Status, NOTICE).is_none().then_some(())
        });
    }
}

#[test]
fn a_quit_refused_by_a_transcript_or_template_keeps_the_draft_and_hides_the_storage_error() {
    use desktop_gpui::{
        application::toasts,
        i18n,
        product::account::{self, Account, Claims, User},
    };
    use gpui::accesskit::{Action, ActionData, ActionRequest, NodeId, TreeId};

    const TYPED: &str = "What you typed isn't saved yet. Copy it before you close Anarlog.";
    const NOT_TYPED: &str = "Something went wrong. Try again.";
    const CHANGED: &str = "The record changed or was removed. Reload before saving.";
    const DRAFT: &str = "Kept draft";

    let start = |locale: &str| {
        let app = Harness::start();
        app.app.update(|cx| {
            i18n::set_locale(locale, cx);
            account::set(
                Account {
                    user: Some(User {
                        id: "user-pro".into(),
                        email: None,
                        created_at: None,
                    }),
                    claims: Some(Claims {
                        entitlements: vec!["hyprnote_pro".into()],
                        ..Claims::default()
                    }),
                    ..Account::default()
                },
                cx,
            );
        });
        run_sql(
            &app,
            "UPDATE templates SET description = 'Kept draft' WHERE title = 'Weekly team sync';
             CREATE TRIGGER fail_transcript BEFORE UPDATE OF words_json ON transcripts
             BEGIN SELECT RAISE(ABORT, 'no such column'); END;
             CREATE TRIGGER fail_template BEFORE UPDATE ON templates
             BEGIN SELECT RAISE(ABORT, 'no such column'); END;",
        );
        app
    };
    let quit = |app: &Harness| {
        app.app.update(|cx| {
            app.window
                .update(cx, |root, _, cx| root.request_quit(cx))
                .unwrap()
        })
    };
    let refused_with = |app: &Harness, locale: &str, reason: &str, quit: &dyn Fn()| {
        let reason = i18n::t_for(locale, reason);
        let (paused, _) =
            i18n::tf_resolved_for(locale, "Quit paused: {error}", &[("error", &reason)]);
        app.app.update(|cx| toasts::dismiss(&paused, cx));
        app.until("the earlier notice to go", |tree| {
            tree.try_find(Role::Alert, &paused).is_none().then_some(())
        });
        quit();
        app.until(&paused, |tree| {
            tree.try_find(Role::Alert, &paused).map(|alert| {
                assert_eq!(alert.effective_language(), Some(locale));
            })
        });
        assert!(!app.platform.quit.get());
    };
    let refused = |app: &Harness, locale: &str, reason: &str| {
        refused_with(app, locale, reason, &|| quit(app));
    };
    let refused_by_a_full_queue = |app: &Harness, locale: &str, reason: &str| {
        refused_with(app, locale, reason, &|| {
            let (release, resume) = futures::channel::oneshot::channel::<()>();
            let (started, running) = futures::channel::oneshot::channel();
            let _blocker = app
                .runtime
                .submit(move |_| async move {
                    let _ = started.send(());
                    let _ = resume.await;
                    Ok(())
                })
                .unwrap();
            futures::executor::block_on(running).unwrap();
            let _held: Vec<_> =
                std::iter::from_fn(|| app.runtime.submit(|_| async { Ok(()) }).ok()).collect();
            quit(app);
            release.send(()).unwrap();
        });
    };
    let recovered = |app: &Harness| {
        run_sql(
            app,
            "DROP TRIGGER IF EXISTS fail_transcript; DROP TRIGGER fail_template;",
        );
        quit(app);
        let closed = std::future::poll_fn(|_| {
            if app.platform.quit.get() {
                std::task::Poll::Ready(())
            } else {
                std::task::Poll::Pending
            }
        });
        let tokio = tokio::runtime::Runtime::new().unwrap();
        let _entered = tokio.enter();
        app.app
            .update(|cx| cx.foreground_executor().clone())
            .block_test(tokio::time::timeout(
                std::time::Duration::from_secs(10),
                closed,
            ))
            .expect("the app quits once the text saves");
    };

    for (separate, locale) in [(false, "en"), (true, "ko")] {
        let app = start(locale);
        let main: gpui::AnyWindowHandle = app.window.into();
        let session = SessionId("s-critique".into());
        let window = if separate {
            app.app.update(|cx| {
                app.window
                    .update(cx, |root, _, cx| {
                        root.workspace().clone().update(cx, |_, cx| {
                            cx.emit(desktop_gpui::workspace::WorkspaceAction::OpenNoteWindow(
                                session,
                            ))
                        })
                    })
                    .unwrap()
            });
            app.settle();
            app.app
                .update(|cx| cx.windows().into_iter().find(|window| *window != main))
                .expect("the note window")
        } else {
            app.open(Route::Session(session));
            main
        };
        let act = |target_node: NodeId, action: Action, data: Option<ActionData>| {
            let state = app.platform.window(window);
            (state.borrow().callbacks.as_ref().unwrap().action)(ActionRequest {
                action,
                target_tree: TreeId::ROOT,
                target_node,
                data,
            });
            app.settle();
        };
        let label = i18n::t_for(locale, "Transcript");
        for _ in 0..2 {
            let tab = app.window_tree(window).find(Role::Tab, &label).id;
            act(tab, Action::Click, None);
        }
        let fields = || {
            app.window_tree(window)
                .root()
                .items(Role::MultilineTextInput)
                .iter()
                .map(|field| (field.id, field.value().unwrap_or_default().to_owned()))
                .collect::<Vec<_>>()
        };
        let field = fields()[0].0;
        act(field, Action::SetValue, Some(ActionData::Value("".into())));
        refused(&app, locale, NOT_TYPED);
        act(
            field,
            Action::SetValue,
            Some(ActionData::Value(DRAFT.into())),
        );
        refused(&app, locale, TYPED);
        refused_by_a_full_queue(&app, locale, TYPED);
        assert!(
            fields().contains(&(field, DRAFT.to_owned())),
            "{:?}",
            fields()
        );
        run_sql(
            &app,
            "DROP TRIGGER fail_transcript;
             CREATE TABLE original AS SELECT id, words_json FROM transcripts;
             UPDATE transcripts SET words_json = replace(words_json, '\"text\":\"', '\"text\":\"x');",
        );
        refused(&app, locale, CHANGED);
        run_sql(
            &app,
            "UPDATE transcripts SET words_json =
                 (SELECT words_json FROM original WHERE original.id = transcripts.id);",
        );
        recovered(&app);
    }

    for (locale, typed) in [("en", false), ("ko", true)] {
        let app = start(locale);
        app.open(Route::Templates);
        app.press(app.tree().find(Role::Button, "Weekly team sync").id);
        let title = i18n::t_for(locale, "Enter template title");
        if typed {
            app.set_value(app.tree().find(Role::TextInput, &title).id, DRAFT);
        } else {
            app.focus(app.tree().find(Role::Button, "Choose template icon").id);
            for key in ["enter", "down", "right", "down", "left", "enter"] {
                app.key_press(key);
            }
        }
        let reason = if typed { TYPED } else { NOT_TYPED };
        refused(&app, locale, reason);
        refused_by_a_full_queue(&app, locale, reason);
        if typed {
            app.open(Route::Home);
            refused(&app, locale, TYPED);
            app.open(Route::Templates);
            let tree = app.tree();
            assert_eq!(tree.find(Role::TextInput, &title).value(), Some(DRAFT));
        } else {
            let tree = app.tree();
            let repeated = tree.find(Role::TextInput, "Section 2 title").value();
            let first = tree.find(Role::TextInput, "Section 1 title").id;
            app.set_value(first, repeated.unwrap());
            refused(&app, locale, TYPED);
        }
        recovered(&app);
    }
}

#[test]
fn every_quit_refused_by_unsaved_text_is_announced_once() {
    use desktop_gpui::i18n;
    use gpui::accesskit::{Live, NodeId};

    let unsaved = "What you typed isn't saved yet. Copy it before you close Anarlog.";
    for locale in ["en", "ko"] {
        let (reason, _) = i18n::tf_resolved_for(locale, unsaved, &[]);
        let (paused, _) =
            i18n::tf_resolved_for(locale, "Quit paused: {error}", &[("error", &reason)]);
        let app = Harness::start();
        app.app.update(|cx| i18n::set_locale(locale, cx));
        app.open(Route::Session(SessionId("s-hiring".into())));
        run_sql(
            &app,
            "CREATE TRIGGER fail_text BEFORE UPDATE ON session_documents
             BEGIN SELECT RAISE(ABORT, 'no such column'); END;",
        );
        app.focus(app.tree().root().items(Role::MultilineTextInput)[0].id);
        app.keys(&["h", "i"]);
        let quit = |app: &Harness| {
            app.app.update(|cx| {
                app.window
                    .update(cx, |root, _, cx| root.request_quit(cx))
                    .unwrap()
            })
        };
        let refused = |previous: &[NodeId]| {
            app.until("the refused quit", |tree| {
                assert!(!tree.outline().contains("no such"), "{}", tree.outline());
                let alerts = tree.root().items(Role::Alert);
                let [alert] = alerts[..] else {
                    return None;
                };
                (alert.label() == paused && !previous.contains(&alert.id)).then(|| {
                    assert_eq!(alert.effective_language(), Some(locale));
                    assert_eq!(alert.raw().live(), Some(Live::Assertive));
                    alert.id
                })
            })
        };
        let focus = app.tree().focus;

        quit(&app);
        let first = refused(&[]);
        assert_eq!(refused(&[]), first, "one quit is one alert");
        quit(&app);
        quit(&app);
        let second = refused(&[first]);
        assert_eq!(refused(&[]), second);
        let dismiss = i18n::t_for(locale, "Dismiss");
        app.press(app.tree().find(Role::Button, &dismiss).id);
        app.until("the dismissed notice", |tree| {
            tree.root().items(Role::Alert).is_empty().then_some(())
        });
        quit(&app);
        refused(&[first, second]);
        assert_eq!(app.tree().focus, focus);

        run_sql(&app, "DROP TRIGGER fail_text;");
        quit(&app);
        let closed = std::future::poll_fn(|_| {
            if app.platform.quit.get() {
                std::task::Poll::Ready(())
            } else {
                std::task::Poll::Pending
            }
        });
        let tokio = tokio::runtime::Runtime::new().unwrap();
        let _entered = tokio.enter();
        app.app
            .update(|cx| cx.foreground_executor().clone())
            .block_test(tokio::time::timeout(
                std::time::Duration::from_secs(10),
                closed,
            ))
            .expect("the app quits once the text saves");
    }
}

#[test]
fn a_failed_transcript_or_template_save_says_what_to_do_until_it_saves() {
    use desktop_gpui::{
        i18n,
        product::account::{self, Account, Claims, User},
    };

    const TYPED: &str = "What you typed isn't saved yet. Copy it before you close Anarlog.";
    const FULL: &str = "Your disk is full. Free up some space, then try again.";
    const REFUSE: &str = "CREATE TRIGGER fail_transcript BEFORE UPDATE OF words_json ON transcripts
         BEGIN SELECT RAISE(ABORT, 'no such column'); END;
         CREATE TRIGGER fail_template BEFORE UPDATE ON templates
         BEGIN SELECT RAISE(ABORT, 'database or disk is full'); END;";
    const ALLOW: &str = "DROP TRIGGER fail_transcript; DROP TRIGGER fail_template;";

    for (locale, other) in [("en", "ko"), ("ko", "en")] {
        let app = Harness::start();
        app.app.update(|cx| {
            i18n::set_locale(locale, cx);
            account::set(
                Account {
                    user: Some(User {
                        id: "user-pro".into(),
                        email: None,
                        created_at: None,
                    }),
                    claims: Some(Claims {
                        entitlements: vec!["hyprnote_pro".into()],
                        ..Claims::default()
                    }),
                    ..Account::default()
                },
                cx,
            );
        });
        let typed = i18n::t_for(locale, TYPED);

        app.open(Route::Session(SessionId("s-critique".into())));
        for _ in 0..2 {
            let label = i18n::t_for(locale, "Transcript");
            app.press(app.tree().find(Role::Tab, &label).id);
        }
        let field = app.tree().root().items(Role::MultilineTextInput)[0].id;
        for (refused, saved) in [("One", "Two"), ("Three", "Four")] {
            run_sql(&app, REFUSE);
            app.set_value(field, refused);
            for shown in [locale, other, locale] {
                app.app.update(|cx| i18n::set_locale(shown, cx));
                let typed = i18n::t_for(shown, TYPED);
                app.until(&typed, |tree| {
                    tree.try_find(Role::Status, &typed)
                        .map(|status| assert_eq!(status.effective_language(), Some(shown)))
                });
            }
            run_sql(&app, ALLOW);
            app.set_value(field, saved);
            app.until("the transcript message to go", |tree| {
                tree.try_find(Role::Status, &typed).is_none().then_some(())
            });
        }

        app.open(Route::Templates);
        app.press(app.tree().find(Role::Button, "Weekly team sync").id);
        let title = app
            .tree()
            .find(
                Role::TextInput,
                &i18n::t_for(locale, "Enter template title"),
            )
            .id;
        let reason = format!("{} {typed}", i18n::t_for(locale, FULL));
        let (alert, _) = i18n::tf_resolved_for(
            locale,
            "Could not save the template: {error}",
            &[("error", &reason)],
        );
        run_sql(&app, REFUSE);
        app.set_value(title, "Kept draft");
        app.until(&alert, |tree| {
            tree.try_find(Role::Alert, &alert).map(|_| ())
        });
        run_sql(&app, ALLOW);
        app.set_value(title, "Saved draft");
        assert!(app.tree().try_find(Role::Alert, &alert).is_none());
    }
}

#[test]
fn each_refused_quit_announces_only_its_own_reason() {
    use desktop_gpui::{application::toasts, i18n, workspace::WorkspaceAction};
    use futures::future::{Either, select};
    use gpui::accesskit::Live;
    use std::pin::pin;

    const FAIL: &str =
        "UPDATE sessions SET title = (SELECT title FROM saved) WHERE id = 's-hiring';
         CREATE TRIGGER fail_title BEFORE UPDATE OF title ON sessions
         BEGIN SELECT RAISE(ABORT, 'no such column'); END;";
    const CHANGE: &str = "DROP TRIGGER fail_title;
         UPDATE sessions SET title = 'Theirs' WHERE id = 's-hiring';";
    const OTHER: &str = "Synthetic failure beside Quit";
    let tokio = tokio::runtime::Runtime::new().unwrap();
    let _entered = tokio.enter();
    for locale in ["en", "ko"] {
        let text = |text| i18n::tf_resolved_for(locale, text, &[]).0;
        let paused = |reason| {
            i18n::tf_resolved_for(locale, "Quit paused: {error}", &[("error", &text(reason))]).0
        };
        let unsaved = paused("What you typed isn't saved yet. Copy it before you close Anarlog.");
        let changed = paused("The record changed or was removed. Reload before saving.");
        let settings = text("Save or restore product edits before quitting.");
        let pins = text("Pinned tabs are still saving; retry quit after the save completes.");
        let reasons = [&unsaved, &changed, &settings, &pins];

        let app = Harness::start();
        app.app.update(|cx| i18n::set_locale(locale, cx));
        app.open(Route::Session(SessionId("s-hiring".into())));
        run_sql(
            &app,
            "CREATE TABLE saved AS SELECT title FROM sessions WHERE id = 's-hiring';
             CREATE TRIGGER fail_text BEFORE UPDATE ON session_documents
             BEGIN SELECT RAISE(ABORT, 'no such column'); END;",
        );
        app.focus(app.tree().root().items(Role::MultilineTextInput)[0].id);
        app.keys(&["h", "i"]);
        let updated = std::sync::Arc::new(tokio::sync::Notify::new());
        app.app.update(|cx| {
            let root = app.window.entity(cx).unwrap();
            let updated = updated.clone();
            cx.observe(&root, move |_, _| updated.notify_one()).detach();
        });
        let mut announced = Vec::new();
        let mut refused = |reason: &String| {
            let focus = app.tree().focus;
            app.app.update(|cx| {
                app.window
                    .update(cx, |root, _, cx| root.request_quit(cx))
                    .unwrap()
            });
            let mut limit = pin!(tokio::time::timeout(
                std::time::Duration::from_secs(10),
                std::future::pending::<()>(),
            ));
            loop {
                let tree = app.tree();
                let alerts = tree.root().items(Role::Alert);
                if let Some(alert) = alerts
                    .iter()
                    .find(|alert| alert.label() == reason && !announced.contains(&alert.id))
                {
                    assert_eq!(alert.effective_language(), Some(locale));
                    assert_eq!(alert.raw().live(), Some(Live::Assertive));
                    announced.push(alert.id);
                    let shown = alerts
                        .iter()
                        .filter(|alert| reasons.iter().any(|reason| alert.label() == *reason))
                        .count();
                    assert_eq!(shown, 1, "{}", tree.outline());
                    assert_eq!(tree.focus, focus);
                    return;
                }
                let executor = app.app.update(|cx| cx.foreground_executor().clone());
                let in_time = matches!(
                    executor.block_test(select(limit.as_mut(), pin!(updated.notified()))),
                    Either::Right(_)
                );
                assert!(in_time, "{reason}\n{}", tree.outline());
            }
        };

        refused(&unsaved);
        app.app
            .update(|cx| toasts::show(toasts::Toast::error(OTHER).id(OTHER).sticky(), cx));
        refused(&unsaved);

        app.open(Route::Settings("transcription".into()));
        let key = app.until("a provider key field", |tree| {
            tree.root()
                .items(Role::PasswordInput)
                .first()
                .map(|key| key.id)
        });
        app.focus(key);
        app.set_value(key, "synthetic");
        refused(&settings);
        refused(&settings);

        let release = hold_runtime(&app);
        app.app.update(|cx| {
            app.window
                .update(cx, |root, _, cx| {
                    root.workspace().clone().update(cx, |_, cx| {
                        cx.emit(WorkspaceAction::PinnedChanged([].into()));
                    })
                })
                .unwrap()
        });
        refused(&pins);
        refused(&pins);
        release();
        app.settle();
        refused(&settings);

        app.set_value(key, "");
        refused(&unsaved);

        run_sql(&app, "DROP TRIGGER fail_text;");
        app.press(app.tree().find(Role::Button, &text("Go home")).id);
        app.open(Route::Session(SessionId("s-hiring".into())));
        let title = app.tree().root().items(Role::TextInput)[0].id;
        app.focus(title);
        app.set_value(title, "Mine");
        run_sql(&app, FAIL);
        refused(&unsaved);
        run_sql(&app, CHANGE);
        refused(&changed);
        run_sql(&app, FAIL);
        refused(&unsaved);
        app.press(app.tree().find(Role::Button, &text("Dismiss")).id);
        let tree = app.tree();
        let left = tree.root().items(Role::Alert);
        assert!(left.iter().any(|alert| alert.label() == OTHER));
        assert!(
            left.iter()
                .all(|alert| reasons.iter().all(|reason| alert.label() != *reason)),
            "{}",
            tree.outline()
        );
    }
}

#[test]
fn a_note_that_stops_updating_says_what_to_do_until_a_failed_save_matters_more() {
    use desktop_gpui::i18n;
    use gpui::accesskit::Live;

    let stopped = "This note stopped updating. Copy all its text to another app before you leave.";
    let details = "Couldn't load the latest note details. Reopen this note to try again.";
    let incomplete = "Some details of this note can't be shown.";
    let unsaved = "What you typed isn't saved yet. Copy it before you close Anarlog.";
    let warning = |app: &Harness, locale: &str, msgid: &str, tag: &str| {
        let (text, resolved) = i18n::tf_resolved_for(locale, msgid, &[]);
        assert_eq!(resolved, tag, "{msgid}");
        app.until(msgid, |tree| {
            let outline = tree.outline();
            assert!(!outline.contains("watch stopped"), "{outline}");
            tree.try_find(Role::Status, &text).map(|status| {
                assert_eq!(status.effective_language(), Some(tag));
                assert_eq!(status.raw().live(), Some(Live::Polite));
            })
        })
    };
    for (locale, tag) in [("ko", "ko"), ("ar", "en")] {
        let app = Harness::start();
        app.app.update(|cx| i18n::set_locale(locale, cx));
        run_sql(
            &app,
            "INSERT INTO sessions (id, title) VALUES ('stopped', 'Stopped');
             INSERT INTO session_documents (id, session_id, kind, body_format, body, updated_at)
             VALUES ('stopped', 'stopped', 'note', 'markdown', 'Stored', '2026-01-01T00:00:00.000Z');",
        );
        app.open(Route::Session(SessionId("stopped".into())));
        run_sql(
            &app,
            "INSERT INTO session_participants (id, session_id, display_name)
             VALUES ('unreadable', 'stopped', CAST(x'ff' AS TEXT));",
        );
        warning(&app, locale, details, tag);
        run_sql(
            &app,
            "UPDATE session_documents SET updated_at = CAST(x'ff' AS TEXT) WHERE id = 'stopped';",
        );
        warning(&app, locale, stopped, tag);
        warning(&app, locale, incomplete, tag);

        run_sql(
            &app,
            "UPDATE session_documents SET updated_at = '2026-01-01T00:00:00.000Z' WHERE id = 'stopped';
             CREATE TRIGGER fail_text BEFORE UPDATE ON session_documents
             BEGIN SELECT RAISE(ABORT, 'no such column'); END;",
        );
        app.focus(app.tree().root().items(Role::MultilineTextInput)[0].id);
        app.keys(&["h", "i"]);
        warning(&app, locale, unsaved, tag);
        warning(&app, locale, incomplete, tag);
        let retry = i18n::t_for(locale, "Unsaved · Retry save");
        app.tree().find(Role::Button, &retry);

        run_sql(
            &app,
            "DROP TRIGGER fail_text;
             INSERT INTO sessions (id, title) VALUES ('blank', 'Blank');
             INSERT INTO session_documents (id, session_id, kind, body_format, body)
             VALUES ('blank', 'blank', 'note', 'prosemirror_json', hex(zeroblob(9000000)));
             INSERT INTO session_participants (id, session_id, display_name)
             VALUES ('unread', 'blank', CAST(x'ff' AS TEXT));",
        );
        app.open(Route::Session(SessionId("blank".into())));
        warning(&app, locale, incomplete, tag);
        let (stopped, _) = i18n::tf_resolved_for(locale, stopped, &[]);
        assert!(app.tree().try_find(Role::Status, &stopped).is_none());
    }
}

#[test]
fn a_search_does_not_return_after_the_text_fails_to_load() {
    let app = Harness::start();
    run_sql(
        &app,
        r#"INSERT INTO sessions (id, title) VALUES ('note', 'note');
           INSERT INTO session_documents (id, session_id, kind, body_format, body, updated_at) VALUES
             ('memo', 'note', 'note', 'prosemirror_json',
              '{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"memo words"}]}]}',
              '2026-01-01T00:00:00.000Z'),
             ('summary', 'note', 'summary', 'prosemirror_json',
              '{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"first words"}]}]}',
              '2026-01-01T00:00:00.000Z');"#,
    );
    let shows = |text: &'static str| {
        app.until(text, |tree| tree.outline().contains(text).then_some(()));
    };
    let search = || {
        let tree = app.tree();
        tree.try_find(Role::TextInput, "Find")
            .map(|input| input.value().unwrap_or_default().to_owned())
    };
    app.open(Route::Session(SessionId("note".into())));
    shows("first words");
    app.focus(app.tree().root().items(Role::MultilineTextInput)[0].id);
    app.keys(&["secondary-f", "w", "o", "r"]);
    assert_eq!(search().as_deref(), Some("wor"));

    run_sql(
        &app,
        r#"UPDATE session_documents SET updated_at = '2026-01-02T00:00:00.000Z',
             body = '{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"broken words"},{"type":"listItem"}]}]}'
           WHERE id = 'summary';"#,
    );
    shows("This text couldn't be opened.");
    assert_eq!(search(), None);
    assert_eq!(
        app.tree().focused().label(),
        "This text couldn't be opened."
    );

    run_sql(
        &app,
        r#"UPDATE session_documents SET updated_at = '2026-01-03T00:00:00.000Z',
             body = '{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"later words"}]}]}'
           WHERE id = 'summary';"#,
    );
    shows("later words");
    assert_eq!(search(), None);

    app.press(app.tree().find(Role::Tab, "Memos").id);
    shows("memo words");
    app.focus(app.tree().root().items(Role::MultilineTextInput)[0].id);
    app.keys(&["secondary-f"]);
    assert_eq!(search().as_deref(), Some(""));
}

#[test]
fn text_that_never_loads_is_not_shown_as_an_empty_draft() {
    use desktop_gpui::i18n;
    use futures::StreamExt as _;
    use gpui::{AnyWindowHandle, AppContext as _, accesskit::Live};

    let tokio = tokio::runtime::Runtime::new().unwrap();
    let too_large = [
        "This text is too large to open.",
        "It's still saved, but it can't be shown or edited here. If you imported it from a file, keep that file.",
    ];
    let unknown = [
        "This text couldn't be opened.",
        "Opening it didn't change what's saved, but it can't be shown or edited here. If you imported it from a file, keep that file.",
    ];
    for locale in ["en", "ko"] {
        let app = Harness::start();
        let (changed, editor_changed) = futures::channel::mpsc::unbounded();
        let editor_changed = std::cell::RefCell::new(editor_changed);
        app.app.update(|cx| {
            i18n::set_locale(locale, cx);
            cx.observe_new(move |_: &mut desktop_gpui::editor::EditorPane, _, cx| {
                let changed = changed.clone();
                cx.observe_self(move |_, _| {
                    let _ = changed.unbounded_send(());
                })
                .detach();
            })
            .detach();
        });
        run_sql(
            &app,
            r#"INSERT INTO sessions (id, title) VALUES
                 ('bytes', 'bytes'), ('nodes', 'nodes'), ('damaged', 'damaged'), ('empty', 'empty');
               INSERT INTO session_documents (id, session_id, kind, body_format, body) VALUES
                 ('bytes', 'bytes', 'note', 'prosemirror_json',
                  '{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"'
                    || hex(zeroblob(8388608)) || '"}]}]}'),
                 ('nodes', 'nodes', 'note', 'prosemirror_json',
                  '{"type":"doc","content":['
                    || substr(replace(hex(zeroblob(250000)), '00', ',{"type":"paragraph"}'), 2) || ']}'),
                 ('damaged', 'damaged', 'note', 'prosemirror_json', '{'),
                 ('empty', 'empty', 'note', 'prosemirror_json', '{"type":"doc","content":[{"type":"paragraph"}]}');
               CREATE TABLE stored_before AS SELECT * FROM session_documents;"#,
        );
        let main: AnyWindowHandle = app.window.into();
        let detach = |id: &'static str| {
            app.app.update(|cx| {
                app.window
                    .update(cx, |root, _, cx| {
                        root.workspace().clone().update(cx, |_, cx| {
                            cx.emit(desktop_gpui::workspace::WorkspaceAction::OpenNoteWindow(
                                SessionId(id.into()),
                            ))
                        })
                    })
                    .unwrap()
            });
            app.settle();
            app.app
                .update(|cx| cx.windows().into_iter().find(|window| *window != main))
                .expect("the note window")
        };
        let refused = |window: AnyWindowHandle, id: &str, reason: [&str; 2]| {
            let reason = reason.map(|part| i18n::t_for(locale, part)).join(" ");
            let shown = || {
                let tree = app.window_tree(window);
                let status = tree.try_find(Role::Status, &reason)?;
                assert_eq!(status.effective_language(), Some(locale));
                assert_eq!(status.raw().live(), Some(Live::Polite));
                let outline = tree.outline();
                assert!(
                    tree.root().items(Role::MultilineTextInput).is_empty(),
                    "{outline}"
                );
                let titles = tree.root().items(Role::TextInput);
                let titles = titles.iter().filter(|input| input.value() == Some(id));
                assert_eq!(titles.count(), 1, "{outline}");
                let known = [
                    "Some details of this note can't be shown.",
                    "Transcription provider needed",
                ]
                .map(|part| i18n::t_for(locale, part));
                for status in tree.root().items(Role::Status) {
                    let label = status.label();
                    assert!(
                        label == reason || known.iter().any(|part| part == label),
                        "{outline}"
                    );
                }
                Some(())
            };
            while shown().is_none() {
                let _entered = tokio.enter();
                app.app
                    .update(|cx| cx.foreground_executor().clone())
                    .block_test(tokio::time::timeout(
                        std::time::Duration::from_secs(10),
                        editor_changed.borrow_mut().next(),
                    ))
                    .unwrap_or_else(|_| panic!("{}", app.window_tree(window).outline()));
            }
            for key in ["h", "i", "enter", "tab", "x"] {
                app.app.update(|cx| {
                    cx.update_window(window, |_, window, cx| {
                        window.draw(cx).clear(cx);
                        window.dispatch_keystroke(gpui::Keystroke::parse(key).unwrap(), cx);
                    })
                    .unwrap()
                });
            }
            app.settle();
            shown().unwrap_or_else(|| panic!("{}", app.window_tree(window).outline()));
        };
        for (id, reason) in [
            ("bytes", too_large),
            ("nodes", too_large),
            ("damaged", unknown),
        ] {
            app.open(Route::Session(SessionId(id.into())));
            refused(main, id, reason);
            app.open(Route::Home);
            refused(detach(id), id, reason);
            app.app.update(|cx| {
                for window in cx.windows().into_iter().filter(|window| *window != main) {
                    cx.update_window(window, |_, window, _| window.remove_window())
                        .unwrap();
                }
            });
        }
        app.open(Route::Session(SessionId("empty".into())));
        let tree = app.tree();
        let editor = &tree.root().items(Role::MultilineTextInput)[0];
        assert_eq!(editor.raw().placeholder(), Some("Start writing..."));
        assert!(!editor.raw().is_read_only());

        let changed = app
            .runtime
            .submit(|services| async move {
                sqlx::query_scalar::<_, i64>(
                    "SELECT count(*) FROM (SELECT * FROM stored_before EXCEPT SELECT * FROM session_documents)",
                )
                .fetch_one(services.db.pool())
                .await
                .map_err(|error| desktop_runtime::ServiceError::Failed(error.to_string().into()))
            })
            .unwrap();
        assert_eq!(futures::executor::block_on(changed.receive()).unwrap(), 0);

        app.open(Route::Session(SessionId("damaged".into())));
        refused(main, "damaged", unknown);
        run_sql(
            &app,
            "UPDATE session_documents SET updated_at = CAST(x'ff' AS TEXT) WHERE id = 'damaged';
             UPDATE sessions SET event_json = CAST(x'ff' AS TEXT) WHERE id = 'damaged';",
        );
        let details = i18n::t_for(locale, "Some details of this note can't be shown.");
        app.until("the missing details", |tree| {
            tree.try_find(Role::Status, &details).map(|_| ())
        });
        refused(main, "damaged", unknown);
        app.open(Route::Session(SessionId("nodes".into())));
        refused(main, "nodes", too_large);
        run_sql(
            &app,
            "UPDATE session_documents SET deleted_at = '2026-01-01T00:00:00.000Z' WHERE id = 'nodes';",
        );
        refused(main, "nodes", unknown);
    }
}

#[test]
fn a_note_with_missing_details_says_to_reopen_it_only_when_no_text_would_be_lost() {
    const REOPEN: &str = "Couldn't load the latest note details. Reopen this note to try again.";
    const MISSING: &str = "Some details of this note can't be shown.";
    const HOLD: &str = "CREATE TRIGGER hold_text BEFORE UPDATE ON session_documents
         BEGIN SELECT RAISE(ABORT, 'held'); END;";
    let app = Harness::start();
    app.open(Route::Session(SessionId("s-critique".into())));
    let shows = |what: &str, line: &str| {
        app.until(what, |tree| {
            let lines = tree
                .root()
                .items(Role::Status)
                .into_iter()
                .map(|status| status.label().to_owned())
                .filter(|label| label == REOPEN || label == MISSING)
                .collect::<Vec<_>>();
            (!lines.is_empty() && lines.iter().all(|shown| shown == line)).then_some(())
        })
    };
    let tab = |name: &str| app.press(app.tree().find(Role::Tab, name).id);
    let write = || {
        app.focus(app.tree().root().items(Role::MultilineTextInput)[0].id);
        app.keys(&["h"]);
    };
    let retry = || {
        app.until("the draft held back", |tree| {
            tree.try_find(Role::Button, "Unsaved · Retry save")
                .map(|retry| retry.id)
        })
    };

    run_sql(
        &app,
        "INSERT INTO session_participants (id, session_id, display_name)
         VALUES ('unreadable', 's-critique', CAST(x'ff' AS TEXT));",
    );
    shows("the failed details", REOPEN);

    write();
    shows("typing", MISSING);
    shows("saved text", REOPEN);

    run_sql(&app, HOLD);
    write();
    let save = retry();
    tab("Memos");
    shows("a failed save in another tab", MISSING);
    run_sql(&app, "DROP TRIGGER hold_text;");
    tab("Summary");
    app.press(save);
    shows("everything saved", REOPEN);

    run_sql(
        &app,
        "INSERT INTO sessions (id, title, created_at)
         VALUES ('unopened', 'Unopened', '2026-01-01T10:00:00.000Z');
         INSERT INTO session_documents (id, session_id, kind, body_format, body)
         VALUES ('unopened', 'unopened', 'note', 'prosemirror_json', '{');",
    );
    app.open(Route::Session(SessionId("unopened".into())));
    run_sql(
        &app,
        "INSERT INTO session_participants (id, session_id, display_name)
         VALUES ('unread', 'unopened', CAST(x'ff' AS TEXT));",
    );
    shows("text that never loaded", MISSING);
    let date = app
        .tree()
        .root()
        .items(Role::Button)
        .into_iter()
        .find(|button| button.label().ends_with("M"))
        .unwrap()
        .id;
    app.press(date);
    app.until("the failed Meeting info", |tree| {
        let info = tree.try_find(Role::Group, "Meeting info")?;
        let lines = info.items(Role::Status);
        (!lines.is_empty()).then(|| assert_eq!(lines[0].label(), MISSING))
    });
}

#[test]
fn failed_event_and_participant_actions_hide_database_text() {
    use desktop_gpui::i18n;

    let app = Harness::start();
    app.app.update(|cx| i18n::set_locale("ko", cx));
    run_sql(
        &app,
        "CREATE TRIGGER fail_note BEFORE INSERT ON sessions
         BEGIN SELECT RAISE(ABORT, 'no such column'); END;
         CREATE TRIGGER fail_participant BEFORE UPDATE ON session_participants
         BEGIN SELECT RAISE(ABORT, 'no such column'); END;",
    );
    let upcoming = app
        .tree()
        .find(Role::List, i18n::t_for("ko", "Upcoming").as_ref())
        .items(Role::Button)[1]
        .id;
    app.press(upcoming);
    expect_korean(
        &app,
        Role::Alert,
        "Could not open event: {error}",
        TRY_AGAIN,
    );

    app.open(Route::Session(SessionId("s-hiring".into())));
    app.press(app.tree().find(Role::Button, "Hiring debrief").id);
    let remove = i18n::tf_resolved_for("ko", "Remove {0}", &[("0", "Alex Rivera")]).0;
    app.press(app.tree().find(Role::Button, &remove).id);
    expect_korean(
        &app,
        Role::Alert,
        "Could not remove participant: {error}",
        TRY_AGAIN,
    );
}

#[test]
fn open_note_dialog_is_a_dialog_whose_highlight_is_read() {
    let app = Harness::start();
    app.keys(&[if cfg!(target_os = "macos") {
        "cmd-k"
    } else {
        "ctrl-k"
    }]);
    let tree = app.tree();
    let dialog = tree.find(Role::Dialog, "Search notes and pages...");
    let input = dialog.find(Role::TextInput, "Search notes and pages");
    assert_eq!(input.id, tree.focus, "the search field takes focus");
    let results = dialog.find(Role::ListBox, "Notes and pages");
    assert!(!results.items(Role::ListBoxOption).is_empty());
    dialog.find(Role::Button, "Close");

    app.keys(&["down"]);
    let tree = app.tree();
    let highlighted = tree
        .root()
        .items(Role::ListBoxOption)
        .into_iter()
        .find(|option| option.selected() == Some(true))
        .expect("a highlighted option")
        .label()
        .to_owned();
    let status = tree
        .root()
        .items(Role::Status)
        .into_iter()
        .find(|status| highlighted.starts_with(status.label()))
        .is_some();
    assert!(status, "{}", tree.outline());
}

#[test]
fn transcript_segments_read_as_speaker_and_text() {
    let app = Harness::start();
    app.open(Route::Session(SessionId("s-critique".into())));
    let tab = app
        .tree()
        .find(Role::TabList, "Session note views")
        .find(Role::Tab, "Transcript")
        .id;
    app.press(tab);
    let mut tree = app.tree();
    for _ in 0..25 {
        if tree.try_find(Role::List, "Transcript").is_some() {
            break;
        }
        app.settle();
        tree = app.tree();
    }
    let transcript = tree.find(Role::List, "Transcript");
    let segments = transcript.items(Role::ListItem);
    assert!(!segments.is_empty(), "{}", transcript.outline());
    for segment in &segments {
        let (speaker, text) = segment.label().split_once(": ").expect("speaker: text");
        assert!(
            !speaker.is_empty() && !text.is_empty(),
            "{}",
            segment.line()
        );
    }
    assert_named(&tree, "transcript");
}

#[test]
fn retry_in_transcript_reads_out_why_the_audio_was_not_sent_again() {
    use desktop_gpui::meeting::upload::RETRY_DESCRIPTION;

    let app = Harness::start();
    let reply = app
        .runtime
        .submit(|services| async move {
            sqlx::raw_sql(
                r#"INSERT INTO sessions (id, title) VALUES ('retry-empty', 'Empty'), ('retry-words', 'Words'), ('no-retry', 'Done');
                INSERT INTO app_settings (id, value_json) VALUES ('capture_retry:retry-empty', '["saved"]'), ('capture_retry:retry-words', '["saved"]');
                INSERT INTO transcripts (id, session_id, words_json) VALUES
                  ('t-retry', 'retry-words', '[{"id":"w1","text":"checklist","start_ms":0,"end_ms":400,"channel":0}]'),
                  ('t-done', 'no-retry', '[{"id":"w1","text":"checklist","start_ms":0,"end_ms":400,"channel":0}]');"#,
            )
            .execute(services.db.pool())
            .await
            .map_err(|error| desktop_runtime::ServiceError::Failed(error.to_string().into()))?;
            Ok(())
        })
        .unwrap();
    futures::executor::block_on(reply.receive()).unwrap();

    for (session, words, offered) in [
        ("retry-empty", false, true),
        ("retry-words", true, true),
        ("no-retry", true, false),
    ] {
        app.open(Route::Session(SessionId(session.into())));
        let tab = app
            .tree()
            .find(Role::TabList, "Session note views")
            .find(Role::Tab, "Transcript")
            .id;
        app.press(tab);
        app.until(session, |tree| {
            let transcript = tree.try_find(Role::List, "Transcript")?;
            (transcript.items(Role::ListItem).is_empty() != words
                && transcript.try_find(Role::Button, "Retry").is_some() == offered)
                .then_some(())
        });
        let tree = app.tree();
        let transcript = tree.find(Role::List, "Transcript");
        let reasons: Vec<_> = transcript
            .descendants()
            .into_iter()
            .filter(|node| node.raw().description() == Some(RETRY_DESCRIPTION))
            .map(|node| node.label())
            .collect();
        let expected: &[&str] = if offered { &["Retry"] } else { &[] };
        assert_eq!(reasons, expected, "{session}\n{}", transcript.outline());
    }
}

#[test]
fn retry_in_a_short_transcript_stays_clear_of_notices_and_takes_keyboard_focus() {
    use desktop_gpui::{application::toasts, meeting::upload::RETRY_DESCRIPTION};

    let app = Harness::start();
    let reply = app
        .runtime
        .submit(|services| async move {
            sqlx::raw_sql(
                r#"INSERT INTO sessions (id, title) VALUES ('retry-empty', 'Empty'), ('retry-words', 'Words');
                INSERT INTO app_settings (id, value_json) VALUES ('capture_retry:retry-empty', '["saved"]'), ('capture_retry:retry-words', '["saved"]');
                INSERT INTO transcripts (id, session_id, words_json) VALUES ('t-retry', 'retry-words', '[{"id":"w1","text":"checklist","start_ms":0,"end_ms":400,"channel":0}]');"#,
            )
            .execute(services.db.pool())
            .await
            .map_err(|error| desktop_runtime::ServiceError::Failed(error.to_string().into()))?;
            Ok(())
        })
        .unwrap();
    futures::executor::block_on(reply.receive()).unwrap();
    app.app.update(|cx| {
        toasts::show(
            toasts::Toast::warning("Audio stopped")
                .description(RETRY_DESCRIPTION)
                .sticky(),
            cx,
        )
    });
    let retry = |tree: &crate::tree::Tree| {
        tree.try_find(Role::List, "Transcript")?
            .try_find(Role::Button, "Retry")?
            .raw()
            .bounds()
    };
    for session in ["retry-empty", "retry-words"] {
        app.open(Route::Session(SessionId(session.into())));
        let tab = app
            .tree()
            .find(Role::TabList, "Session note views")
            .find(Role::Tab, "Transcript")
            .id;
        app.press(tab);
        app.until(session, retry);
        for width in [420., 500.] {
            resize(&app, width, 500.);
            let tree = app.tree();
            let notice = tree
                .find(Role::Status, "Audio stopped")
                .raw()
                .bounds()
                .unwrap();
            let retry = retry(&tree).unwrap();
            assert!(
                retry.y1 <= notice.y0,
                "{session} {width}: {retry:?} {notice:?}"
            );
        }
        app.focus(app.tree().find(Role::List, "Transcript").id);
        for (key, focused) in [("tab", "Retry"), ("shift-tab", "Transcript")] {
            app.key_press(key);
            assert_eq!(app.tree().focused().label(), focused, "{session}");
        }
    }
}

#[test]
fn a_standalone_note_window_locks_with_the_app() {
    use desktop_gpui::{application::lock, platform::device_auth, product::settings};

    struct Approve;

    impl device_auth::DeviceAuth for Approve {
        fn available(&self) -> bool {
            true
        }

        fn authenticate(&self, _: &str) -> futures::channel::oneshot::Receiver<bool> {
            let (sender, receiver) = futures::channel::oneshot::channel();
            let _ = sender.send(true);
            receiver
        }
    }

    let app = Harness::start();
    app.app.update(|cx| {
        cx.set_global(device_auth::Installed(std::sync::Arc::new(Approve)));
        lock::refresh_availability(cx);
    });
    let stored = futures::executor::block_on(async {
        let watch = settings::watch(&app.runtime)
            .unwrap()
            .receive()
            .await
            .unwrap();
        let snapshot = settings::decode(&watch.snapshots.borrow().rows).unwrap();
        watch.unsubscribe().await.unwrap();
        snapshot
    });
    let base = stored["lock_app"].clone();
    futures::executor::block_on(
        settings::save(&app.runtime, "lock_app".into(), base, true.into())
            .unwrap()
            .receive(),
    )
    .unwrap();
    app.settle();
    app.app.update(|cx| {
        app.window
            .update(cx, |root, _, cx| {
                root.workspace().clone().update(cx, |_, cx| {
                    cx.emit(desktop_gpui::workspace::WorkspaceAction::OpenNoteWindow(
                        SessionId("s-sync".into()),
                    ))
                })
            })
            .unwrap()
    });
    app.settle();
    let main: gpui::AnyWindowHandle = app.window.into();
    let note = app
        .app
        .update(|cx| cx.windows().into_iter().find(|window| *window != main))
        .expect("the note window");
    let title = |tree: &crate::tree::Tree| {
        tree.root()
            .items(Role::TextInput)
            .iter()
            .any(|input| input.value() == Some("Weekly product sync"))
    };
    assert!(
        title(&app.window_tree(note)),
        "{}",
        app.window_tree(note).outline()
    );
    let tree = app.window_tree(note);
    let home = tree.find(Role::Button, "Home").raw().bounds().unwrap();
    let more = tree.find(Role::Button, "More").raw().bounds().unwrap();
    assert!(home.x1 < more.x0 && center(home).y == center(more).y);
    let bounds = tree
        .find(Role::TextInput, "Session title")
        .raw()
        .bounds()
        .unwrap();
    assert!(bounds.y0 >= tree.find(Role::Button, "More").raw().bounds().unwrap().y1);

    app.app.update(lock::main_hidden);
    app.settle();
    let tree = app.window_tree(note);
    tree.find(Role::Heading, "Anarlog is Locked");
    assert!(!title(&tree), "{}", tree.outline());
}

#[test]
fn every_window_redraws_when_the_desktop_turns_dark() {
    let app = Harness::start();
    app.settle();
    app.app.update(|cx| {
        app.window
            .update(cx, |root, _, cx| {
                root.workspace().clone().update(cx, |_, cx| {
                    cx.emit(desktop_gpui::workspace::WorkspaceAction::OpenNoteWindow(
                        SessionId("s-sync".into()),
                    ))
                })
            })
            .unwrap()
    });
    app.settle();
    let main: gpui::AnyWindowHandle = app.window.into();
    let note = app
        .app
        .update(|cx| cx.windows().into_iter().find(|window| *window != main))
        .expect("the note window");
    app.window_tree(note);
    let wakes = |window| app.platform.window(window).borrow().frame_wakes.get();
    let (main_before, note_before) = (wakes(main), wakes(note));

    app.platform.set_appearance(gpui::WindowAppearance::Dark);
    app.platform.dispatcher.run_until_parked();

    assert!(
        wakes(main) > main_before,
        "the main window asks for a frame"
    );
    assert!(
        wakes(note) > note_before,
        "the note window asks for a frame"
    );
}

#[test]
fn notes_stay_read_only_while_a_slow_quit_drain_finishes() {
    let app = Harness::start();
    app.open(Route::Session(SessionId("s-sync".into())));
    let note = |app: &Harness| {
        app.tree()
            .root()
            .items(Role::MultilineTextInput)
            .first()
            .and_then(|editor| editor.value())
            .map(str::to_owned)
    };
    let before = note(&app).expect("the note editor");
    let (release, held) = futures::channel::oneshot::channel::<()>();
    futures::executor::block_on(
        app.runtime
            .register_flush(Box::new(move || {
                Box::pin(async move {
                    let _ = held.await;
                    Ok(())
                })
            }))
            .unwrap()
            .receive(),
    )
    .unwrap();
    app.app.update(|cx| {
        app.window
            .update(cx, |root, _, cx| root.request_quit(cx))
            .unwrap()
    });
    app.settle();
    app.platform
        .dispatcher
        .advance_clock(std::time::Duration::from_secs(13));
    app.settle();
    assert!(!app.platform.quit.get());

    app.keys(&["x"]);
    let after = note(&app);
    assert!(
        after.is_none_or(|text| text == before),
        "typing must not reach a note that can no longer save"
    );
    release.send(()).unwrap();
    for _ in 0..50 {
        if app.platform.quit.get() {
            break;
        }
        app.settle();
    }
    assert!(app.platform.quit.get(), "the app quits once the drain ends");
}

#[test]
fn an_unfinished_storage_move_keeps_the_library_closed_and_closing_quits() {
    let app = Harness::refused();
    let tree = app.tree();
    tree.find(Role::Heading, "Anarlog can't open your notes yet");
    assert!(!app.platform.quit.get());

    app.app.update(|cx| {
        app.window
            .update(cx, |root, window, cx| root.close_main(window, cx))
            .unwrap()
    });
    app.settle();
    assert!(app.platform.quit.get());
}

#[test]
fn refused_startup_exposes_support_links_copy_details_and_quit() {
    let app = Harness::refused();
    let tree = app.tree();
    tree.find(Role::Heading, "Anarlog can't open your notes yet");
    assert_named(&tree, "startup-refused");

    app.keys(&["tab"]);
    assert_eq!(app.tree().focused().label(), "Email team@fastrepl.com");
    app.keys(&["tab"]);
    assert_eq!(app.tree().focused().label(), "Discord (anarlog.so/discord)");
    app.keys(&["tab"]);
    assert_eq!(app.tree().focused().label(), "Copy details");
    app.keys(&["tab"]);
    assert_eq!(app.tree().focused().label(), "Quit");
    app.keys(&["shift-tab"]);
    assert_eq!(app.tree().focused().label(), "Copy details");

    let tree = app.tree();
    let email = tree.find(Role::Link, "Email team@fastrepl.com");
    assert!(email.clickable(), "{}", tree.outline());
    app.press(email.id);
    assert_eq!(app.tree().focused().label(), "Email team@fastrepl.com");

    let tree = app.tree();
    let discord = tree.find(Role::Link, "Discord (anarlog.so/discord)");
    assert!(discord.clickable(), "{}", tree.outline());
    app.press(discord.id);
    assert_eq!(app.tree().focused().label(), "Discord (anarlog.so/discord)");

    assert_eq!(
        app.platform.opened_urls.borrow().as_slice(),
        [
            "mailto:team@fastrepl.com?subject=Anarlog%20storage%20move%20help",
            "https://anarlog.so/discord",
        ]
    );

    app.keys(&["tab", "tab"]);
    let tree = app.tree();
    assert_eq!(tree.focused().label(), "Quit", "{}", tree.outline());

    app.press(tree.find(Role::Button, "Copy details").id);
    assert!(!app.platform.quit.get());
    assert_eq!(app.tree().focused().label(), "Copied details");

    app.app
        .update(|cx| cx.write_to_clipboard(gpui::ClipboardItem::new_string(String::new())));
    app.key_press("enter");
    assert!(!app.platform.quit.get());

    let copied = app
        .app
        .update(|cx| cx.read_from_clipboard().and_then(|item| item.text()))
        .expect("diagnostic details in clipboard");
    assert!(copied.contains("Previous folder:"), "{copied}");
    assert!(copied.contains("vault"), "{copied}");
    assert!(copied.contains("Current folder:"), "{copied}");
    assert!(copied.contains("base"), "{copied}");
    assert!(copied.contains("Version:"), "{copied}");

    let tree = app.tree();
    assert!(tree.find(Role::Button, "Copied details").clickable());
    tree.find(Role::Status, "Details copied to clipboard");

    app.keys(&["tab"]);
    let tree = app.tree();
    let quit = tree.find(Role::Button, "Quit");
    assert!(quit.clickable(), "{}", tree.outline());
    assert_eq!(tree.focused().label(), "Quit", "{}", tree.outline());
    assert!(!app.platform.quit.get());
    app.key_press("enter");
    assert!(app.platform.quit.get());
}

#[test]
fn zoomed_accesskit_bounds_are_scaled_once_not_double_scaled() {
    use desktop_gpui::{ui::a11y::Accessible, zoom};
    use gpui::{
        AppContext as _, Bounds, Context, InteractiveElement as _, IntoElement, ParentElement as _,
        Render, Styled as _, Window, WindowBounds, WindowOptions, accesskit, div, point, px, size,
    };

    struct ZoomProbe;

    impl Render for ZoomProbe {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().relative().size_full().child(
                div()
                    .id("zoom-target")
                    .a11y_button("Zoom target")
                    .absolute()
                    .left(px(50.))
                    .top(px(25.))
                    .w(px(100.))
                    .h(px(50.)),
            )
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let zoom_path = dir.path().join("zoom.json");
    std::fs::write(&zoom_path, "2").unwrap();
    let zoom_state = zoom::Zoom::load(zoom_path);

    let platform = crate::platform::A11yPlatform::with_scale_factor(2.);
    platform.dispatcher.allow_parking();
    let app = zoom_state
        .application_with_platform(platform.clone())
        .run_embedded(|_| {});
    app.update(|cx| cx.set_global(zoom_state));
    let window = app.update(|cx| {
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                    point(px(0.), px(0.)),
                    size(px(800.), px(600.)),
                ))),
                focus: false,
                show: false,
                ..Default::default()
            },
            |_, cx| cx.new(|_| ZoomProbe),
        )
        .unwrap()
    });
    let handle: gpui::AnyWindowHandle = window.into();
    let draw = || {
        for _ in 0..2 {
            app.update(|cx| {
                cx.update_window(handle, |_, window, cx| window.draw(cx).clear(cx))
                    .unwrap()
            });
            platform.dispatcher.run_until_parked();
        }
    };

    draw();
    let tree = {
        let state = platform.window(handle);
        let state = state.borrow();
        crate::tree::Tree::new(state.tree.as_ref().expect("an accessibility tree update"))
    };
    assert_eq!(tree.root().raw().transform(), None);
    let button = tree.find(Role::Button, "Zoom target");
    assert_eq!(button.raw().transform(), None);
    assert_eq!(
        button.raw().bounds(),
        Some(accesskit::Rect {
            x0: 200.,
            y0: 100.,
            x1: 600.,
            y1: 300.,
        })
    );

    app.update(|cx| zoom::set(1.5, cx));
    platform.dispatcher.run_until_parked();
    draw();
    let tree = {
        let state = platform.window(handle);
        let state = state.borrow();
        crate::tree::Tree::new(state.tree.as_ref().expect("an accessibility tree update"))
    };
    assert_eq!(tree.root().raw().transform(), None);
    let button = tree.find(Role::Button, "Zoom target");
    assert_eq!(
        button.raw().bounds(),
        Some(accesskit::Rect {
            x0: 150.,
            y0: 75.,
            x1: 450.,
            y1: 225.,
        })
    );
}

#[test]
fn korean_localization_smoke_updates_settings_ui_menus_and_accesskit_language() {
    use desktop_gpui::{
        i18n,
        native_events::{MenuState, app_menus},
        platform::tray::{TrayItem, TrayModel, TrayState, UpdateMenu},
    };

    let app = Harness::start();
    pin_language(&app, "en");
    app.open(Route::Settings("app".into()));
    let tree = app.tree();
    tree.find(Role::Heading, "Language & Region");
    let language = tree.find(Role::Group, "Language");
    tree.find(Role::Switch, "Start Anarlog at login");

    let select = language.items(Role::ComboBox)[0];
    app.press(select.id);
    app.keys(&["k", "o", "r", "e", "a", "n"]);
    let korean_option = app.tree().find(Role::ListBoxOption, "Korean").id;
    app.press(korean_option);

    assert_eq!(app.app.update(|cx| i18n::current_locale(cx)), "ko");
    let tree = app.tree();
    let region_heading = tree.find(Role::Heading, "언어 및 지역");
    let main_language_group = tree.find(Role::Group, "언어");
    let autostart_switch = tree.find(Role::Switch, "로그인 시 Anarlog 시작");
    let general_heading = tree.find(Role::Heading, "일반");
    let updates_switch = tree.find(Role::Switch, "업데이트 자동 다운로드");
    let go_home = tree.find(Role::Button, "홈으로 이동");
    let nav = tree.find(Role::Navigation, "설정");
    assert_eq!(nav.effective_language(), Some("ko"));
    assert_eq!(nav.find(Role::List, "앱").effective_language(), Some("ko"));
    assert_eq!(
        nav.find(Role::Button, "알림").effective_language(),
        Some("ko")
    );
    assert_eq!(
        nav.find(Role::Button, "회의").effective_language(),
        Some("ko")
    );
    assert_eq!(region_heading.effective_language(), Some("ko"));
    assert_eq!(main_language_group.effective_language(), Some("ko"));
    assert_eq!(
        main_language_group.items(Role::ComboBox)[0].effective_language(),
        Some("ko")
    );
    assert_eq!(autostart_switch.effective_language(), Some("ko"));
    assert_eq!(general_heading.effective_language(), Some("ko"));
    assert_eq!(updates_switch.effective_language(), Some("ko"));
    assert_eq!(go_home.effective_language(), Some("ko"));

    app.open(Route::Settings("plan".into()));
    assert_eq!(
        app.tree()
            .find(Role::Button, "친구 초대, 열기")
            .effective_language(),
        Some("ko")
    );

    app.open(Route::Settings("referrals".into()));
    let referrals_tree = app.tree();
    assert_eq!(
        referrals_tree
            .find(Role::Heading, "친구 초대")
            .effective_language(),
        Some("ko")
    );

    app.open(Route::Settings("notifications".into()));
    let notifications_tree = app.tree();
    assert_eq!(
        notifications_tree
            .find(Role::Heading, "알림")
            .effective_language(),
        Some("ko")
    );

    app.open(Route::Settings("meetings".into()));
    let tree = app.tree();
    assert_eq!(
        tree.find(Role::Heading, "회의").effective_language(),
        Some("ko")
    );
    assert_eq!(
        tree.find(Role::Switch, "예정된 회의 자동 녹음")
            .effective_language(),
        Some("ko")
    );
    #[cfg(not(target_os = "windows"))]
    assert_eq!(
        tree.find(Role::Switch, "회의가 끝나면 녹음 중지")
            .effective_language(),
        Some("ko")
    );

    app.press(tree.find(Role::Button, "홈으로 이동").id);
    let workspace_tree = app.tree();
    assert_eq!(
        workspace_tree
            .find(Role::Button, "사이드바 보기")
            .effective_language(),
        Some("ko")
    );

    let ko_menu_state = MenuState {
        update: (UpdateMenu::CheckForUpdate.label_for("ko").into(), true),
        fullscreen: false,
        locale: "ko",
    };
    let ko_menus = app_menus(&ko_menu_state);
    assert_eq!(ko_menus.len(), 6);
    assert_eq!(ko_menus[1].name, "파일");
    assert_ne!(ko_menus[1].name, "File");
    let ko_tray = TrayModel::new_for_locale(&TrayState::default(), 0., "ko");
    assert!(ko_tray.items.iter().any(|item| matches!(
        item,
        TrayItem::Item { id, label, .. } if id == "anlg_tray_settings" && label == "설정"
    )));
    assert!(ko_tray.items.iter().any(|item| matches!(
        item,
        TrayItem::Item { id, label, .. }
            if id == "anlg_tray_check_update" && label == "업데이트 확인"
    )));

    pin_language(&app, "en");
    app.open(Route::Settings("app".into()));
    let tree = app.tree();
    assert_eq!(
        tree.find(Role::Heading, "Language & Region")
            .effective_language(),
        Some("en")
    );
    assert_eq!(
        tree.find(Role::Switch, "Start Anarlog at login")
            .effective_language(),
        Some("en")
    );
}

#[test]
fn the_display_language_can_be_chosen_with_the_keyboard_alone() {
    use desktop_gpui::i18n;

    let app = Harness::start();
    pin_language(&app, "en");
    app.open(Route::Settings("app".into()));
    let locale = || app.app.update(|cx| i18n::current_locale(cx));
    let select = || {
        app.tree()
            .find(Role::Group, i18n::t_static(locale(), "Language"))
            .items(Role::ComboBox)[0]
            .id
    };
    let options = || app.tree().root().items(Role::ListBoxOption).len();
    let closed_on_selector = || {
        assert_eq!(options(), 0);
        assert_eq!(app.tree().focus, select(), "{}", app.tree().outline());
    };
    app.focus(select());

    app.key_press("enter");
    app.keys(&["k", "o", "r"]);
    app.key_press("enter");
    assert_eq!(locale(), "en", "nothing is highlighted yet");
    app.key_press("down");
    app.tree().find(Role::Status, "Korean");
    app.compose(Some("\u{314e}"));
    for key in ["down", "enter", "tab"] {
        app.key_press(key);
    }
    assert_eq!(app.tree().root().items(Role::ListBox).len(), 1);
    assert_eq!(locale(), "en", "the keys belong to the composition");
    app.compose(None);
    app.keys(&["backspace", "down", "x"]);
    app.key_press("down");
    app.key_press("enter");
    app.keys(&["backspace"]);
    app.key_press("enter");
    assert_eq!(locale(), "en", "a new search drops the highlight");
    app.key_press("down");
    app.key_down("enter", &[false]);
    assert_eq!(locale(), "ko");
    app.key_down("enter", &[true, true]);
    app.key_up("enter");
    closed_on_selector();

    app.key_press("enter");
    app.keys(&["f", "r", "e", "n", "c", "h", "down"]);
    app.key_down("shift-tab", &[false]);
    app.key_down("shift-tab", &[false, false]);
    app.key_up("shift-tab");
    assert_eq!(locale(), "ko");
    closed_on_selector();

    app.key_press("enter");
    app.keys(&["down", "down", "up"]);
    app.key_down("enter", &[false]);
    app.key_down("enter", &[false, false]);
    app.key_up("enter");
    assert_eq!(locale(), "ar", "the first language in the list");
    closed_on_selector();
    app.key_press("enter");
    assert_ne!(options(), 0, "a new press opens the list");
    app.key_press("down");
    app.key_press("enter");
    closed_on_selector();
    app.key_press("enter");
    assert_ne!(
        options(),
        0,
        "a quick press is let go before the next frame"
    );
}

#[test]
fn tab_in_an_open_settings_list_returns_to_its_selector() {
    let app = Harness::start();
    run_sql(
        &app,
        "INSERT INTO app_settings (id, value_json, updated_at)
         VALUES ('notification_completion_sound', 'true', 'fixture');",
    );
    let select = |name: &str| {
        let tree = app.tree();
        let row = tree.find(Role::Group, name);
        row.items(Role::ComboBox)[0].id
    };
    let lists = || app.tree().root().items(Role::ListBox).len();
    let closed_on = |name: &str| {
        assert_eq!(lists(), 0, "{name}");
        assert_eq!(app.tree().focus, select(name), "{}", app.tree().outline());
    };
    for (page, names) in [
        ("app", &["Timezone", "Week starts on", "Theme"][..]),
        ("notifications", &["Sound"]),
    ] {
        app.open(Route::Settings(page.into()));
        for name in names {
            app.focus(select(name));
            for key in ["tab", "shift-tab"] {
                app.key_press("enter");
                assert_eq!(lists(), 1, "{name}");
                app.key_down(key, &[false]);
                app.key_down(key, &[true, false]);
                app.key_up(key);
                closed_on(name);
            }
            app.key_press("tab");
            assert_ne!(app.tree().focus, select(name), "a new press moves on");
        }
    }

    app.open(Route::Settings("app".into()));
    app.focus(app.tree().find(Role::Switch, "Start Anarlog at login").id);
    app.press(select("Timezone"));
    app.compose(Some("\u{314e}"));
    app.key_press("tab");
    assert_eq!(lists(), 1, "the key belongs to the composition");
    app.press(select("Theme"));
    app.key_press("tab");
    closed_on("Theme");

    app.open(Route::Settings("notifications".into()));
    app.focus(select("Sound"));
    app.key_press("enter");
    run_sql(
        &app,
        "UPDATE app_settings SET value_json = 'false' WHERE id = 'notification_completion_sound';",
    );
    app.focus(app.tree().find(Role::Switch, "Allow notifications").id);
    app.key_press("tab");
    assert_eq!(app.tree().focused().label(), "Summary ready");
}

#[test]
fn the_open_language_list_stays_joined_to_its_selector() {
    let app = Harness::start();
    pin_language(&app, "en");
    app.open(Route::Settings("app".into()));
    for height in [800., 560.] {
        resize(&app, 1000., height);
        let selector = || {
            app.tree()
                .find(Role::Group, "Language")
                .items(Role::ComboBox)[0]
                .id
        };
        app.focus(selector());
        app.key_press("enter");
        let tree = app.tree();
        let list = tree.root().items(Role::ListBox)[0].raw().bounds().unwrap();
        let control = tree.find(Role::Group, "Language").items(Role::ComboBox)[0]
            .raw()
            .bounds()
            .unwrap();
        assert_eq!((list.x0, list.x1), (control.x0, control.x1));
        assert!(list.y0 >= 0. && list.y1 <= f64::from(height), "{list:?}");
        assert!(
            list.y0 == control.y0 || list.y1 == control.y1,
            "{list:?} leaves {control:?}"
        );
        app.click(center(control));
        assert!(app.tree().root().items(Role::ListBox).is_empty());
        assert_eq!(app.tree().focus, selector());
    }
}

#[test]
fn the_language_selector_keeps_focus_when_the_language_changes() {
    use desktop_gpui::{i18n, product::settings};

    let app = Harness::start();
    pin_language(&app, "ko");
    app.app.update(|cx| {
        i18n::set_locale("en", cx);
    });
    app.open(Route::Settings("app".into()));
    let select = |locale: &str| {
        app.tree()
            .find(Role::Group, i18n::t_static(locale, "Language"))
            .items(Role::ComboBox)[0]
            .id
    };
    app.focus(select("en"));

    app.app
        .update(|cx| settings::apply_stored_preferences(&app.runtime, cx));
    app.settle();
    assert_eq!(app.tree().focus, select("ko"), "{}", app.tree().outline());

    app.key_press("enter");
    app.keys(&["f", "r", "e", "n", "c", "h"]);
    app.press(app.tree().find(Role::ListBoxOption, "French").id);
    assert_eq!(app.app.update(|cx| i18n::current_locale(cx)), "fr");
    assert_eq!(app.tree().focus, select("fr"), "{}", app.tree().outline());
}

#[test]
fn general_selectors_keep_focus_when_the_language_loads_late() {
    use desktop_gpui::{i18n, product::settings};

    let app = Harness::start();
    pin_language(&app, "ko");
    app.open(Route::Settings("app".into()));
    let load = |name: &'static str| {
        app.app
            .update(|cx| settings::apply_stored_preferences(&app.runtime, cx));
        app.until("the Korean row", |tree| {
            tree.try_find(Role::Group, i18n::t_static("ko", name))
                .map(|_| ())
        });
    };
    let show_english = || {
        app.app.update(|cx| {
            i18n::set_locale("en", cx);
        });
        app.settle();
    };
    for name in ["Timezone", "Week starts on", "Theme"] {
        let select = |locale: &str| {
            app.tree()
                .find(Role::Group, i18n::t_static(locale, name))
                .items(Role::ComboBox)[0]
                .id
        };
        show_english();
        app.focus(select("en"));
        load(name);
        assert_eq!(app.tree().focus, select("ko"), "{name}");

        show_english();
        app.focus(select("en"));
        app.key_press("enter");
        load(name);
        assert_eq!(app.tree().root().items(Role::ListBox).len(), 1, "{name}");
        app.keys(&["escape"]);
        assert!(app.tree().root().items(Role::ListBox).is_empty(), "{name}");
        assert_eq!(app.tree().focus, select("ko"), "{name}");
    }
}

#[test]
fn settings_switches_keep_focus_when_the_language_loads_late() {
    use desktop_gpui::{i18n, platform::device_auth, product::settings};

    struct Available;

    impl device_auth::DeviceAuth for Available {
        fn available(&self) -> bool {
            true
        }

        fn authenticate(&self, _: &str) -> futures::channel::oneshot::Receiver<bool> {
            futures::channel::oneshot::channel().1
        }
    }

    let app = Harness::start();
    app.app
        .update(|cx| cx.set_global(device_auth::Installed(std::sync::Arc::new(Available))));
    pin_language(&app, "ko");
    for (page, names) in [
        (
            "app",
            &[
                "Start Anarlog at login",
                "Download updates automatically",
                "Restart automatically to install updates",
                if cfg!(target_os = "macos") {
                    "Show in menu bar"
                } else {
                    "Show in system tray"
                },
                "Use 24-hour time",
                "Full width",
            ][..],
        ),
        ("notifications", &["Allow notifications", "Summary ready"]),
        ("privacy", &["Require unlocking to open Anarlog"]),
    ] {
        app.open(Route::Settings(page.into()));
        for name in names {
            app.app.update(|cx| {
                i18n::set_locale("en", cx);
            });
            app.settle();
            let switch = app.tree().find(Role::Switch, name).id;
            app.focus(switch);
            assert_eq!(app.tree().focus, switch, "{name}");
            app.app
                .update(|cx| settings::apply_stored_preferences(&app.runtime, cx));
            let korean = app.until("the Korean switch", |tree| {
                tree.try_find(Role::Switch, i18n::t_static("ko", name))
                    .map(|node| node.id)
            });
            assert_eq!(app.tree().focus, korean, "{name}");
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn general_help_and_quit_buttons_keep_focus_when_the_language_changes() {
    use desktop_gpui::i18n;

    let app = Harness::start();
    app.open(Route::Settings("app".into()));
    let show = |locale: &str| {
        app.app.update(|cx| {
            cx.set_global(i18n::LocaleState::new(locale));
            cx.refresh_windows();
        });
        app.settle();
    };
    for (row, label) in [
        ("Documentation", "Open"),
        ("Report a Bug", "Open"),
        ("Suggest a Feature", "Open"),
        ("Quit Anarlog", "Quit"),
    ] {
        let button = |locale: &str| {
            app.tree()
                .find(Role::Group, i18n::t_static(locale, row))
                .find(Role::Button, i18n::t_static(locale, label))
                .id
        };
        show("en");
        app.focus(button("en"));
        assert_eq!(app.tree().focus, button("en"), "{row}");
        show("ko");
        assert_eq!(app.tree().focus, button("ko"), "{row}");
    }
}

#[test]
fn the_tray_switch_keeps_focus_when_an_update_row_comes_or_goes() {
    use desktop_gpui::contracts::ReadyUpdate;

    let app = Harness::start();
    app.open(Route::Settings("app".into()));
    let name = if cfg!(target_os = "macos") {
        "Show in menu bar"
    } else {
        "Show in system tray"
    };
    let check = |tree: crate::tree::Tree, shown: bool| {
        assert_eq!(
            tree.try_find(Role::Button, "Restart to Apply Update")
                .is_some(),
            shown
        );
        assert_eq!(
            tree.focus,
            tree.find(Role::Switch, name).id,
            "row shown: {shown}"
        );
    };
    app.focus(app.tree().find(Role::Switch, name).id);
    let with_row = app.next_frame(|cx| {
        cx.set_global(ReadyUpdate(Some("9.9.9".into())));
        app.window
            .update(cx, |_, _, cx| {
                cx.spawn(async |this, cx| this.update(cx, |_, cx| cx.notify()))
                    .detach()
            })
            .unwrap();
    });
    check(with_row, true);
    app.settle();
    check(app.tree(), false);
}

#[test]
fn advanced_settings_open_from_the_keyboard() {
    let app = Harness::start();
    for (page, before) in [
        ("app", "Full width"),
        (
            "notifications",
            "Play a sound when a summary or sync finishes",
        ),
        ("meetings", "Summarize meetings automatically"),
    ] {
        app.open(Route::Settings(page.into()));
        app.focus(app.tree().find(Role::Switch, before).id);
        let on_advanced = || app.tree().focus == app.tree().find(Role::Button, "Advanced").id;
        assert!(
            (0..3).any(|_| {
                app.keys(&["tab"]);
                on_advanced()
            }),
            "{page}"
        );
        app.key_press("enter");
        assert_eq!(app.tree().focused().expanded(), Some(true), "{page}");
        app.keys(&["tab"]);
        assert!(!on_advanced(), "{page}");
        app.keys(&["shift-tab"]);
        assert!(on_advanced(), "{page}");
    }
}

#[test]
fn localized_root_sets_accesskit_language_and_rtl_direction() {
    use desktop_gpui::{i18n, ui::a11y::Accessible};
    use gpui::{
        AppContext as _, Bounds, Context, InteractiveElement as _, IntoElement, ParentElement as _,
        Render, Styled as _, Window, WindowBounds, WindowOptions, accesskit, div, point, px, size,
    };

    struct Probe;

    impl Render for Probe {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div().size_full().child(
                div()
                    .id("probe-label")
                    .a11y_heading(i18n::t("Main language", cx), 1),
            )
        }
    }

    let platform = crate::platform::A11yPlatform::new();
    platform.dispatcher.allow_parking();
    let app = gpui::Application::with_platform(platform.clone()).run_embedded(|_| {});
    app.update(|cx| cx.set_global(i18n::LocaleState::default()));
    let window = app.update(|cx| {
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                    point(px(0.), px(0.)),
                    size(px(400.), px(300.)),
                ))),
                focus: false,
                show: false,
                ..Default::default()
            },
            |_, cx| {
                let inner = cx.new(|_| Probe);
                cx.new(|cx| i18n::LocalizedRoot::new(inner, cx))
            },
        )
        .unwrap()
    });
    let handle: gpui::AnyWindowHandle = window.into();
    let draw = || {
        for _ in 0..2 {
            app.update(|cx| {
                cx.update_window(handle, |_, window, cx| window.draw(cx).clear(cx))
                    .unwrap()
            });
            platform.dispatcher.run_until_parked();
        }
        let state = platform.window(handle);
        let state = state.borrow();
        crate::tree::Tree::new(state.tree.as_ref().expect("an accessibility tree update"))
    };

    let tree = draw();
    let container = tree.root().items(Role::GenericContainer)[0];
    assert_eq!(container.raw().language(), Some("en"));
    assert_eq!(
        container.raw().text_direction(),
        Some(accesskit::TextDirection::LeftToRight)
    );
    tree.find(Role::Heading, "Main language");

    app.update(|cx| i18n::set_locale("ko", cx));
    platform.dispatcher.run_until_parked();
    let tree = draw();
    let container = tree.root().items(Role::GenericContainer)[0];
    assert_eq!(container.raw().language(), Some("ko"));
    assert_eq!(
        container.raw().text_direction(),
        Some(accesskit::TextDirection::LeftToRight)
    );
    tree.find(Role::Heading, "기본 언어");

    app.update(|cx| i18n::set_locale("ar", cx));
    platform.dispatcher.run_until_parked();
    let tree = draw();
    let container = tree.root().items(Role::GenericContainer)[0];
    assert_eq!(container.raw().language(), Some("ar"));
    assert_eq!(
        container.raw().text_direction(),
        Some(accesskit::TextDirection::RightToLeft)
    );
    tree.find(Role::Heading, "اللغة الرئيسية");
}

#[test]
fn a11y_disabled_language_and_onboarding_localized_root() {
    use desktop_gpui::{
        i18n,
        product::onboarding::{Access, OnboardingPreview, State, Step},
        ui::a11y::Accessible,
    };
    use gpui::{
        AppContext as _, Bounds, Context, InteractiveElement as _, IntoElement, ParentElement as _,
        Render, Styled as _, Window, WindowBounds, WindowOptions, accesskit, div, point, px, size,
    };

    struct DisabledProbe;

    impl Render for DisabledProbe {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let label = i18n::t_resolved("Main language", cx);
            div().size_full().child(
                div()
                    .id("disabled-probe")
                    .a11y_button(label.text)
                    .a11y_disabled_language(true, label.locale),
            )
        }
    }

    let platform = crate::platform::A11yPlatform::new();
    platform.dispatcher.allow_parking();
    let app = gpui::Application::with_platform(platform.clone()).run_embedded(|_| {});
    app.update(|cx| cx.set_global(i18n::LocaleState::default()));
    let window = app.update(|cx| {
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                    point(px(0.), px(0.)),
                    size(px(300.), px(200.)),
                ))),
                focus: false,
                show: false,
                ..Default::default()
            },
            |_, cx| cx.new(|_| DisabledProbe),
        )
        .unwrap()
    });
    let handle: gpui::AnyWindowHandle = window.into();
    let draw = || {
        for _ in 0..2 {
            app.update(|cx| {
                cx.update_window(handle, |_, window, cx| window.draw(cx).clear(cx))
                    .unwrap()
            });
            platform.dispatcher.run_until_parked();
        }
        let state = platform.window(handle);
        let state = state.borrow();
        crate::tree::Tree::new(state.tree.as_ref().expect("an accessibility tree update"))
    };

    app.update(|cx| i18n::set_locale("ko", cx));
    platform.dispatcher.run_until_parked();
    let tree = draw();
    let ko_button = tree.find(Role::Button, "기본 언어");
    assert!(ko_button.raw().is_disabled());
    assert_eq!(ko_button.effective_language(), Some("ko"));
    assert_eq!(
        ko_button.raw().text_direction(),
        Some(accesskit::TextDirection::LeftToRight)
    );

    app.update(|cx| i18n::set_locale("ar", cx));
    platform.dispatcher.run_until_parked();
    let tree = draw();
    let ar_button = tree.find(Role::Button, "اللغة الرئيسية");
    assert!(ar_button.raw().is_disabled());
    assert_eq!(ar_button.effective_language(), Some("ar"));
    assert_eq!(
        ar_button.raw().text_direction(),
        Some(accesskit::TextDirection::RightToLeft)
    );

    let harness = Harness::start();
    pin_language(&harness, "ko");
    harness.app.update(|cx| {
        cx.set_global(OnboardingPreview {
            step: Some(Step::Final),
            state: State {
                microphone: Access::Authorized,
                system_audio: Access::Authorized,
                accessibility: Access::Authorized,
                enabled_calendars: 1,
                skipped_login: true,
                ..State::default()
            },
        })
    });
    harness.open(Route::Onboarding);
    let tree = harness.tree();
    assert!(
        tree.root()
            .items(Role::GenericContainer)
            .iter()
            .any(|node| node.raw().language() == Some("ko")),
        "{}",
        tree.outline()
    );
    assert_eq!(
        tree.find(Role::Button, "Anarlog 열기").effective_language(),
        Some("ko")
    );
    assert_eq!(
        tree.find(Role::Heading, "준비 완료").effective_language(),
        Some("ko")
    );
}

fn developers_view_tree(
    locale: &str,
    account: desktop_gpui::product::account::Account,
) -> (gpui::ApplicationHandle, crate::tree::Tree) {
    use desktop_gpui::{i18n, product::local::developers_view::DevelopersView, ui::theme::UiFonts};
    use gpui::{AppContext as _, Bounds, WindowBounds, WindowOptions, point, px, size};

    let platform = crate::platform::A11yPlatform::new();
    platform.dispatcher.allow_parking();
    let app = gpui::Application::with_platform(platform.clone())
        .with_assets(desktop_gpui::workspace::assets::Assets)
        .run_embedded(|_| {});
    app.update(|cx| {
        UiFonts::init(cx);
        cx.set_global(i18n::LocaleState::new(locale));
        cx.set_global(account);
    });
    let window = app.update(|cx| {
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                    point(px(0.), px(0.)),
                    size(px(800.), px(600.)),
                ))),
                focus: false,
                show: false,
                ..Default::default()
            },
            |_, cx| {
                let view = cx.new(DevelopersView::new);
                cx.new(|cx| i18n::LocalizedRoot::new(view, cx))
            },
        )
        .unwrap()
    });
    let handle: gpui::AnyWindowHandle = window.into();
    for _ in 0..2 {
        app.update(|cx| {
            cx.update_window(handle, |_, window, cx| window.draw(cx).clear(cx))
                .unwrap()
        });
        platform.dispatcher.run_until_parked();
    }
    let tree = {
        let state = platform.window(handle);
        let state = state.borrow();
        crate::tree::Tree::new(state.tree.as_ref().expect("an accessibility tree update"))
    };
    (app, tree)
}

#[test]
fn disabled_cloud_api_switch_preserves_disabled_state_and_language() {
    use desktop_gpui::{
        i18n,
        product::account::{Account, Claims, User},
    };
    use gpui::accesskit;

    let (app, tree) = developers_view_tree(
        "ko",
        Account {
            user: Some(User {
                id: "user-pro".into(),
                email: Some("pro@example.com".into()),
                created_at: None,
            }),
            claims: Some(Claims {
                entitlements: vec!["hyprnote_pro".into()],
                ..Claims::default()
            }),
            ..Account::default()
        },
    );

    let expected = app.update(|cx| i18n::t_resolved("Enable Cloud API & Connectors", cx));
    let switch = tree.find(Role::Switch, expected.text);
    assert!(
        switch.raw().is_disabled(),
        "pending Cloud API switch must preserve AccessKit disabled state:\n{}",
        tree.outline()
    );
    assert_eq!(switch.raw().language(), Some(expected.locale));
    assert_eq!(switch.effective_language(), Some(expected.locale));
    assert_eq!(
        switch.raw().text_direction(),
        Some(accesskit::TextDirection::LeftToRight)
    );
}

#[test]
fn signed_out_cloud_api_offers_sign_in_instead_of_loading_forever() {
    let (_app, tree) =
        developers_view_tree("en", desktop_gpui::product::account::Account::default());

    let sign_in = tree.try_find(Role::Button, "Sign in").unwrap_or_else(|| {
        panic!(
            "signed-out Cloud API must offer Sign in, not a spinner:\n{}",
            tree.outline()
        )
    });
    assert!(!sign_in.raw().is_disabled());
}

#[test]
fn toast_localized_action_keeps_its_own_language_over_english_fallback_title() {
    use desktop_gpui::{application::toasts, i18n, ui::theme::UiFonts};
    use gpui::{AppContext as _, Bounds, WindowBounds, WindowOptions, point, px, size};

    let platform = crate::platform::A11yPlatform::new();
    platform.dispatcher.allow_parking();
    let app = gpui::Application::with_platform(platform.clone())
        .with_assets(desktop_gpui::workspace::assets::Assets)
        .run_embedded(|_| {});
    let view = app.update(|cx| {
        UiFonts::init(cx);
        cx.set_global(i18n::LocaleState::new("ko"));
        toasts::install(cx)
    });
    app.update(|cx| {
        let (title, title_locale) =
            i18n::tf_resolved("Untranslated toast title for {0}", &[("0", "Acme")], cx);
        let view_label = i18n::t_resolved("View", cx);
        assert_eq!(title_locale, "en");
        assert_eq!(view_label.locale, "ko");
        toasts::show(
            toasts::Toast::info(title)
                .id("team-invitation:test")
                .locale(title_locale)
                .sticky()
                .localized_action(view_label, |_, _| {}),
            cx,
        );
    });
    let window = app.update(|cx| {
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                    point(px(0.), px(0.)),
                    size(px(800.), px(600.)),
                ))),
                focus: false,
                show: false,
                ..Default::default()
            },
            |_, cx| cx.new(|cx| i18n::LocalizedRoot::new(view.clone(), cx)),
        )
        .unwrap()
    });
    let handle: gpui::AnyWindowHandle = window.into();
    for _ in 0..2 {
        app.update(|cx| {
            cx.update_window(handle, |_, window, cx| window.draw(cx).clear(cx))
                .unwrap()
        });
        platform.dispatcher.run_until_parked();
    }
    let tree = {
        let state = platform.window(handle);
        let state = state.borrow();
        crate::tree::Tree::new(state.tree.as_ref().expect("an accessibility tree update"))
    };

    let status = tree.find(Role::Status, "Untranslated toast title for Acme");
    assert_eq!(status.raw().language(), Some("en"));
    let action = tree.find(Role::Button, "보기");
    assert_eq!(action.raw().language(), Some("ko"));
    assert_eq!(action.effective_language(), Some("ko"));
}

#[cfg(debug_assertions)]
fn launch_with_lock_setting(lock: desktop_runtime::Result<bool>) -> (Harness, crate::tree::Tree) {
    use desktop_gpui::{
        application::lock::StartupLock, platform::device_auth, workspace::StartupNoteList,
    };
    use desktop_runtime::{CancellationToken, LibraryQuery};

    struct Unanswered(std::sync::Mutex<Vec<futures::channel::oneshot::Sender<bool>>>);

    impl device_auth::DeviceAuth for Unanswered {
        fn available(&self) -> bool {
            true
        }

        fn authenticate(&self, _: &str) -> futures::channel::oneshot::Receiver<bool> {
            let (sender, receiver) = futures::channel::oneshot::channel();
            self.0.lock().unwrap().push(sender);
            receiver
        }
    }

    Harness::first_frame(move |runtime, cx| {
        cx.set_global(device_auth::Installed(std::sync::Arc::new(Unanswered(
            Default::default(),
        ))));
        cx.set_global(StartupLock::finished(lock));
        let notes = runtime
            .library(
                LibraryQuery {
                    limit: u32::MAX,
                    ..LibraryQuery::default()
                },
                CancellationToken::new(),
            )
            .unwrap();
        cx.set_global(StartupNoteList::finished(futures::executor::block_on(
            notes.receive(),
        )));
    })
}

#[cfg(debug_assertions)]
fn shows_a_note(app: &Harness, tree: &crate::tree::Tree) -> bool {
    let rows = futures::executor::block_on(
        app.runtime
            .read_rows(
                "SELECT title FROM sessions WHERE deleted_at IS NULL AND title <> ''".into(),
                vec![],
            )
            .unwrap()
            .receive(),
    )
    .unwrap();
    let titles = rows
        .iter()
        .filter_map(|row| row["title"].as_str())
        .collect::<Vec<_>>();
    assert!(titles.contains(&"Weekly product sync"));
    tree.all().iter().any(|node| {
        titles.iter().any(|title| {
            node.label().contains(title) || node.value().is_some_and(|value| value.contains(title))
        })
    })
}

#[cfg(debug_assertions)]
#[test]
fn the_first_frame_lists_the_notes_when_the_lock_is_off() {
    let (app, tree) = launch_with_lock_setting(Ok(false));
    assert!(shows_a_note(&app, &tree), "{}", tree.outline());
}

#[cfg(debug_assertions)]
#[test]
fn the_first_frame_shows_the_lock_screen_and_no_notes_when_the_lock_is_on() {
    let (app, tree) = launch_with_lock_setting(Ok(true));
    tree.find(Role::Heading, "Anarlog is Locked");
    assert!(tree.root().try_find(Role::List, "Timeline").is_none());
    assert!(!shows_a_note(&app, &tree), "{}", tree.outline());
}

#[cfg(debug_assertions)]
#[test]
fn an_unread_lock_setting_keeps_the_first_frame_blank() {
    let (app, tree) =
        launch_with_lock_setting(Err(desktop_runtime::ServiceError::Failed("unread".into())));
    assert!(tree.root().try_find(Role::List, "Timeline").is_none());
    assert!(!shows_a_note(&app, &tree), "{}", tree.outline());
    app.settle();
    assert!(shows_a_note(&app, &app.tree()), "{}", app.tree().outline());
}

#[cfg(debug_assertions)]
#[test]
fn a_library_that_fails_to_open_says_why() {
    let app = Harness::unopenable();
    app.until("the library error", |tree| {
        tree.all()
            .into_iter()
            .any(|node| node.label().starts_with("Couldn't open your notes: "))
            .then_some(())
    });
    app.settle();
    let message = "Couldn't open your notes: Something went wrong. Restart Anarlog to try again.";
    let tree = app.tree();
    assert_eq!(alerts(&tree), [(message.into(), Some("en".into()))]);
    tree.find(Role::Button, "Retry");
}

#[test]
fn record_points_to_the_library_error_home_keeps_showing() {
    let app = Harness::unopenable();
    let message = "Couldn't open your notes: Something went wrong. Restart Anarlog to try again.";
    app.until("the library error", |tree| {
        tree.try_find(Role::Alert, message).map(|_| ())
    });
    let tree = app.tree();
    assert!(
        tree.try_find(Role::Button, "Dismiss").is_none(),
        "Home explains it itself, not in a notice that goes away:\n{}",
        tree.outline()
    );

    app.press(tree.find(Role::Button, "Record").id);
    let tree = app.tree();
    assert_eq!(alerts(&tree).len(), 1);
    assert_eq!(tree.focused().label(), message);
    app.keys(&["tab"]);
    assert_eq!(app.tree().focused().label(), "Retry");
    app.keys(&["secondary-n"]);
    assert_eq!(app.tree().focused().label(), message);

    app.open(Route::Calendar);
    assert!(alerts(&app.tree()).iter().all(|(text, _)| text != message));
    app.keys(&["secondary-n"]);
    let tree = app.tree();
    tree.find(Role::Alert, message);
    tree.find(Role::Button, "Retry");
    app.open(Route::Home);
    assert_eq!(alerts(&app.tree()).len(), 1, "the notice gives way to Home");
}

fn alerts(tree: &crate::tree::Tree) -> Vec<(String, Option<String>)> {
    tree.root()
        .items(Role::Alert)
        .iter()
        .map(|alert| {
            (
                alert.label().to_owned(),
                alert.effective_language().map(str::to_owned),
            )
        })
        .collect()
}

#[test]
fn a_library_another_copy_has_open_is_explained_without_raw_errors() {
    let app = Harness::in_use("ko");
    let message = (
        "다른 Anarlog가 노트를 사용하고 있어요. 그 앱을 닫은 후 Anarlog를 다시 여세요.".to_owned(),
        Some("ko".to_owned()),
    );
    app.until("the explanation", |tree| {
        alerts(tree).contains(&message).then_some(())
    });
    for (route, most) in [
        (Route::Home, 1),
        (Route::settings("app"), 2),
        (Route::Automations, 1),
    ] {
        app.open(route.clone());
        let shown = alerts(&app.tree());
        assert!(shown.len() <= most, "{route:?}: {shown:?}");
        assert!(
            shown.iter().all(|alert| *alert == message),
            "{route:?}: {shown:?}"
        );
    }
}

#[cfg(debug_assertions)]
#[test]
fn a_meeting_failure_with_an_open_library_keeps_its_own_notice() {
    let (app, release) = Harness::held_startup();
    release
        .send(Err(desktop_runtime::ServiceError::Failed(
            "no audio device".into(),
        )))
        .unwrap();
    app.until("the meeting failure", |tree| {
        tree.try_find(Role::Alert, "Meeting startup failed: no audio device")
            .and(tree.try_find(Role::Button, "Retry"))
            .map(|_| ())
    });
}

#[test]
fn calendar_and_templates_say_why_the_library_did_not_open() {
    for (app, locale, message) in [
        (
            Harness::unopenable(),
            "en",
            "Couldn't open your notes: Something went wrong. Restart Anarlog to try again.",
        ),
        (
            Harness::in_use("ko"),
            "ko",
            "다른 Anarlog가 노트를 사용하고 있어요. 그 앱을 닫은 후 Anarlog를 다시 여세요.",
        ),
    ] {
        for route in [Route::Calendar, Route::Templates] {
            app.open(route.clone());
            for width in [910., 500.] {
                resize(&app, width, 600.);
                let shown: Vec<_> = app
                    .tree()
                    .root()
                    .items(Role::Status)
                    .iter()
                    .map(|status| {
                        (
                            status.label().to_owned(),
                            status.effective_language().map(str::to_owned),
                        )
                    })
                    .collect();
                assert_eq!(
                    shown,
                    [(message.to_owned(), Some(locale.to_owned()))],
                    "{route:?} at {width}"
                );
            }
        }
    }
}

#[test]
fn folders_are_not_called_empty_when_the_library_did_not_open() {
    let called_empty = |app: &Harness| {
        let empty = app
            .app
            .update(|cx| desktop_gpui::i18n::t("No folders yet", cx));
        app.tree()
            .all()
            .iter()
            .any(|node| node.value() == Some(empty))
    };
    let healthy = Harness::start_with_fixtures(false);
    healthy.open(Route::Folders);
    assert!(called_empty(&healthy), "{}", healthy.tree().outline());
    for (app, locale, message) in [
        (
            Harness::unopenable(),
            "en",
            "Couldn't open your notes: Something went wrong. Restart Anarlog to try again.",
        ),
        (
            Harness::in_use("ko"),
            "ko",
            "다른 Anarlog가 노트를 사용하고 있어요. 그 앱을 닫은 후 Anarlog를 다시 여세요.",
        ),
    ] {
        app.open(Route::Folders);
        for width in [910., 500.] {
            resize(&app, width, 600.);
            let tree = app.tree();
            let shown: Vec<_> = tree
                .root()
                .items(Role::Status)
                .iter()
                .map(|status| (status.label(), status.effective_language()))
                .collect();
            assert_eq!(shown, [(message, Some(locale))], "at {width}");
            assert!(!called_empty(&app), "at {width}:\n{}", tree.outline());
        }
    }
}

#[test]
fn calendar_and_templates_failures_with_an_open_library_do_not_blame_the_library() {
    let app = Harness::start();
    run_sql(
        &app,
        "ALTER TABLE events RENAME TO events_away;
         ALTER TABLE calendars RENAME TO calendars_away;
         ALTER TABLE templates RENAME TO templates_away;",
    );
    for route in [Route::Calendar, Route::Templates] {
        app.open(route.clone());
        let tree = app.tree();
        assert!(
            !tree
                .root()
                .items(Role::Status)
                .iter()
                .any(|status| status.label().starts_with("Couldn't open your notes")),
            "{route:?}:\n{}",
            tree.outline()
        );
    }
}

#[test]
fn allow_notifications_shows_the_disabled_flag_inverted() {
    let app = Harness::start();
    app.open(Route::Settings("notifications".into()));
    let allow = app.tree().find(Role::Switch, "Allow notifications").id;
    assert_eq!(
        app.tree()
            .find(Role::Switch, "Allow notifications")
            .toggled(),
        Some(gpui::Toggled::True)
    );

    app.press(allow);
    let preferences =
        futures::executor::block_on(desktop_gpui::meeting::config::preferences(&app.runtime))
            .unwrap();
    assert_eq!(
        preferences.value("notification_disabled"),
        &serde_json::Value::Bool(true)
    );
    assert_eq!(
        app.tree()
            .find(Role::Switch, "Allow notifications")
            .toggled(),
        Some(gpui::Toggled::False)
    );
}

#[cfg(target_os = "linux")]
fn decorate(
    app: &Harness,
    decorations: gpui::Decorations,
    layout: gpui::WindowButtonLayout,
    controls: gpui::WindowControls,
) {
    app.platform.button_layout.set(Some(layout));
    let state = app.platform.window(app.window.into());
    let mut state = state.borrow_mut();
    state.decorations = decorations;
    state.controls = controls;
}

#[cfg(target_os = "linux")]
fn title_row(app: &Harness) -> Vec<String> {
    app.tree()
        .root()
        .items(Role::Button)
        .into_iter()
        .filter(|button| button.raw().bounds().is_some_and(|bounds| bounds.y1 <= 40.))
        .map(|button| button.label().to_owned())
        .filter(|label| ["Minimize", "Maximize", "Close", "Show sidebar"].contains(&label.as_str()))
        .collect()
}

#[cfg(target_os = "linux")]
#[test]
fn client_drawn_window_buttons_follow_the_desktop_layout_and_supported_controls() {
    use gpui::{Decorations, WindowButtonLayout, WindowControls};

    let app = Harness::start();
    let client = Decorations::Client {
        tiling: Default::default(),
    };
    let all = WindowControls::default();
    let cases = [
        (
            WindowButtonLayout::parse("appmenu:close").unwrap(),
            all,
            vec!["Close"],
        ),
        (
            WindowButtonLayout::parse("close,minimize,maximize:").unwrap(),
            all,
            vec!["Close", "Minimize", "Maximize"],
        ),
        (
            WindowButtonLayout::linux_default(),
            all,
            vec!["Minimize", "Maximize", "Close"],
        ),
        (
            WindowButtonLayout::linux_default(),
            WindowControls {
                minimize: false,
                maximize: false,
                ..all
            },
            vec!["Close"],
        ),
    ];
    for (layout, controls, expected) in cases {
        decorate(&app, client, layout, controls);
        assert_eq!(title_row(&app), expected, "{layout:?} with {controls:?}");
        let tree = app.tree();
        let bounds = |name| tree.find(Role::Button, name).raw().bounds().unwrap();
        let sidebar = bounds("Show sidebar");
        assert!(sidebar.y0 >= 32.);
        let mut previous = None;
        for name in expected {
            let control = bounds(name);
            assert_eq!((control.y0, control.y1, control.width()), (0., 32., 46.));
            assert_eq!(control.x0 < 200., layout.left[0].is_some());
            if let Some(edge) = previous {
                assert_eq!(control.x0, edge);
            }
            previous = Some(control.x1);
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_desktop_drawn_title_bar_leaves_window_buttons_and_dragging_to_the_desktop() {
    use gpui::{Decorations, MouseButton, WindowButtonLayout, WindowControls};

    let app = Harness::start();
    let gnome = WindowButtonLayout::parse("appmenu:close").unwrap();
    let press = |position, button| {
        app.pointer([
            gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                button,
                position,
                modifiers: gpui::Modifiers::default(),
                click_count: 1,
                first_mouse: false,
            }),
            gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
                button,
                position,
                modifiers: gpui::Modifiers::default(),
                click_count: 1,
            }),
        ])
    };
    let window = app.platform.window(app.window.into());

    decorate(&app, Decorations::Server, gnome, WindowControls::default());
    assert_eq!(title_row(&app), ["Show sidebar"]);
    let toggle = app
        .tree()
        .find(Role::Button, "Show sidebar")
        .raw()
        .bounds()
        .unwrap();
    let beside_toggle = gpui::point(gpui::px(toggle.x1 as f32 + 24.), gpui::px(20.));
    press(beside_toggle, MouseButton::Left);
    press(beside_toggle, MouseButton::Right);
    assert_eq!(window.borrow().moves, 0);
    assert_eq!(window.borrow().window_menu, None);

    decorate(
        &app,
        Decorations::Client {
            tiling: Default::default(),
        },
        gnome,
        WindowControls::default(),
    );
    assert_eq!(title_row(&app), ["Close"]);
    let shifted = app
        .tree()
        .find(Role::Button, "Show sidebar")
        .raw()
        .bounds()
        .unwrap();
    assert_eq!(shifted.y0 - toggle.y0, 32.);
    press(beside_toggle, MouseButton::Left);
    assert_eq!(window.borrow().moves, 1);
    press(beside_toggle, MouseButton::Right);
    assert_eq!(window.borrow().window_menu, Some(beside_toggle));
    decorate(
        &app,
        Decorations::Client {
            tiling: Default::default(),
        },
        WindowButtonLayout::linux_default(),
        WindowControls::default(),
    );
    app.double_click(beside_toggle);
    assert!(window.borrow().maximized);
    let restore = app
        .tree()
        .find(Role::Button, "Restore")
        .raw()
        .bounds()
        .unwrap();
    app.click(center(restore));
    assert!(!window.borrow().maximized);
    assert_eq!(
        app.tree().find(Role::Button, "Maximize").raw().bounds(),
        Some(restore)
    );

    decorate(
        &app,
        Decorations::Client {
            tiling: Default::default(),
        },
        WindowButtonLayout::parse(":").unwrap(),
        WindowControls::default(),
    );
    assert!(title_row(&app).is_empty());
    let moves = window.borrow().moves;
    press(beside_toggle, MouseButton::Left);
    assert_eq!(window.borrow().moves, moves + 1);
    app.double_click(beside_toggle);
    assert!(window.borrow().maximized);
}

#[cfg(target_os = "linux")]
#[test]
fn linux_drops_the_app_menus_but_keeps_their_shortcuts_and_help_links() {
    use gpui::{Decorations, WindowButtonLayout, WindowControls};

    let _capture_lock = futures::executor::block_on(CAPTURE_TEST_LOCK.lock());
    let app = Harness::start();
    pin_language(&app, "en");
    decorate(
        &app,
        Decorations::Server,
        WindowButtonLayout::parse("appmenu:close").unwrap(),
        WindowControls::default(),
    );
    let tree = app.tree();
    for menu in ["File", "Edit", "View", "Help"] {
        assert!(
            tree.try_find(Role::Button, menu).is_none(),
            "{menu}: {}",
            tree.outline()
        );
    }
    app.keys(&["alt-f"]);
    assert!(app.tree().try_find(Role::Menu, "File").is_none());

    app.keys(&["ctrl-\\"]);
    app.tree().find(Role::Button, "Hide sidebar");
    app.keys(&["ctrl-\\"]);
    app.tree().find(Role::Button, "Show sidebar");
    app.keys(&["ctrl-n"]);
    assert!(matches!(current_route(&app), Route::Session(_)));
    app.keys(&["ctrl-,"]);
    assert_eq!(current_route(&app), Route::settings("app"));

    let back = app
        .tree()
        .find(Role::Button, "Go home")
        .raw()
        .bounds()
        .unwrap();
    assert!(back.y0 < 40., "{back:?}");

    app.app.update(|cx| {
        app.window
            .update(cx, |_, window, cx| {
                window.resize(gpui::size(gpui::px(910.), gpui::px(1600.)));
                window.bounds_changed(cx);
            })
            .unwrap()
    });
    app.settle();
    for (row, url) in [
        ("Documentation", "https://docs.anarlog.so"),
        ("Report a Bug", "https://anarlog.so/discord"),
        ("Suggest a Feature", "https://anarlog.so/discord"),
    ] {
        app.press(
            app.tree()
                .find(Role::Group, row)
                .find(Role::Button, "Open")
                .id,
        );
        assert_eq!(
            app.platform.opened_urls.borrow().last().map(String::as_str),
            Some(url),
            "{row}"
        );
    }

    let quits = std::rc::Rc::new(std::cell::Cell::new(0));
    app.app.update(|cx| {
        let quits = quits.clone();
        cx.on_action(move |_: &desktop_gpui::native_events::Quit, _| quits.set(quits.get() + 1));
    });
    app.press(
        app.tree()
            .find(Role::Group, "Quit Anarlog")
            .find(Role::Button, "Quit")
            .id,
    );
    assert_eq!(quits.get(), 1);
}

#[test]
fn upcoming_shows_personal_events_again_as_soon_as_the_meetings_filter_is_turned_off() {
    let app = Harness::start();
    futures::executor::block_on(
        app.runtime
            .submit(|services| async move {
                services
                    .executor
                    .execute(
                        r#"INSERT INTO events (id, calendar_id, title, started_at, ended_at, provider, participants_json)
                         VALUES ('evt-flight', 'cal-work', 'Flight to Osaka',
                            strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+1 day'),
                            strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+1 day', '+2 hours'), 'apple', NULL),
                         ('evt-vendor', 'cal-work', 'Vendor call',
                            strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+1 day', '+3 hours'),
                            strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+1 day', '+4 hours'), 'apple',
                            '[{"name":"Sam Lee","email":"sam@vendor.example"}]')"#
                            .into(),
                        vec![],
                    )
                    .await
                    .map_err(|error| desktop_runtime::ServiceError::Failed(error.to_string().into()))
            })
            .unwrap()
            .receive(),
    )
    .unwrap();
    let upcoming = |tree: &crate::tree::Tree| {
        tree.try_find(Role::List, "Upcoming").map(|list| {
            list.items(Role::Button)
                .iter()
                .map(|item| item.label().to_owned())
                .collect::<Vec<_>>()
        })
    };
    let shown =
        |labels: &[String], title: &str| labels.iter().any(|label| label.starts_with(title));
    let labels = app.until("Upcoming meetings", |tree| {
        upcoming(tree).filter(|labels| shown(labels, "Vendor call, "))
    });
    assert!(!shown(&labels, "Flight to Osaka, "), "{labels:?}");

    app.open(Route::Settings("meetings".into()));
    app.press(
        app.tree()
            .find(Role::Switch, "Show only meetings in Upcoming")
            .id,
    );
    app.press(app.tree().find(Role::Button, "Go home").id);
    app.until("the personal event back in Upcoming", |tree| {
        upcoming(tree).filter(|labels| {
            shown(labels, "Flight to Osaka, ") && shown(labels, "Partner check-in, ")
        })
    });
}

#[test]
fn template_fields_use_the_app_language_and_are_read_only_without_pro() {
    use desktop_gpui::product::account::{self, Account, Claims, User};
    use gpui::accesskit::Action;

    let app = Harness::start();
    pin_language(&app, "de");
    app.open(Route::Templates);
    let set_plan = |pro: bool| {
        app.app.update(|cx| {
            account::set(
                Account {
                    user: Some(User {
                        id: "user".into(),
                        email: None,
                        created_at: None,
                    }),
                    claims: Some(Claims {
                        entitlements: pro.then(|| "hyprnote_pro".into()).into_iter().collect(),
                        ..Claims::default()
                    }),
                    ..Account::default()
                },
                cx,
            )
        });
        app.settle();
    };
    for pro in [false, true] {
        set_plan(pro);
        let edits = |role: Role, label: &str| {
            let tree = app.tree();
            let field = tree.find(role, label);
            assert_eq!(field.effective_language(), Some("de"), "{label}");
            assert_eq!(field.raw().is_read_only(), !pro, "{label}");
            let before = field.value().map(str::to_owned);
            app.set_value(field.id, "Entscheidungen");
            assert_eq!(
                app.tree().find(role, label).value() != before.as_deref(),
                pro
            );
        };

        app.press(app.tree().find(Role::Button, "Weekly team sync").id);
        edits(Role::TextInput, "Titel von Abschnitt 1");
        edits(Role::MultilineTextInput, "Inhalt von Abschnitt 1");
        let tree = app.tree();
        for label in ["Icon der Vorlage auswählen", "Product entfernen", "Add tag"] {
            let button = tree.find(Role::Button, label).raw();
            assert_eq!(button.is_disabled(), !pro, "{label}");
            assert_eq!(button.supports_action(Action::Click), pro, "{label}");
        }
        assert!(!tree.find(Role::Button, "Vorlagenaktionen").disabled());

        app.press(tree.find(Role::Button, "Auto").id);
        edits(
            Role::MultilineTextInput,
            "Format der automatischen Zusammenfassung",
        );
        assert_eq!(app.tree().find(Role::Button, "Speichern").disabled(), !pro);
    }

    app.press(app.tree().find(Role::Button, "Weekly team sync").id);
    app.press(
        app.tree()
            .find(Role::Button, "Icon der Vorlage auswählen")
            .id,
    );
    app.tree().find(Role::Button, "Eigene Farbe auswählen");
    set_plan(false);
    let tree = app.tree();
    assert!(
        tree.try_find(Role::Button, "Eigene Farbe auswählen")
            .is_none()
    );
    set_plan(true);
    app.press(app.tree().find(Role::Button, "Add tag").id);
    app.set_value(app.tree().find(Role::TextInput, "Add tag").id, "Kunde");
    set_plan(false);
    let tree = app.tree();
    assert!(tree.try_find(Role::TextInput, "Add tag").is_none());
    assert!(tree.find(Role::Button, "Kunde entfernen").disabled());
}

#[test]
fn templates_are_edited_from_the_keyboard_only_with_pro() {
    use desktop_gpui::product::account::{self, Account, Claims, User};

    let app = Harness::start();
    app.open(Route::Templates);
    app.press(app.tree().find(Role::Button, "Weekly team sync").id);
    let focus = |label: &str| app.focus(app.tree().find(Role::Button, label).id);
    let press = |keys: &[&'static str]| {
        for key in keys {
            app.key_press(key);
        }
        let tree = app.tree();
        let node = tree.focused();
        (node.role(), node.label().to_owned())
    };
    let button = |label: &str| (Role::Button, label.to_owned());

    focus("Share");
    assert_eq!(press(&["shift-tab"]).0, Role::Button, "the title is Pro");
    assert_ne!(press(&[]), button("Choose template icon"));

    app.app.update(|cx| {
        account::set(
            Account {
                user: Some(User {
                    id: "user-pro".into(),
                    email: None,
                    created_at: None,
                }),
                claims: Some(Claims {
                    entitlements: vec!["hyprnote_pro".into()],
                    ..Claims::default()
                }),
                ..Account::default()
            },
            cx,
        )
    });
    app.settle();
    focus("Share");
    assert_eq!(press(&["shift-tab"]).0, Role::TextInput);
    assert_eq!(press(&["shift-tab"]), button("Choose template icon"));

    assert_eq!(press(&["enter"]).0, Role::TextInput);
    assert_eq!(
        press(&["down", "right", "down", "left"]),
        (Role::ListBoxOption, "clipboard check".into())
    );
    assert_eq!(press(&["enter"]), button("Choose template icon"));
    assert_eq!(press(&["enter", "tab"]).0, Role::ListBoxOption);
    assert_eq!(press(&["tab"]), button("Choose template icon"));

    focus("Section 1 actions");
    assert_eq!(press(&["enter"]).0, Role::Menu);
    assert_eq!(press(&["down"]), (Role::MenuItem, "Insert above".into()));
    assert_eq!(press(&["escape"]), button("Section 1 actions"));
    assert_eq!(
        press(&["enter", "down", "down", "down", "enter"]),
        button("Section 2 actions"),
        "Move down skips the disabled Move up and focus follows the section"
    );
    let last = app
        .tree()
        .all()
        .iter()
        .filter(|node| node.role() == Role::Button && node.label().ends_with(" actions"))
        .filter(|node| node.label().starts_with("Section "))
        .count();
    focus(&format!("Section {last} actions"));
    assert_eq!(
        press(&["enter", "up", "enter"]),
        button(&format!("Section {} actions", last - 1))
    );
    focus("Share");
    let template = || {
        app.tree()
            .find(Role::TextInput, "Enter template title")
            .value()
            .map(str::to_owned)
    };
    let shared = template();
    press(&["enter", "alt-down"]);
    assert_eq!(template(), shared, "Share keeps its template");
    press(&["escape", "alt-down"]);
    assert_ne!(template(), shared);
    assert_eq!(current_route(&app), Route::Templates);
}

#[test]
fn a_template_that_cannot_be_saved_stays_open_until_it_is_saved_or_discarded() {
    use desktop_gpui::{
        i18n,
        product::account::{self, Account, Claims, User},
    };
    use gpui::accesskit::NodeId;

    const UNSAVED: &str =
        "What you typed isn't saved yet. Copy and paste it somewhere else before closing Anarlog.";

    let app = Harness::start();
    let set_plan = |pro: bool| {
        app.app.update(|cx| {
            account::set(
                Account {
                    user: Some(User {
                        id: "user".into(),
                        email: None,
                        created_at: None,
                    }),
                    claims: Some(Claims {
                        entitlements: pro.then(|| "hyprnote_pro".into()).into_iter().collect(),
                        ..Claims::default()
                    }),
                    ..Account::default()
                },
                cx,
            )
        });
        app.settle();
    };
    let title = |tree: &crate::tree::Tree| {
        tree.try_find(Role::TextInput, "Enter template title")
            .and_then(|field| field.value().map(str::to_owned))
    };
    let type_title = |text: &str| {
        let field = app.tree().find(Role::TextInput, "Enter template title").id;
        app.set_value(field, text);
    };
    let unsaved = |text: &str| {
        app.until("the unsaved template", |tree| {
            let notice = tree.all().into_iter().any(|node| {
                node.role() == Role::Status && node.label().ends_with(&*i18n::t_for("en", UNSAVED))
            });
            (notice && title(tree).as_deref() == Some(text)).then_some(())
        })
    };
    let refused_quit = |previous: Option<NodeId>| {
        app.app.update(|cx| {
            app.window
                .update(cx, |root, _, cx| root.request_quit(cx))
                .unwrap()
        });
        let alert = app.until("the refused quit", |tree| {
            tree.root()
                .items(Role::Alert)
                .into_iter()
                .find(|alert| {
                    alert.label().starts_with("Quit paused: ") && Some(alert.id) != previous
                })
                .map(|alert| alert.id)
        });
        assert!(!app.platform.quit.get());
        alert
    };

    set_plan(true);
    app.open(Route::Templates);
    app.press(app.tree().find(Role::Button, "Weekly team sync").id);
    run_sql(
        &app,
        "CREATE TRIGGER fail_template BEFORE UPDATE ON templates
         BEGIN SELECT RAISE(ABORT, 'no such column'); END;",
    );
    type_title("Kept draft");
    app.press(app.tree().find(Role::Button, "Auto").id);
    unsaved("Kept draft");
    run_sql(&app, "DROP TRIGGER fail_template;");
    app.press(app.tree().find(Role::Button, "Auto").id);
    app.until("the saved template to close", |tree| {
        title(tree).is_none().then_some(())
    });

    app.press(app.tree().find(Role::Button, "Kept draft").id);
    run_sql(
        &app,
        "CREATE TRIGGER fail_template BEFORE UPDATE ON templates
         BEGIN SELECT RAISE(ABORT, 'no such column'); END;",
    );
    type_title("Newer draft");
    unsaved("Newer draft");
    run_sql(
        &app,
        "CREATE TRIGGER keep_template BEFORE DELETE ON templates
         BEGIN SELECT RAISE(ABORT, 'no such column'); END;",
    );
    app.press(app.tree().find(Role::Button, "Template actions").id);
    app.press(app.tree().find(Role::MenuItem, "Delete").id);
    app.until("the refused deletion", |tree| {
        tree.all()
            .into_iter()
            .any(|node| node.label().starts_with("Could not update templates: "))
            .then_some(())
    });
    unsaved("Newer draft");
    run_sql(&app, "DROP TRIGGER keep_template;");
    run_sql(&app, "DELETE FROM templates WHERE id = 't-1-sync'");
    app.until("the template to leave the list", |tree| {
        tree.try_find(Role::Button, "Kept draft")
            .is_none()
            .then_some(())
    });
    assert!(app.tree().try_find(Role::Button, "Share").is_none());
    app.open(Route::Home);
    let first = refused_quit(None);
    assert_eq!(current_route(&app), Route::Templates);
    unsaved("Newer draft");
    set_plan(false);
    app.press(app.tree().find(Role::Button, "Copy").id);
    let copied = app
        .app
        .update(|cx| cx.read_from_clipboard())
        .and_then(|item| item.text())
        .unwrap();
    assert!(
        copied.starts_with(
            "Newer draft\n\nStatus, decisions and owners for the weekly team sync.\n\n\
             Engineering, Product\n\nHighlights\n\nSummarize the most important updates"
        ),
        "{copied}"
    );
    app.focus(app.tree().find(Role::Button, "Discard").id);
    refused_quit(Some(first));
    assert_eq!(app.tree().focused().label(), "Discard");
    unsaved("Newer draft");

    app.app.update(|cx| i18n::set_locale("ko", cx));
    let notice = i18n::t_for("ko", UNSAVED);
    app.until("the notice in Korean", |tree| {
        tree.all()
            .into_iter()
            .any(|node| node.role() == Role::Status && node.label().ends_with(&*notice))
            .then_some(())
    });
    app.focus(
        app.tree()
            .find(Role::Button, &i18n::t_for("ko", "Discard"))
            .id,
    );
    app.key_press("enter");
    assert!(!app.tree().outline().contains("Newer draft"));
    app.app.update(|cx| {
        app.window
            .update(cx, |root, _, cx| root.request_quit(cx))
            .unwrap()
    });
    let closed = std::future::poll_fn(|_| {
        if app.platform.quit.get() {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    });
    let tokio = tokio::runtime::Runtime::new().unwrap();
    let _entered = tokio.enter();
    app.app
        .update(|cx| cx.foreground_executor().clone())
        .block_test(tokio::time::timeout(
            std::time::Duration::from_secs(10),
            closed,
        ))
        .expect("the quit closes the app");
}

fn open_templates_with_pro(app: &Harness) {
    use desktop_gpui::product::account::{self, Account, Claims, User};

    app.app.update(|cx| {
        account::set(
            Account {
                user: Some(User {
                    id: "user".into(),
                    email: None,
                    created_at: None,
                }),
                claims: Some(Claims {
                    entitlements: vec!["hyprnote_pro".into()],
                    ..Claims::default()
                }),
                ..Account::default()
            },
            cx,
        )
    });
    app.open(Route::Templates);
}

fn hold_saves(app: &Harness) -> impl FnOnce() {
    let (held, holding) = futures::channel::oneshot::channel();
    let (release, released) = futures::channel::oneshot::channel::<()>();
    let lock = app
        .runtime
        .submit(move |services| async move {
            let failed = |error: sqlx::Error| {
                desktop_runtime::ServiceError::Failed(error.to_string().into())
            };
            let lock = services
                .db
                .pool()
                .begin_with("BEGIN IMMEDIATE")
                .await
                .map_err(failed)?;
            held.send(()).unwrap();
            released.await.unwrap();
            lock.rollback().await.map_err(failed)
        })
        .unwrap();
    futures::executor::block_on(holding).unwrap();
    move || {
        release.send(()).unwrap();
        futures::executor::block_on(lock.receive()).unwrap();
        let saved = app.runtime.submit(|_| async { Ok(()) }).unwrap();
        futures::executor::block_on(saved.receive()).unwrap();
        app.platform.dispatcher.run_until_parked();
    }
}

#[test]
fn switching_templates_offers_no_field_until_the_last_one_is_saved() {
    use desktop_gpui::i18n;

    let app = Harness::start();
    app.app.update(|cx| i18n::set_locale("ko", cx));
    open_templates_with_pro(&app);
    app.press(app.tree().find(Role::Button, "Weekly team sync").id);
    let label = i18n::t_for("ko", "Enter template title");
    let field = app.tree().find(Role::TextInput, &label).id;
    app.set_value(field, "Draft ");
    let release = hold_saves(&app);
    app.focus(field);
    app.keys(&["end"]);
    app.compose(Some("초안"));

    let saving = format!("Draft 초안, {}", i18n::t_for("ko", "Saving..."));
    for next in ["Customer discovery", "Interview debrief"] {
        app.press(app.tree().find(Role::Button, next).id);
        let tree = app.tree();
        let status = tree.find(Role::Status, &saving);
        assert_eq!(status.effective_language(), Some("ko"));
        assert_eq!(tree.find(Role::Button, next).selected(), Some(true));
        assert!(tree.try_find(Role::TextInput, &label).is_none());
        app.keys(&["x"]);
    }
    release();
    app.until("the picked template", |tree| {
        (tree.try_find(Role::TextInput, &label)?.value() == Some("Interview debrief")).then_some(())
    });
    app.until("the saved title in the list", |tree| {
        tree.try_find(Role::Button, "Draft 초안").map(|_| ())
    });
}

#[test]
fn a_template_keeps_its_field_when_a_save_finishes_during_a_newer_edit() {
    const TITLE: &str = "Enter template title";

    for switched in [false, true] {
        let app = Harness::start();
        open_templates_with_pro(&app);
        let title = |value: &str| {
            let tree = app.tree();
            let field = tree.find(Role::TextInput, TITLE);
            assert_eq!(field.value(), Some(value), "switched: {switched}");
            assert_eq!(tree.focused().id, field.id, "switched: {switched}");
        };
        let edit = || {
            app.focus(app.tree().find(Role::TextInput, TITLE).id);
            app.keys(&["end"]);
        };
        app.press(app.tree().find(Role::Button, "Weekly team sync").id);
        edit();
        let release = hold_saves(&app);
        app.keys(&["a"]);
        if switched {
            app.press(app.tree().find(Role::Button, "Customer discovery").id);
            assert!(app.tree().try_find(Role::TextInput, TITLE).is_none());
            app.press(app.tree().find(Role::Button, "Weekly team sync").id);
            edit();
        }
        app.keys_without_waiting(&["b"]);
        release();
        title("Weekly team syncab");
        app.app
            .update(|cx| cx.write_to_clipboard(gpui::ClipboardItem::new_string(" pasted".into())));
        app.keys_without_waiting(&["c", "secondary-v"]);
        title("Weekly team syncabc pasted");

        let saved = app.until("the saved title in the list", |tree| {
            tree.try_find(Role::Button, "Weekly team syncabc pasted")
                .map(|button| button.id)
        });
        title("Weekly team syncabc pasted");
        app.press(app.tree().find(Role::Button, "Customer discovery").id);
        app.press(saved);
        assert_eq!(
            app.tree().find(Role::TextInput, TITLE).value(),
            Some("Weekly team syncabc pasted")
        );
    }
}

#[test]
fn deleting_another_template_keeps_the_unsaved_one_open_after_it_saves() {
    const TITLE: &str = "Enter template title";

    let app = Harness::start();
    open_templates_with_pro(&app);
    app.press(app.tree().find(Role::Button, "Interview debrief").id);
    run_sql(
        &app,
        "CREATE TRIGGER fail_template BEFORE UPDATE ON templates
         BEGIN SELECT RAISE(ABORT, 'no such column'); END;",
    );
    app.set_value(app.tree().find(Role::TextInput, TITLE).id, "Draft");
    app.until("the failed save", |tree| {
        tree.try_find(Role::Button, "Discard").map(|_| ())
    });
    let row = app.tree().find(Role::Button, "1:1").raw().bounds().unwrap();
    app.right_click(gpui::point(
        gpui::px(row.x0 as f32 + 20.),
        gpui::px(row.y0 as f32 + 6.),
    ));
    let delete = app.until("the menu", |tree| {
        tree.try_find(Role::MenuItem, "Delete").map(|item| item.id)
    });
    app.press(delete);
    app.until("the deletion", |tree| {
        tree.try_find(Role::Button, "1:1").is_none().then_some(())
    });
    app.press(app.tree().find(Role::Button, "Discard").id);
    let title = app.tree().find(Role::TextInput, TITLE).id;
    assert_eq!(
        app.tree().find(Role::TextInput, TITLE).value(),
        Some("Interview debrief")
    );
    run_sql(&app, "DROP TRIGGER fail_template;");
    app.set_value(title, "Saved");
    app.until("the saved title in the list", |tree| {
        tree.try_find(Role::Button, "Saved").map(|_| ())
    });
    assert_eq!(
        app.tree().find(Role::TextInput, TITLE).value(),
        Some("Saved")
    );
}

#[test]
fn copy_and_discard_act_only_on_the_template_draft_they_were_shown_for() {
    const TITLE: &str = "Enter template title";
    const REFUSE: &str = "CREATE TRIGGER fail_template BEFORE UPDATE ON templates
         BEGIN SELECT RAISE(ABORT, 'no such column'); END;";
    const ALLOW: &str = "DROP TRIGGER fail_template;";

    let app = Harness::start();
    open_templates_with_pro(&app);
    let title = |value: &str| {
        assert_eq!(app.tree().find(Role::TextInput, TITLE).value(), Some(value));
    };
    let set_title = |value: &str| app.set_value(app.tree().find(Role::TextInput, TITLE).id, value);
    let shown = || {
        app.until("the failed save", |tree| {
            let discard = tree.try_find(Role::Button, "Discard")?;
            (!discard.disabled()).then(|| [tree.find(Role::Button, "Copy").id, discard.id])
        })
    };
    let ignored = |old: [gpui::accesskit::NodeId; 2], value: &str| {
        app.app
            .update(|cx| cx.write_to_clipboard(gpui::ClipboardItem::new_string("Mine".into())));
        for button in old {
            app.press(button);
            title(value);
        }
        let copied = app.app.update(|cx| cx.read_from_clipboard());
        assert_eq!(copied.unwrap().text().as_deref(), Some("Mine"));
        assert!(!app.tree().outline().contains("Draft copied to clipboard"));
    };
    let saved = |value: &str| {
        app.until("the saved title in the list", |tree| {
            let listed = tree.try_find(Role::Button, value).is_some();
            (listed && tree.try_find(Role::Button, "Discard").is_none()).then_some(())
        })
    };

    app.press(app.tree().find(Role::Button, "Weekly team sync").id);
    run_sql(&app, REFUSE);
    set_title("First");
    let first = shown();
    app.focus(app.tree().find(Role::TextInput, TITLE).id);
    app.keys(&["end"]);
    app.keys_without_waiting(&["a"]);
    app.press(first[1]);
    title("Firsta");
    app.keys_without_waiting(&["b"]);
    ignored(first, "Firstab");
    let newer = shown();
    ignored(first, "Firstab");

    run_sql(&app, ALLOW);
    let release = hold_saves(&app);
    set_title("Retried");
    let waiting = app.tree().find(Role::Button, "Discard").id;
    assert!(app.tree().find(Role::Button, "Discard").disabled());
    app.press(waiting);
    title("Retried");
    release();
    saved("Retried");

    app.press(app.tree().find(Role::Button, "Customer discovery").id);
    run_sql(&app, REFUSE);
    set_title("Other");
    let other = shown();
    ignored(first, "Other");
    ignored(newer, "Other");
    app.press(other[0]);
    let copied = app.app.update(|cx| cx.read_from_clipboard());
    assert!(copied.unwrap().text().unwrap().starts_with("Other\n\n"));
    app.press(other[1]);
    title("Customer discovery");
    assert!(!app.tree().outline().contains("Could not save the template"));
}

#[test]
fn clicking_discard_again_does_not_press_what_moves_under_it() {
    let app = Harness::start();
    open_templates_with_pro(&app);
    app.press(app.tree().find(Role::Button, "Weekly team sync").id);
    resize(&app, 1000., 606.);
    run_sql(
        &app,
        "CREATE TRIGGER fail_template BEFORE UPDATE ON templates
         BEGIN SELECT RAISE(ABORT, 'no such column'); END;",
    );
    app.set_value(
        app.tree().find(Role::TextInput, "Enter template title").id,
        "Draft",
    );
    app.until("the failed save", |tree| {
        tree.try_find(Role::Button, "Discard").map(|_| ())
    });
    app.scroll(-4000.);
    let sections = || app.tree().root().items(Role::MultilineTextInput).len();
    let before = sections();
    let discard = app.tree().find(Role::Button, "Discard").raw().bounds();
    let discard = center(discard.unwrap());
    app.click(discard);
    app.click(discard);
    assert!(app.tree().try_find(Role::Button, "Discard").is_none());
    assert_eq!(sections(), before);
    app.scroll(60.);
    app.press(app.tree().find(Role::Button, "Add Section").id);
    app.scroll(-4000.);
    app.tree().find(
        Role::MultilineTextInput,
        &format!("Section {} content", before + 1),
    );
}

#[test]
fn returning_during_a_retry_keeps_the_space_discard_was_in() {
    const TITLE: &str = "Enter template title";

    let app = Harness::start();
    open_templates_with_pro(&app);
    app.press(app.tree().find(Role::Button, "Weekly team sync").id);
    resize(&app, 1000., 606.);
    run_sql(
        &app,
        "CREATE TRIGGER fail_template BEFORE UPDATE ON templates
         BEGIN SELECT RAISE(ABORT, 'no such column'); END;",
    );
    app.set_value(app.tree().find(Role::TextInput, TITLE).id, "Draft");
    let discard = app.until("the failed save", |tree| {
        tree.try_find(Role::Button, "Discard")?.raw().bounds()
    });
    run_sql(&app, "DROP TRIGGER fail_template;");
    let release = hold_saves(&app);
    app.set_value(app.tree().find(Role::TextInput, TITLE).id, "Retried");
    app.open(Route::Home);
    app.open(Route::Templates);
    release();
    app.until("the saved title in the list", |tree| {
        let saved = tree.try_find(Role::Button, "Retried").is_some();
        (saved && tree.try_find(Role::Button, "Discard").is_none()).then_some(())
    });
    app.scroll(-4000.);
    let sections = || app.tree().root().items(Role::MultilineTextInput).len();
    let before = sections();
    app.click(center(discard));
    assert_eq!(sections(), before);
}

#[test]
fn discarding_right_after_returning_keeps_the_section_saved_on_leaving() {
    const TITLE: &str = "Enter template title";

    let app = Harness::start();
    open_templates_with_pro(&app);
    app.press(app.tree().find(Role::Button, "Weekly team sync").id);
    run_sql(
        &app,
        "CREATE TRIGGER fail_title BEFORE UPDATE ON templates WHEN NEW.title = 'Refused'
         BEGIN SELECT RAISE(ABORT, 'no such column'); END;",
    );
    let sections = || app.tree().root().items(Role::MultilineTextInput).len();
    let before = sections();
    let release = hold_saves(&app);
    app.press(app.tree().find(Role::Button, "Add Section").id);
    app.set_value(app.tree().find(Role::TextInput, TITLE).id, "Refused");
    app.open(Route::Home);
    release();
    app.until("the failed save", |tree| {
        tree.all()
            .into_iter()
            .any(|node| node.label().starts_with("Could not save the template"))
            .then_some(())
    });
    let release = hold_saves(&app);
    app.open(Route::Templates);
    app.press(app.tree().find(Role::Button, "Discard").id);
    app.press(app.tree().find(Role::Button, "Customer discovery").id);
    app.press(app.tree().find(Role::Button, "Weekly team sync").id);
    release();
    let tree = app.tree();
    let title = tree.find(Role::TextInput, TITLE);
    assert_eq!(title.value(), Some("Weekly team sync"));
    assert_eq!(sections(), before + 1);
}

#[test]
fn retrying_from_the_list_keeps_the_space_discard_was_in() {
    let app = Harness::start();
    open_templates_with_pro(&app);
    app.press(app.tree().find(Role::Button, "Weekly team sync").id);
    resize(&app, 1000., 606.);
    run_sql(
        &app,
        "CREATE TRIGGER fail_template BEFORE UPDATE ON templates
         BEGIN SELECT RAISE(ABORT, 'no such column'); END;",
    );
    let title = app.tree().find(Role::TextInput, "Enter template title").id;
    app.set_value(title, "Draft");
    let discard = app.until("the failed save", |tree| {
        tree.try_find(Role::Button, "Discard")?.raw().bounds()
    });
    run_sql(&app, "DROP TRIGGER fail_template;");
    app.press(app.tree().find(Role::Button, "Weekly team sync").id);
    app.until("the saved draft", |tree| {
        tree.try_find(Role::Button, "Discard")
            .is_none()
            .then_some(())
    });
    app.scroll(-4000.);
    let sections = || app.tree().root().items(Role::MultilineTextInput).len();
    let before = sections();
    app.click(center(discard));
    assert_eq!(sections(), before);
}

#[test]
fn picking_a_template_right_after_returning_keeps_the_section_saved_on_leaving() {
    let app = Harness::start();
    open_templates_with_pro(&app);
    app.press(app.tree().find(Role::Button, "Weekly team sync").id);
    let sections = || app.tree().root().items(Role::MultilineTextInput).len();
    let before = sections();
    let release = hold_saves(&app);
    app.press(app.tree().find(Role::Button, "Add Section").id);
    app.open(Route::Home);
    release();
    let release = hold_saves(&app);
    app.open(Route::Templates);
    assert_eq!(sections(), before + 1);
    app.press(app.tree().find(Role::Button, "Customer discovery").id);
    app.press(app.tree().find(Role::Button, "Weekly team sync").id);
    release();
    assert_eq!(sections(), before + 1);
}

#[test]
fn picking_a_template_reads_the_list_again_when_that_failed_after_discard() {
    const TITLE: &str = "Enter template title";

    let app = Harness::start();
    open_templates_with_pro(&app);
    app.press(app.tree().find(Role::Button, "Weekly team sync").id);
    run_sql(
        &app,
        "CREATE TRIGGER fail_template BEFORE UPDATE ON templates
         BEGIN SELECT RAISE(ABORT, 'no such column'); END;",
    );
    app.set_value(app.tree().find(Role::TextInput, TITLE).id, "Refused");
    let discard = app.until("the failed save", |tree| {
        Some(tree.try_find(Role::Button, "Discard")?.id)
    });
    run_sql(
        &app,
        "DROP TRIGGER fail_template; ALTER TABLE templates RENAME TO unreadable;",
    );
    app.press(discard);
    app.until("why the list is missing", |tree| {
        tree.all()
            .into_iter()
            .any(|node| node.label().starts_with("Could not load templates"))
            .then_some(())
    });
    assert!(app.tree().try_find(Role::TextInput, TITLE).is_none());
    run_sql(&app, "ALTER TABLE unreadable RENAME TO templates;");
    app.press(app.tree().find(Role::Button, "Weekly team sync").id);
    let title = app.until("the template again", |tree| {
        let field = tree.try_find(Role::TextInput, TITLE)?;
        field.value().map(str::to_owned)
    });
    assert_eq!(title, "Weekly team sync");
}

#[test]
fn a_late_add_section_press_does_not_change_the_template_opened_since() {
    let app = Harness::start();
    open_templates_with_pro(&app);
    app.press(app.tree().find(Role::Button, "Weekly team sync").id);
    let late = app.tree().find(Role::Button, "Add Section").id;
    app.press(app.tree().find(Role::Button, "Customer discovery").id);
    let sections = || app.tree().root().items(Role::MultilineTextInput).len();
    let before = sections();
    app.press(late);
    assert_eq!(sections(), before);
    app.press(app.tree().find(Role::Button, "Add Section").id);
    assert_eq!(sections(), before + 1);
}

#[test]
fn an_add_section_press_before_a_switch_is_drawn_does_not_change_the_new_template() {
    use gpui::AppContext as _;

    let app = Harness::start();
    open_templates_with_pro(&app);
    app.press(app.tree().find(Role::Button, "Weekly team sync").id);
    app.scroll(-4000.);
    let clicks = ["Customer discovery", "Add Section"].map(|name| {
        let position = center(app.tree().find(Role::Button, name).raw().bounds().unwrap());
        [
            gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                position,
                click_count: 1,
                ..Default::default()
            }),
            gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
                position,
                click_count: 1,
                ..Default::default()
            }),
        ]
    });
    app.app
        .update(|cx| {
            cx.update_window(app.window.into(), |_, window, cx| {
                for event in clicks.into_iter().flatten() {
                    window.dispatch_event(event, cx);
                }
            })
        })
        .unwrap();
    app.settle();
    assert_eq!(
        app.tree()
            .find(Role::TextInput, "Enter template title")
            .value(),
        Some("Customer discovery")
    );
    let third = || {
        app.scroll(-4000.);
        app.tree()
            .try_find(Role::MultilineTextInput, "Section 3 content")
            .is_some()
    };
    assert!(!third());
    app.press(app.tree().find(Role::Button, "Add Section").id);
    assert!(third());
}

#[test]
fn copying_a_failed_template_takes_unfinished_text_and_ignores_an_empty_one() {
    const TITLE: &str = "Enter template title";

    let app = Harness::start();
    open_templates_with_pro(&app);
    let clipboard = || {
        app.app
            .update(|cx| cx.read_from_clipboard())
            .and_then(|item| item.text())
    };
    let click = |name: &str| {
        let bounds = app.tree().find(Role::Button, name).raw().bounds().unwrap();
        app.click(gpui::point(
            gpui::px((bounds.x0 + bounds.x1) as f32 / 2.),
            gpui::px((bounds.y0 + bounds.y1) as f32 / 2.),
        ));
    };
    app.press(app.tree().find(Role::Button, "New template").id);
    app.until("the new template", |tree| {
        (tree.try_find(Role::TextInput, TITLE)?.value() == Some("New Template")).then_some(())
    });
    run_sql(
        &app,
        "CREATE TRIGGER fail_template BEFORE UPDATE ON templates
         BEGIN SELECT RAISE(ABORT, 'no such column'); END;",
    );
    app.app
        .update(|cx| cx.write_to_clipboard(gpui::ClipboardItem::new_string("Mine".into())));
    app.set_value(app.tree().find(Role::TextInput, TITLE).id, "");
    app.until("the failed save", |tree| {
        tree.try_find(Role::Button, "Copy")
            .filter(|copy| copy.disabled())
            .map(|_| ())
    });
    click("Copy");
    assert_eq!(clipboard().as_deref(), Some("Mine"));
    assert!(!app.tree().outline().contains("Draft copied to clipboard"));
    click("Discard");

    app.press(app.tree().find(Role::Button, "Weekly team sync").id);
    app.set_value(app.tree().find(Role::TextInput, TITLE).id, "Draft");
    app.until("the failed save", |tree| {
        tree.try_find(Role::Button, "Copy").map(|_| ())
    });
    app.focus(app.tree().root().items(Role::MultilineTextInput)[0].id);
    app.compose(Some("초안"));
    click("Copy");
    assert!(clipboard().unwrap().contains("초안"));
    app.press(app.tree().find(Role::Button, "Add tag").id);
    app.keys(&["n", "e", "w"]);
    click("Copy");
    assert!(
        clipboard()
            .unwrap()
            .contains("\n\nEngineering, Product, new\n\n")
    );
    app.press(app.tree().find(Role::Button, "Add tag").id);
    app.keys(&["x"]);
    click("Discard");
    assert!(app.tree().try_find(Role::Button, "Discard").is_none());
}

#[test]
fn default_models_are_chosen_with_the_keyboard_unless_managed() {
    let app = Harness::start();
    let sql = |statement: &'static str| {
        let reply = app
            .runtime
            .submit(move |services| async move {
                sqlx::raw_sql(statement)
                    .execute(services.db.pool())
                    .await
                    .map_err(|error| {
                        desktop_runtime::ServiceError::Failed(error.to_string().into())
                    })?;
                Ok(())
            })
            .unwrap();
        futures::executor::block_on(reply.receive()).unwrap();
    };
    let saved = |key: &'static str| {
        let reply = app
            .runtime
            .submit(move |services| async move {
                sqlx::query_scalar::<_, String>("SELECT value_json FROM app_settings WHERE id = ?1")
                    .bind(key)
                    .fetch_one(services.db.pool())
                    .await
                    .map_err(|error| {
                        desktop_runtime::ServiceError::Failed(error.to_string().into())
                    })
            })
            .unwrap();
        futures::executor::block_on(reply.receive()).unwrap()
    };
    let press = |keys: &[&'static str]| {
        for key in keys {
            app.key_press(key);
        }
        let tree = app.tree();
        let node = tree.focused();
        (node.role(), node.label().to_owned())
    };
    let control = (Role::ComboBox, "Default model".to_owned());
    sql(r#"
        INSERT OR REPLACE INTO app_settings (id, value_json) VALUES
            ('ai_provider:stt:deepgram', '{"type":"stt","base_url":"http://127.0.0.1:1/v1","api_key":"synthetic"}'),
            ('ai_provider:stt:custom', '{"type":"stt","base_url":"http://127.0.0.1:1/v1","api_key":""}'),
            ('current_stt_provider', '"deepgram"'),
            ('current_stt_model', '"nova-3-general"'),
            ('ai_provider:llm:openai', '{"type":"llm","base_url":"http://127.0.0.1:1/v1","api_key":"synthetic"}'),
            ('ai_provider:llm:anthropic', '{"type":"llm","base_url":"http://127.0.0.1:1/v1","api_key":"synthetic"}'),
            ('current_llm_provider', '"openai"'),
            ('current_llm_model', '"gpt-synthetic"');
    "#);
    for (page, key) in [
        ("transcription", "current_stt_model"),
        ("intelligence", "current_llm_model"),
    ] {
        app.open(Route::Settings(page.into()));
        let before = saved(key);
        assert_eq!(press(&["tab"]), control, "{page}");
        assert_eq!(press(&["enter"]).0, Role::TextInput, "{page}");
        assert_eq!(press(&["down", "escape"]), control, "{page}");
        assert_eq!(press(&["space", "down", "tab", "shift-tab"]), control);
        assert_eq!(saved(key), before, "{page}");
        assert_eq!(
            press(&["enter", "down", "down", "enter"]),
            control,
            "{page}"
        );
        assert_ne!(saved(key), before, "{page}");
    }

    app.open(Route::Settings("transcription".into()));
    let before = saved("current_stt_model");
    assert_eq!(
        press(&["tab", "enter", "down", "down", "down", "down", "enter"]),
        (Role::TextInput, "Model".into())
    );
    assert_eq!(press(&["x", "escape"]), control);
    assert_eq!(saved("current_stt_model"), before);

    sql(r#"
        INSERT OR REPLACE INTO managed_app_settings (id, value_json)
        SELECT id, value_json FROM app_settings
        WHERE id IN ('current_llm_provider', 'current_llm_model');
    "#);
    app.open(Route::Settings("intelligence".into()));
    assert_ne!(press(&["tab", "enter"]), control);
    assert!(
        app.tree()
            .all()
            .iter()
            .all(|node| node.role() != Role::ListBoxOption)
    );
}

#[test]
fn model_settings_are_tagged_with_the_language_they_are_shown_in() {
    use desktop_gpui::i18n;

    let app = Harness::start();
    pin_language(&app, "en");
    app.open(Route::Settings("intelligence".into()));
    let check = |locale: &str, controls: &[(Role, &str, &'static str)]| {
        let tree = app.tree();
        for (role, prefix, msgid) in controls {
            let text = i18n::t_resolved_for(locale, msgid);
            let name = format!("{prefix}{}", text.text);
            assert_eq!(
                tree.find(*role, &name).effective_language(),
                Some(text.locale),
                "{name}"
            );
        }
    };
    for locale in ["ko", "ar"] {
        pin_language(&app, locale);
        check(
            locale,
            &[
                (Role::Heading, "", "Model"),
                (Role::ComboBox, "", "Default model"),
                (Role::TextInput, "", "Search providers..."),
                (Role::Button, "", "Base URL"),
                (Role::PasswordInput, "OpenAI ", "API key"),
            ],
        );
        app.press(app.tree().root().items(Role::ComboBox)[0].id);
        check(locale, &[(Role::Button, "", "Enter a model ID…")]);
        let tree = app.tree();
        let search = i18n::t_resolved_for(locale, "Search models");
        assert!(tree.root().items(Role::TextInput).iter().any(|input| {
            input.raw().placeholder() == Some(search.text)
                && input.effective_language() == Some(search.locale)
        }));
        app.keys(&["escape"]);
    }
}

#[test]
fn a_new_template_is_named_in_the_display_language_and_scrolled_into_the_list() {
    use desktop_gpui::product::account::{self, Account, Claims, User};

    let app = Harness::start();
    pin_language(&app, "ko");
    app.open(Route::Templates);
    app.app.update(|cx| {
        account::set(
            Account {
                user: Some(User {
                    id: "user-pro".into(),
                    email: None,
                    created_at: None,
                }),
                claims: Some(Claims {
                    entitlements: vec!["hyprnote_pro".into()],
                    ..Claims::default()
                }),
                ..Account::default()
            },
            cx,
        )
    });
    app.settle();
    let title = desktop_gpui::i18n::t_static("ko", "New template");
    assert_ne!(title, "New template");
    let rows = |tree: &crate::Tree| {
        tree.all()
            .into_iter()
            .filter(|node| node.role() == Role::Button && node.label() == title)
            .filter_map(|node| node.raw().bounds())
            .collect::<Vec<_>>()
    };
    app.press(app.tree().find(Role::Button, title).id);
    let row = app.until("the new template in the list", |tree| {
        rows(tree).get(1).copied()
    });
    assert!(row.y0 >= 0. && row.y1 <= 600., "{row:?}");

    pin_language(&app, "en");
    app.tree().find(Role::Button, title);
}

#[test]
fn a_press_on_a_covered_settings_control_never_reaches_what_covers_it() {
    use desktop_gpui::product::account::{self, Account, User};

    let app = Harness::start();
    pin_language(&app, "en");
    app.app.update(|cx| {
        account::set(
            Account {
                user: Some(User {
                    id: "user-covered".into(),
                    email: Some("alex@acme.invalid".into()),
                    created_at: None,
                }),
                ..Account::default()
            },
            cx,
        )
    });
    let covered = |target: &str, front: Role, label: Option<&str>| {
        let tree = app.tree();
        let fronts = tree
            .root()
            .items(front)
            .into_iter()
            .filter(|node| !node.disabled() && label.is_none_or(|label| node.label() == label))
            .filter_map(|node| node.raw().bounds())
            .collect::<Vec<_>>();
        let menu = tree
            .root()
            .items(Role::ListBox)
            .pop()
            .and_then(|menu| menu.raw().bounds());
        tree.root()
            .items(Role::Button)
            .into_iter()
            .filter(|node| node.label() == target)
            .find(|node| {
                let at = node.raw().bounds().unwrap();
                let (x, y) = ((at.x0 + at.x1) / 2., (at.y0 + at.y1) / 2.);
                let over = |b: &gpui::accesskit::Rect| {
                    b.x0 + 4. < x && x < b.x1 - 4. && b.y0 + 4. < y && y < b.y1 - 4.
                };
                fronts.iter().any(over) && menu.as_ref().is_none_or(over)
            })
            .map(|node| node.id)
    };

    app.open(Route::Settings("profile".into()));
    app.press(app.tree().find(Role::Button, "Sign out").id);
    let edit = (0..40)
        .find_map(|step| {
            resize(&app, 500., 500. + step as f32 * 6.);
            covered(
                "alex@acme.invalid, Edit",
                Role::CheckBox,
                Some("Also remove this device's recovery key. You'll need it, or another signed-in device, to sync again."),
            )
        })
        .expect("Edit behind the sign-out dialog's checkbox");
    app.press(edit);
    let tree = app.tree();
    let dialog = tree.find(Role::Dialog, "Sign out of Anarlog?");
    assert_eq!(
        dialog.items(Role::CheckBox)[0].toggled(),
        Some(gpui::Toggled::False)
    );
    app.press(dialog.find(Role::Button, "Cancel").id);

    app.open(Route::Settings("notifications".into()));
    let picker = |label: &str| {
        let tree = app.tree();
        let picker = tree.find(Role::ComboBox, label);
        (
            picker.id,
            picker.value().map(str::to_owned),
            picker.expanded(),
        )
    };
    app.press(picker("Select sound").0);
    let open = picker("Select sound");
    assert_eq!(open.2, Some(true));
    let advanced = (0..40)
        .find_map(|step| {
            resize(&app, 484., 700. + step as f32 * 10.);
            covered("Advanced", Role::ListBoxOption, None)
        })
        .expect("Advanced behind the open sound menu");
    app.press(advanced);
    assert_eq!(picker("Select sound"), open);
    app.keys(&["escape"]);
    app.press(app.tree().find(Role::Button, "Advanced").id);
    assert_eq!(
        app.tree().find(Role::Button, "Advanced").expanded(),
        Some(true)
    );

    app.open(Route::Settings("intelligence".into()));
    app.press(picker("Default model").0);
    let open = picker("Default model");
    assert_eq!(open.2, Some(true));
    let base_url = (0..40)
        .find_map(|step| {
            resize(&app, 910. - step as f32 * 10., 600.);
            covered("Base URL", Role::ListBoxOption, None)
        })
        .expect("Base URL behind the open model menu");
    app.press(base_url);
    assert_eq!(picker("Default model"), open);
    app.keys(&["escape"]);
    app.press(app.tree().find(Role::Button, "Base URL").id);
    assert_eq!(
        app.tree().find(Role::Button, "Base URL").expanded(),
        Some(true)
    );
}

fn team_settings(app: &Harness, server: &wiremock::MockServer) {
    use desktop_gpui::product::{
        account::{self, Account, User, Workspace, WorkspaceTier},
        cloud::calls::AccountCloud,
    };
    use wiremock::{
        Mock, ResponseTemplate,
        matchers::{any, path},
    };

    const ALEX: &str = "7f1c2a9e-3b4d-4e5f-8a6b-9c0d1e2f3a4b";
    const NORTHWIND: &str = "5d8f2c1a-7b3e-4f6a-9c2d-1e0b7a6f5c4d";
    futures::executor::block_on(async {
        for (at, body) in [
            (
                "/rest/v1/workspaces",
                serde_json::json!([{"id": NORTHWIND, "name": "Northwind", "kind": "shared",
                    "owner_user_id": ALEX, "share_slug": null, "logo_data": null,
                    "workspace_memberships": [{"role": "owner"}]}]),
            ),
            (
                "/rest/v1/rpc/get_workspace_access",
                serde_json::json!([{"workspace_role": "owner", "workspace_tier": "team",
                    "used_seats": 2, "seat_limit": 9,
                    "capabilities": ["team.manage_members", "team.manage_workspace"]}]),
            ),
            (
                "/rest/v1/rpc/list_workspace_members_with_profiles",
                serde_json::json!([
                    {"user_id": ALEX, "user_email": "alex@example.invalid",
                        "user_name": "Alex Rivera", "role": "owner"},
                    {"user_id": "9f1c2a9e-3b4d-4e5f-8a6b-9c0d1e2f3a4b", "role": "admin",
                        "user_email": "maximiliana.featherstonehaugh@research.example.invalid",
                        "user_name": LONG_MEMBER},
                ]),
            ),
            (
                "/rest/v1/rpc/list_workspace_invitations",
                serde_json::json!([{"invitation_id": "bf1c2a9e-3b4d-4e5f-8a6b-9c0d1e2f3a4b",
                    "invitee_email": "priya@example.invalid", "accepted_at": null,
                    "revoked_at": null, "expires_at": "2099-12-01T00:00:00Z"}]),
            ),
        ] {
            Mock::given(path(at))
                .respond_with(ResponseTemplate::new(200).set_body_json(body))
                .mount(server)
                .await;
        }
        Mock::given(any())
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .with_priority(9)
            .mount(server)
            .await;
    });
    let cloud = crate::cloud::signed_in(&app.runtime, &server.uri(), ALEX);
    app.app.update(|cx| {
        cx.set_global(AccountCloud(std::sync::Arc::new(cloud)));
        account::set(
            Account {
                user: Some(User {
                    id: ALEX.into(),
                    email: Some("alex@example.invalid".into()),
                    created_at: None,
                }),
                workspaces: Some(
                    [Workspace {
                        id: NORTHWIND.into(),
                        name: "Northwind".into(),
                        tier: WorkspaceTier::Team,
                        seat_limit: Some(9),
                        used_seats: 2,
                    }]
                    .into_iter()
                    .collect(),
                ),
                ..Account::default()
            },
            cx,
        );
    });
    pin_language(app, "en");
    app.open(Route::Settings("team".into()));
    app.until("the members", |tree| {
        (tree.root().items(Role::ComboBox).len() == 2).then_some(())
    });
}

const LONG_MEMBER: &str = "Maximiliana Wolfeschlegelsteinhausenbergerdorff-Featherstonehaugh";

#[test]
fn a_long_member_name_never_pushes_the_role_and_actions_off_the_team_page() {
    let app = Harness::start();
    let tokio = tokio::runtime::Runtime::new().unwrap();
    let server = tokio.block_on(wiremock::MockServer::start());
    team_settings(&app, &server);
    const ACTIONS: f64 = 64.;
    for width in [910., 725., 709., 500.] {
        resize(&app, width, 900.);
        let tree = app.tree();
        let roles = tree.root().items(Role::ComboBox);
        assert_eq!(roles.len(), 2, "{width}");
        for role in roles {
            let bounds = role.raw().bounds().unwrap();
            assert!(
                bounds.x1 + ACTIONS <= f64::from(width),
                "{width}: {bounds:?}"
            );
        }
    }
}

#[test]
fn team_member_actions_are_named_and_reached_from_the_keyboard() {
    let app = Harness::start();
    let tokio = tokio::runtime::Runtime::new().unwrap();
    let server = tokio.block_on(wiremock::MockServer::start());
    team_settings(&app, &server);
    resize(&app, 500., 500.);
    let press = |key| {
        app.key_press(key);
        let tree = app.tree();
        (tree.focused().role(), tree.focused().label().to_owned())
    };
    let button = |label: &str| (Role::Button, label.to_owned());
    let role = |person: &str| (Role::ComboBox, format!("Role, {person}"));
    let invitation = button("More options, priya@example.invalid");
    let stops = [
        button("Add members"),
        role("Alex Rivera"),
        role(LONG_MEMBER),
        button(&format!("More options, {LONG_MEMBER}")),
        invitation.clone(),
        button("Delete workspace"),
    ];
    for stop in &stops {
        assert_eq!(press("tab"), *stop);
        let at = app.tree().focused().raw().bounds().unwrap();
        assert!(
            at.y0 >= 60. && at.y1 <= 500. && at.x1 <= 500.,
            "{stop:?} is out of view: {at:?}"
        );
    }
    assert_eq!(press("shift-tab"), invitation);

    let menu = (Role::Menu, "More options, priya@example.invalid".to_owned());
    let item = |label: &str| (Role::MenuItem, label.to_owned());
    let dialogs = || app.tree().root().items(Role::Dialog).len();
    assert_eq!(press("enter"), menu);
    assert_eq!(press("enter"), menu, "nothing is chosen yet");
    assert_eq!(press("down"), item("Resend invitation"));
    assert_eq!(press("tab"), invitation, "Tab closes the menu");
    assert_eq!(press("space"), menu);
    assert_eq!(press("up"), item("Cancel invitation"));
    assert_eq!(
        press("enter"),
        (Role::Dialog, "Cancel invitation?".to_owned())
    );
    for label in ["Cancel", "Cancel invitation", "Cancel"] {
        assert_eq!(press("tab"), button(label), "Tab stays in the dialog");
    }
    assert_eq!(press("escape"), invitation);
    assert_eq!(dialogs(), 0);

    for _ in 0..4 {
        press("shift-tab");
    }
    assert_eq!(press("enter"), (Role::TextInput, String::new()));
    assert_eq!(dialogs(), 1);
    assert_eq!(press("escape"), button("Add members"));

    let search = (Role::TextInput, "Search settings".to_owned());
    app.press(app.tree().find(Role::TextInput, "Search settings").id);
    app.compose(Some("t"));
    assert_eq!(press("tab"), search, "Tab belongs to the composition");
    app.compose(None);
    assert_eq!(press("tab"), button("Add members"));

    app.press(app.tree().find(invitation.0, &invitation.1).id);
    app.tree().find(menu.0, &menu.1);
    tokio.block_on(
        wiremock::Mock::given(wiremock::matchers::path(
            "/rest/v1/rpc/list_workspace_invitations",
        ))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .with_priority(1)
        .mount(&server),
    );
    app.until("the invitation to go", |tree| {
        tree.root().items(Role::Menu).is_empty().then_some(())
    });
    assert_eq!(press("tab"), button("Add members"), "its menu is gone too");

    let asked = tokio.block_on(server.received_requests()).unwrap();
    for request in asked {
        let path = request.url.path();
        let read = ["/workspaces", "/get_", "/list_"];
        assert!(read.iter().any(|read| path.contains(read)), "{path}");
    }
}

fn renames(server: &wiremock::MockServer, tokio: &tokio::runtime::Runtime) -> Vec<String> {
    let asked = tokio.block_on(server.received_requests()).unwrap();
    asked
        .iter()
        .filter(|request| request.url.path().ends_with("/rename_workspace"))
        .map(|request| {
            let body = request.body_json::<serde_json::Value>().unwrap();
            body["p_name"].as_str().unwrap().to_owned()
        })
        .collect()
}

fn half_type_workspace_name(app: &Harness) {
    let name = {
        let tree = app.tree();
        let fields = tree.root().items(Role::TextInput);
        let name = fields
            .iter()
            .find(|field| field.value() == Some("Northwind"));
        center(name.unwrap().raw().bounds().unwrap())
    };
    app.click(name);
    app.key_press("end");
    app.compose(Some("\u{d55c}"));
}

fn start_trial(cx: &mut gpui::App) {
    use desktop_gpui::product::account::{self, Account, Claims};

    let claims = Claims {
        subscription_status: Some("trialing".into()),
        trial_end: Some(account::now() + 14 * 86_400),
        ..Claims::default()
    };
    account::set(
        Account {
            claims: Some(claims),
            workspaces: Some(Vec::new().into()),
            ..account::current(cx)
        },
        cx,
    )
}

fn wait_for_trial_dialog(app: &Harness) {
    app.until("the trial dialog", |tree| {
        tree.try_find(Role::Dialog, "Your Pro trial just started")
            .map(|_| ())
    });
    assert_eq!(app.tree().focused().label(), "Your Pro trial just started");
}

#[test]
fn a_trial_dialog_over_a_half_typed_workspace_name_does_not_save_it() {
    let app = Harness::start();
    let tokio = tokio::runtime::Runtime::new().unwrap();
    let server = tokio.block_on(wiremock::MockServer::start());
    team_settings(&app, &server);
    half_type_workspace_name(&app);

    app.app.update(start_trial);
    wait_for_trial_dialog(&app);
    let sent = renames(&server, &tokio);
    assert!(sent.is_empty(), "{sent:?}");
    app.key_press("escape");
    assert_eq!(app.tree().focused().value(), Some("Northwind\u{d55c}"));
    app.compose(Some("\u{ae00}"));
    app.compose(None);
    app.key_press("tab");
    app.until("the finished name", |_| {
        (!renames(&server, &tokio).is_empty()).then_some(())
    });
    assert_eq!(renames(&server, &tokio), ["Northwind\u{d55c}\u{ae00}"]);
}

#[test]
fn switching_apps_as_a_trial_dialog_opens_saves_the_workspace_name() {
    let app = Harness::start();
    let tokio = tokio::runtime::Runtime::new().unwrap();
    let server = tokio.block_on(wiremock::MockServer::start());
    team_settings(&app, &server);
    half_type_workspace_name(&app);

    app.app.update(|cx| {
        app.window
            .update(cx, |_, window, cx| {
                cx.observe_window_activation(window, |_, _, cx| start_trial(cx))
                    .detach()
            })
            .unwrap()
    });
    app.platform.deactivate(app.window.into());
    wait_for_trial_dialog(&app);
    app.until("the saved name", |_| {
        (!renames(&server, &tokio).is_empty()).then_some(())
    });
    assert_eq!(renames(&server, &tokio), ["Northwind\u{d55c}"]);
}

fn half_type_note_title(app: &Harness) {
    app.open(Route::Session(SessionId("s-sync".into())));
    let title = {
        let tree = app.tree();
        let title = tree.find(Role::TextInput, "Session title");
        center(title.raw().bounds().unwrap())
    };
    app.click(title);
    app.key_press("end");
    app.compose(Some("\u{d55c}"));
}

fn stored_note_title(app: &Harness) -> serde_json::Value {
    app.settle();
    folder_rows(app, "SELECT title FROM sessions WHERE id = 's-sync'")[0]["title"].clone()
}

#[test]
fn a_trial_dialog_over_a_half_typed_note_title_does_not_save_it() {
    let app = Harness::start();
    half_type_note_title(&app);
    show_trial_dialog(&app, "7f1c2a9e-3b4d-4e5f-8a6b-9c0d1e2f3a4b", 14);

    assert_eq!(app.tree().focused().label(), "Your Pro trial just started");
    assert_eq!(stored_note_title(&app), "Weekly product sync");
    app.key_press("escape");
    assert_eq!(
        app.tree().focused().value(),
        Some("Weekly product sync\u{d55c}")
    );
    app.compose(Some("\u{ae00}"));
    app.compose(None);
    app.key_press("enter");
    assert_eq!(
        stored_note_title(&app),
        "Weekly product sync\u{d55c}\u{ae00}"
    );
}

#[test]
fn switching_apps_over_a_trial_dialog_saves_the_half_typed_note_title() {
    let app = Harness::start();
    half_type_note_title(&app);
    show_trial_dialog(&app, "7f1c2a9e-3b4d-4e5f-8a6b-9c0d1e2f3a4b", 14);
    assert_eq!(stored_note_title(&app), "Weekly product sync");

    app.platform.deactivate(app.window.into());

    assert_eq!(stored_note_title(&app), "Weekly product sync\u{d55c}");
    assert_eq!(app.tree().focused().label(), "Your Pro trial just started");
}

#[test]
fn leaving_a_note_from_the_processing_dialog_saves_its_half_typed_title() {
    use desktop_gpui::product::{
        account::{self, Account, User},
        processing,
    };

    let app = Harness::start();
    let user = "7f1c2a9e-3b4d-4e5f-8a6b-9c0d1e2f3a4b";
    app.app.update(|cx| {
        let user = Some(User {
            id: user.into(),
            email: None,
            created_at: None,
        });
        account::set(
            Account {
                user,
                ..Account::default()
            },
            cx,
        )
    });
    half_type_note_title(&app);
    app.app.update(|cx| {
        cx.set_global(processing::Ask(Some(processing::Question {
            account: user.into(),
            device: false,
        })))
    });
    app.settle();
    assert_eq!(stored_note_title(&app), "Weekly product sync");
    let provider = app.tree().find(Role::Button, "Use my own provider").id;
    app.press(provider);
    app.settle();

    assert_eq!(current_route(&app), Route::settings("transcription"));
    assert_eq!(stored_note_title(&app), "Weekly product sync\u{d55c}");
}

#[test]
fn changing_a_contact_email_keeps_the_others_while_an_earlier_change_saves() {
    let app = Harness::start();
    folder_rows(
        &app,
        r#"UPDATE humans SET metadata_json = '{"additionalEmails":["a@x.example","b@x.example","c@x.example"]}' WHERE id = 'h-maya'"#,
    );
    app.open(Route::Human("h-maya".into()));
    let row = |tree: &crate::tree::Tree, email: &str| {
        let inputs = tree.root().items(Role::TextInput);
        let input = inputs.iter().find(|input| input.value() == Some(email))?;
        let field = center(input.raw().bounds().unwrap());
        tree.root()
            .items(Role::Button)
            .iter()
            .filter(|button| button.label() == "Remove email")
            .map(|button| center(button.raw().bounds().unwrap()))
            .find(|remove| (remove.y - field.y).abs() < gpui::px(20.))
            .map(|remove| (field, remove))
    };
    let shown = |email: &str| app.until(email, |tree| row(tree, email));
    let stored = || {
        folder_rows(
            &app,
            "SELECT json_extract(metadata_json, '$.additionalEmails') AS emails FROM humans WHERE id = 'h-maya'",
        )[0]["emails"]
            .clone()
    };

    let down = |position| {
        app.pointer([gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
            button: gpui::MouseButton::Left,
            position,
            click_count: 1,
            ..Default::default()
        })])
    };
    let up = |position| {
        app.pointer([gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
            button: gpui::MouseButton::Left,
            position,
            click_count: 1,
            ..Default::default()
        })])
    };

    let (_, remove_b) = shown("b@x.example");
    app.click(shown("a@x.example").0);
    app.key_press("end");
    app.key_press("shift-home");
    app.key_press("backspace");
    down(remove_b);
    app.until("the rows to move up", |tree| {
        (row(tree, "c@x.example")?.1.y < remove_b.y + gpui::px(5.)).then_some(())
    });
    up(remove_b);
    assert_eq!(stored(), r#"["b@x.example","c@x.example"]"#);

    let (release, held) = futures::channel::oneshot::channel::<()>();
    let waiting = app.runtime.submit(move |_| async move {
        let _ = held.await;
        Ok(())
    });
    app.press(app.tree().find(Role::Button, "Add email").id);
    app.keys(&["n", "@", "x", ".", "e", "x"]);
    let (_, remove_b) = shown("b@x.example");
    down(remove_b);
    up(remove_b);
    release.send(()).unwrap();
    futures::executor::block_on(waiting.unwrap().receive()).unwrap();
    assert_eq!(stored(), r#"["c@x.example","n@x.ex"]"#);

    app.double_click(shown("c@x.example").1);
    assert_eq!(stored(), r#"["n@x.ex"]"#);
    shown("n@x.ex");
}

#[test]
fn a_labelled_phone_number_added_by_keyboard_survives_edits_and_reopening() {
    let app = Harness::start();
    app.open(Route::Human("h-maya".into()));
    let phones = |tree: &crate::tree::Tree| {
        let named = |role| {
            tree.root()
                .items(role)
                .into_iter()
                .filter(|item| item.label() == "Phone")
                .map(|item| (item.id, item.value().unwrap_or_default().to_owned()))
                .collect::<Vec<_>>()
        };
        (named(Role::ComboBox), named(Role::TextInput))
    };
    let shows = |expected: &[(&str, &str)]| {
        app.until(&format!("{expected:?}"), |tree| {
            let (labels, numbers) = phones(tree);
            let shown = labels.iter().zip(&numbers);
            (labels.len() == numbers.len()
                && shown
                    .map(|((_, label), (_, number))| (label.as_str(), number.as_str()))
                    .eq(expected.iter().copied()))
            .then_some((labels, numbers))
        })
    };
    let choose = |select, steps: usize, option: &str| {
        app.focus(select);
        app.key_press("enter");
        app.key_press("escape");
        let tree = app.tree();
        assert!(tree.root().items(Role::ListBoxOption).is_empty());
        assert_eq!(tree.focused().id, select);
        app.key_press("enter");
        for _ in 0..steps {
            app.key_press("down");
        }
        let tree = app.tree();
        let options = tree.root().items(Role::ListBoxOption);
        assert!(options.iter().any(|item| item.label() == option));
        assert!(options.is_sorted_by_key(|item| item.raw().bounds().unwrap().y0));
        app.key_press("enter");
        assert!(app.tree().root().items(Role::ListBoxOption).is_empty());
    };

    app.press(app.tree().find(Role::Button, "Add phone").id);
    app.keys(&["0", "2", "-", "3", "1", "2"]);
    app.key_press("enter");
    let (labels, _) = shows(&[("", "+1 (206) 555-0142"), ("", "02-312")]);
    choose(labels[0].0, 1, "Mobile");
    choose(labels[1].0, 2, "Work");
    let (_, numbers) = shows(&[("Mobile", "+1 (206) 555-0142"), ("Work", "02-312")]);

    app.focus(numbers[0].0);
    app.key_press("end");
    app.keys(&["9"]);
    app.key_press("tab");
    app.key_press("tab");
    app.key_press("end");
    app.keys(&["7"]);
    app.key_press("enter");
    let edited = [("Mobile", "+1 (206) 555-01429"), ("Work", "02-3127")];
    shows(&edited);

    app.open(Route::Templates);
    app.open(Route::Human("h-maya".into()));
    let (labels, _) = shows(&edited);
    choose(labels[1].0, 2, "Phone");
    app.open(Route::Templates);
    app.open(Route::Human("h-maya".into()));
    shows(&[("Mobile", "+1 (206) 555-01429"), ("", "02-3127")]);
}

#[test]
fn typing_past_an_extra_email_leaves_it_and_its_label_alone() {
    let app = Harness::start();
    folder_rows(
        &app,
        r#"UPDATE humans SET email = '', metadata_json = '{"additionalEmails":["sam@x.co","z@x.co"],"emailLabels":{"additional":{"sam@x.co":"work"}}}' WHERE id = 'h-maya'"#,
    );
    app.open(Route::Human("h-maya".into()));
    let stored = || {
        let row = &folder_rows(
            &app,
            "SELECT email, metadata_json FROM humans WHERE id = 'h-maya'",
        )[0];
        (row["email"].clone(), row["metadata_json"].clone())
    };
    let tree = app.tree();
    let inputs = tree.root().items(Role::TextInput);
    let email = inputs
        .iter()
        .find(|input| input.label() == "Email")
        .unwrap();
    app.focus(email.id);
    app.keys(&["s", "a", "m", "@", "x", ".", "c", "o", "m"]);
    app.key_press("tab");
    assert_eq!(
        stored(),
        (
            "sam@x.com".into(),
            r#"{"additionalEmails":["sam@x.co","z@x.co"],"emailLabels":{"additional":{"sam@x.co":"work"}}}"#.into()
        )
    );

    app.focus(email.id);
    app.key_press("end");
    app.key_press("backspace");
    app.key_press("tab");
    assert_eq!(
        stored(),
        (
            "sam@x.co".into(),
            r#"{"additionalEmails":["z@x.co"],"emailLabels":{"additional":{"sam@x.co":"work"}}}"#
                .into()
        )
    );
}

#[test]
fn leaving_a_typed_email_keeps_a_main_address_changed_elsewhere() {
    let app = Harness::start();
    folder_rows(
        &app,
        r#"UPDATE humans SET email = 'sam@x.c', metadata_json = '{"additionalEmails":["sam@x.co"],"emailLabels":{"additional":{"sam@x.co":"work"}}}' WHERE id = 'h-maya'"#,
    );
    app.open(Route::Human("h-maya".into()));
    let tree = app.tree();
    let inputs = tree.root().items(Role::TextInput);
    let email = inputs
        .iter()
        .find(|input| input.label() == "Email")
        .unwrap();
    app.focus(email.id);
    app.key_press("end");
    app.keys(&["o"]);
    app.settle();
    folder_rows(
        &app,
        "UPDATE humans SET email = 'other@x.co' WHERE id = 'h-maya'",
    );
    app.key_press("tab");
    let stored = &folder_rows(
        &app,
        "SELECT email, metadata_json FROM humans WHERE id = 'h-maya'",
    )[0];
    assert_eq!(stored["email"], "other@x.co");
    assert_eq!(
        stored["metadata_json"],
        r#"{"additionalEmails":["sam@x.co"],"emailLabels":{"additional":{"sam@x.co":"work"}}}"#
    );
}

fn leave_a_note_unsaved(app: &Harness) {
    run_sql(
        app,
        "CREATE TRIGGER fail_text BEFORE UPDATE ON session_documents
         BEGIN SELECT RAISE(ABORT, 'refused'); END;",
    );
    app.open(Route::Session(SessionId("s-hiring".into())));
    app.focus(app.tree().root().items(Role::MultilineTextInput)[0].id);
    app.keys(&["h", "i"]);
}

fn quit(app: &Harness) {
    app.app.update(|cx| {
        app.window
            .update(cx, |root, _, cx| root.request_quit(cx))
            .unwrap()
    })
}

fn refuse_to_quit(app: &Harness) {
    quit(app);
    app.platform.deactivate(app.window.into());
    app.until("the refused quit", |tree| {
        tree.root()
            .items(Role::Alert)
            .iter()
            .any(|alert| alert.label().starts_with("Quit paused: "))
            .then_some(())
    });
}

fn quit_and_read(app: &Harness, query: &'static str) -> (String, String) {
    quit(app);
    app.until("the app to quit", |_| app.platform.quit.get().then_some(()));
    let library = app._profile.path().join("library.sqlite");
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}?mode=ro", library.display()))
            .await
            .unwrap();
        sqlx::query_as(query).fetch_one(&pool).await.unwrap()
    })
}

#[test]
fn quitting_finishes_a_typed_email_only_once_the_app_closes() {
    let app = Harness::start();
    leave_a_note_unsaved(&app);
    run_sql(
        &app,
        r#"UPDATE humans SET email = 'sam@x.c', metadata_json = '{"additionalEmails":["sam@x.co"],"emailLabels":{"additional":{"sam@x.co":"work"}}}' WHERE id = 'h-maya';"#,
    );
    app.open(Route::Human("h-maya".into()));
    let tree = app.tree();
    let inputs = tree.root().items(Role::TextInput);
    let email = inputs
        .iter()
        .find(|input| input.label() == "Email")
        .unwrap();
    app.focus(email.id);
    app.key_press("end");
    app.keys(&["o"]);

    refuse_to_quit(&app);
    let stored = &folder_rows(
        &app,
        "SELECT email, metadata_json FROM humans WHERE id = 'h-maya'",
    )[0];
    assert_eq!(stored["email"], "sam@x.co");
    assert_eq!(
        stored["metadata_json"],
        r#"{"additionalEmails":["sam@x.co"],"emailLabels":{"additional":{"sam@x.co":"work"}}}"#
    );

    run_sql(&app, "DROP TRIGGER fail_text;");
    let stored = quit_and_read(
        &app,
        "SELECT email, metadata_json FROM humans WHERE id = 'h-maya'",
    );
    assert_eq!(
        stored,
        (
            "sam@x.co".into(),
            r#"{"emailLabels":{"additional":{"sam@x.co":"work"}}}"#.into()
        )
    );
}

#[test]
fn quitting_saves_the_extra_number_being_typed() {
    for (stored, adding, saved) in [
        (r#"["20","200"]"#, false, r#"["2007","200"]"#),
        (r#"["200"]"#, true, r#"["200","2007"]"#),
    ] {
        let app = Harness::start();
        leave_a_note_unsaved(&app);
        let numbers = |stored: &str| -> &'static str {
            format!(r#"UPDATE humans SET phone = '100', metadata_json = '{{"additionalPhones":{stored}}}' WHERE id = 'h-maya'"#).leak()
        };
        run_sql(&app, numbers(stored));
        app.open(Route::Human("h-maya".into()));
        if adding {
            app.focus(app.tree().find(Role::Button, "Add phone").id);
            app.key_press("enter");
            app.keys(&["2", "0", "0"]);
        } else {
            let tree = app.tree();
            let inputs = tree.root().items(Role::TextInput);
            let number = inputs.iter().find(|input| input.value() == Some("20"));
            app.focus(number.unwrap().id);
            app.key_press("end");
            app.keys(&["0"]);
        }

        refuse_to_quit(&app);
        let query = "SELECT phone, json_extract(metadata_json, '$.additionalPhones') AS extra FROM humans WHERE id = 'h-maya'";
        assert_eq!(folder_rows(&app, query)[0]["extra"], stored);
        app.keys(&["7"]);
        run_sql(&app, "DROP TRIGGER fail_text;");
        assert_eq!(quit_and_read(&app, query), ("100".into(), saved.into()));
    }
}

#[test]
fn clearing_an_extra_number_with_no_main_one_is_saved_on_switching_windows() {
    let app = Harness::start();
    folder_rows(
        &app,
        r#"UPDATE humans SET phone = '', metadata_json = '{"additionalPhones":["200","300"]}' WHERE id = 'h-maya'"#,
    );
    app.open(Route::Human("h-maya".into()));
    let tree = app.tree();
    let inputs = tree.root().items(Role::TextInput);
    let number = inputs.iter().find(|input| input.value() == Some("200"));
    app.focus(number.unwrap().id);
    app.set_value(number.unwrap().id, "");
    app.platform.deactivate(app.window.into());
    app.settle();
    assert_eq!(
        folder_rows(
            &app,
            "SELECT json_extract(metadata_json, '$.additionalPhones') AS extra FROM humans WHERE id = 'h-maya'"
        )[0]["extra"],
        r#"["300"]"#
    );
}

#[test]
fn text_being_typed_in_an_extra_row_outlives_our_save_removing_its_duplicate() {
    const PHONES: &str = r#"UPDATE humans SET phone = '300', metadata_json = '{"additionalPhones":["200","300"],"phoneLabels":{"additional":{"200":"mobile","300":"home"}}}' WHERE id = 'h-maya'"#;
    const EMAILS: &str = r#"UPDATE humans SET email = 'sam@x.c', metadata_json = '{"additionalEmails":["ann@x.co","sam@x.co"],"emailLabels":{"additional":{"sam@x.co":"work"}}}' WHERE id = 'h-maya'"#;
    const LABELLED_ELSEWHERE: &str = r#"UPDATE humans SET metadata_json = '{"phoneLabels":{"primary":{"value":"300","label":"work"}}}' WHERE id = 'h-maya'"#;
    const OTHER_MAIN: &str = r#"UPDATE humans SET phone = '100', metadata_json = '{"additionalPhones":["200","300"],"phoneLabels":{"additional":{"200":"mobile","300":"home"}}}' WHERE id = 'h-maya'"#;
    for (channel, before, (edited, value), (typing, typed, key, finished), elsewhere, saved) in [
        (
            "Phone",
            PHONES,
            (1, "300"),
            (2, "207", "0", "2007"),
            "SELECT 1",
            r#"{"phoneLabels":{"additional":{"2007":"home","300":"home"}},"additionalPhones":["2007"]}"#,
        ),
        (
            "Phone",
            OTHER_MAIN,
            (2, "200"),
            (1, "207", "0", "2007"),
            "SELECT 1",
            r#"{"additionalPhones":["200","2007"],"phoneLabels":{"additional":{"200":"home","2007":"mobile"}}}"#,
        ),
        (
            "Email",
            EMAILS,
            (0, "sam@x.co"),
            (2, "new@x.o", "c", "new@x.co"),
            "SELECT 1",
            r#"{"additionalEmails":["ann@x.co","new@x.co"],"emailLabels":{"additional":{"new@x.co":"work","sam@x.co":"work"}}}"#,
        ),
        (
            "Phone",
            PHONES,
            (1, "300"),
            (2, "207", "0", "2007"),
            LABELLED_ELSEWHERE,
            r#"{"phoneLabels":{"primary":{"value":"300","label":"work"}}}"#,
        ),
    ] {
        let app = Harness::start();
        folder_rows(&app, before);
        app.open(Route::Human("h-maya".into()));
        let tree = app.tree();
        let inputs = tree
            .root()
            .items(Role::TextInput)
            .into_iter()
            .filter(|input| input.label() == channel)
            .map(|input| input.id)
            .collect::<Vec<_>>();
        let (release, held) = futures::channel::oneshot::channel::<()>();
        let waiting = app.runtime.submit(move |_| async move {
            let _ = held.await;
            Ok(())
        });
        app.focus(inputs[edited]);
        app.set_value(inputs[edited], value);
        app.focus(inputs[typing]);
        app.set_value(inputs[typing], typed);
        app.key_press("left");
        release.send(()).unwrap();
        futures::executor::block_on(waiting.unwrap().receive()).unwrap();
        app.settle();
        run_sql(&app, elsewhere);

        app.keys(&[key]);
        assert_eq!(app.tree().focused().id, inputs[typing]);
        app.key_press("enter");
        app.settle();
        let stored = folder_rows(
            &app,
            "SELECT metadata_json FROM humans WHERE id = 'h-maya'",
        )[0]["metadata_json"]
            .clone();
        let json = |text: &str| serde_json::from_str::<serde_json::Value>(text).unwrap();
        assert_eq!(json(stored.as_str().unwrap()), json(saved));
        let tree = app.tree();
        assert!(
            tree.root()
                .items(Role::TextInput)
                .iter()
                .any(|input| input.id == inputs[typing] && input.value() == Some(finished))
        );
    }
}

#[test]
fn a_label_chosen_for_a_primary_email_replaced_elsewhere_is_refused() {
    let app = Harness::start();
    let named = |role| {
        let tree = app.tree();
        let items = tree.root().items(role);
        let email = items.iter().find(|item| item.label() == "Email").unwrap();
        (email.id, email.value().unwrap_or_default().to_owned())
    };
    let stored = || {
        let row = &folder_rows(
            &app,
            "SELECT email, json_extract(metadata_json, '$.emailLabels.primary.value') AS labelled FROM humans WHERE id = 'h-maya'",
        )[0];
        (row["email"].clone(), row["labelled"].clone())
    };
    let shows = |email: &str| {
        app.until(email, |tree| {
            let inputs = tree.root().items(Role::TextInput);
            inputs
                .iter()
                .any(|input| input.value() == Some(email))
                .then_some(())
        })
    };
    let choose_work = || {
        app.key_press("down");
        app.key_press("enter");
    };
    app.open(Route::Human("h-maya".into()));

    app.focus(named(Role::ComboBox).0);
    app.key_press("enter");
    folder_rows(
        &app,
        "UPDATE humans SET email = 'open@x.example' WHERE id = 'h-maya'",
    );
    shows("open@x.example");
    choose_work();
    assert_eq!(stored(), ("open@x.example".into(), serde_json::Value::Null));

    let (release, held) = futures::channel::oneshot::channel::<()>();
    let waiting = app.runtime.submit(move |services| async move {
        let replaced = "UPDATE humans SET email = 'saving@x.example' WHERE id = 'h-maya'";
        services
            .executor
            .execute(replaced.into(), vec![])
            .await
            .unwrap();
        let _ = held.await;
        Ok(())
    });
    app.focus(named(Role::ComboBox).0);
    app.key_press("enter");
    choose_work();
    release.send(()).unwrap();
    futures::executor::block_on(waiting.unwrap().receive()).unwrap();
    shows("saving@x.example");
    assert_eq!(
        stored(),
        ("saving@x.example".into(), serde_json::Value::Null)
    );
    assert_eq!(named(Role::ComboBox).1, "");

    let input = named(Role::TextInput).0;
    app.focus(input);
    app.set_value(input, "mine@x.example");
    app.focus(named(Role::ComboBox).0);
    app.key_press("enter");
    choose_work();
    assert_eq!(stored(), ("mine@x.example".into(), "mine@x.example".into()));
    assert_eq!(named(Role::ComboBox).1, "Work");
}

#[test]
fn contact_emails_that_trade_places_while_saving_are_both_kept() {
    for (last, kept) in [
        ("c@x.example", r#"["c@x.example","a@x.example"]"#),
        ("", r#"["a@x.example"]"#),
    ] {
        let app = Harness::start();
        folder_rows(
            &app,
            r#"UPDATE humans SET metadata_json = '{"additionalEmails":["a@x.example","b@x.example"]}' WHERE id = 'h-maya'"#,
        );
        app.open(Route::Human("h-maya".into()));
        let field = |email: &str| {
            app.until(email, |tree| {
                let inputs = tree.root().items(Role::TextInput);
                let input = inputs.iter().find(|input| input.value() == Some(email));
                input.map(|input| input.id)
            })
        };
        let (first, second) = (field("a@x.example"), field("b@x.example"));
        let (release, held) = futures::channel::oneshot::channel::<()>();
        let waiting = app.runtime.submit(move |_| async move {
            let _ = held.await;
            Ok(())
        });
        for (row, email) in [
            (first, "b@x.example"),
            (second, "a@x.example"),
            (first, last),
        ] {
            app.focus(row);
            app.set_value(row, email);
            app.key_press("enter");
        }
        release.send(()).unwrap();
        futures::executor::block_on(waiting.unwrap().receive()).unwrap();
        let stored = folder_rows(
            &app,
            "SELECT json_extract(metadata_json, '$.additionalEmails') AS emails FROM humans WHERE id = 'h-maya'",
        );
        assert_eq!(stored[0]["emails"], kept, "{last}");
    }
}

#[test]
fn a_refused_contact_email_is_saved_again_only_when_asked() {
    let app = Harness::start();
    let field = |email: &str| {
        app.until(email, |tree| {
            let inputs = tree.root().items(Role::TextInput);
            let input = inputs.iter().find(|input| input.value() == Some(email));
            input.map(|input| input.id)
        })
    };
    let stored = || {
        folder_rows(
            &app,
            "SELECT json_extract(metadata_json, '$.additionalEmails') AS emails FROM humans WHERE id = 'h-maya'",
        )[0]["emails"]
            .clone()
    };
    folder_rows(
        &app,
        r#"UPDATE humans SET metadata_json = '{"additionalEmails":["a@x.example","b@x.example"]}' WHERE id = 'h-maya'"#,
    );
    app.open(Route::Human("h-maya".into()));
    let first = field("a@x.example");
    let (release, held) = futures::channel::oneshot::channel::<()>();
    let waiting = app.runtime.submit(move |services| async move {
        let replaced = r#"UPDATE humans SET metadata_json = '{"additionalEmails":["new@x.example","b@x.example"]}' WHERE id = 'h-maya'"#;
        services.executor.execute(replaced.into(), vec![]).await.unwrap();
        let _ = held.await;
        Ok(())
    });
    app.focus(first);
    app.set_value(first, "c@x.example");
    app.key_press("enter");
    release.send(()).unwrap();
    futures::executor::block_on(waiting.unwrap().receive()).unwrap();
    field("new@x.example");

    app.focus(field("c@x.example"));
    app.focus(field("b@x.example"));
    assert_eq!(stored(), r#"["new@x.example","b@x.example"]"#);

    app.focus(field("c@x.example"));
    app.key_press("enter");
    assert_eq!(stored(), r#"["new@x.example","b@x.example","c@x.example"]"#);
}

#[test]
fn a_refused_extra_row_saved_again_shows_the_label_its_value_got_elsewhere() {
    const PHONES: &str = r#"UPDATE humans SET phone = '300', metadata_json = '{"additionalPhones":["200","300"],"phoneLabels":{"additional":{"200":"mobile","300":"home"}}}' WHERE id = 'h-maya'"#;
    const EMAILS: &str = r#"UPDATE humans SET email = 'ann@x.co', metadata_json = '{"additionalEmails":["bob@x.co","sam@x.co"],"emailLabels":{"additional":{"sam@x.co":"work"}}}' WHERE id = 'h-maya'"#;
    for (channel, before, first, retyped, refusing, added, shown) in [
        (
            "Phone",
            PHONES,
            Some("300"),
            "2007",
            r#"UPDATE humans SET metadata_json = '{"phoneLabels":{"primary":{"value":"300","label":"work"}}}' WHERE id = 'h-maya'"#,
            r#"UPDATE humans SET metadata_json = '{"additionalPhones":["2007"],"phoneLabels":{"additional":{"2007":"work"}}}' WHERE id = 'h-maya'"#,
            [("300", ""), ("2007", "Work")],
        ),
        (
            "Email",
            EMAILS,
            None,
            "new@x.co",
            r#"UPDATE humans SET email = 'sam@x.co', metadata_json = '{"additionalEmails":["bob@x.co"]}' WHERE id = 'h-maya'"#,
            r#"UPDATE humans SET metadata_json = '{"additionalEmails":["new@x.co"]}' WHERE id = 'h-maya'"#,
            [("sam@x.co", ""), ("new@x.co", "")],
        ),
    ] {
        let app = Harness::start();
        run_sql(&app, before);
        app.open(Route::Human("h-maya".into()));
        let rows = || {
            let tree = app.tree();
            let named = |role| {
                tree.root()
                    .items(role)
                    .into_iter()
                    .filter(|item| item.label() == channel)
                    .map(|item| (item.id, item.value().unwrap_or_default().to_owned()))
                    .collect::<Vec<_>>()
            };
            (named(Role::TextInput), named(Role::ComboBox))
        };
        let shows = || {
            let (inputs, labels) = rows();
            assert_eq!(inputs.len(), labels.len());
            inputs
                .into_iter()
                .zip(labels)
                .map(|((_, value), (_, label))| (value, label))
                .collect::<Vec<_>>()
        };
        let (inputs, _) = rows();
        let (release, held) = futures::channel::oneshot::channel::<()>();
        let waiting = app.runtime.submit(move |services| async move {
            if first.is_none() {
                sqlx::raw_sql(refusing)
                    .execute(services.db.pool())
                    .await
                    .unwrap();
            }
            let _ = held.await;
            Ok(())
        });
        if let Some(first) = first {
            app.focus(inputs[1].0);
            app.set_value(inputs[1].0, first);
        }
        app.focus(inputs[2].0);
        app.set_value(inputs[2].0, retyped);
        if first.is_none() {
            app.key_press("enter");
        }
        release.send(()).unwrap();
        futures::executor::block_on(waiting.unwrap().receive()).unwrap();
        app.settle();
        if first.is_some() {
            run_sql(&app, refusing);
            app.key_press("enter");
            app.settle();
        }
        run_sql(&app, added);
        app.focus(inputs[2].0);
        app.key_press("enter");
        app.settle();

        let shown = shown.map(|(value, label)| (value.to_owned(), label.to_owned()));
        assert_eq!(shows(), shown);
        app.open(Route::Templates);
        app.open(Route::Human("h-maya".into()));
        assert_eq!(shows(), shown);
    }
}

#[test]
fn a_contact_email_edit_refused_as_outdated_stays_on_the_page() {
    let app = Harness::start();
    let field = |email: &str| {
        app.until(email, |tree| {
            let inputs = tree.root().items(Role::TextInput);
            let input = inputs.iter().find(|input| input.value() == Some(email));
            input.map(|input| input.id)
        })
    };
    let stored = || {
        folder_rows(
            &app,
            "SELECT json_extract(metadata_json, '$.additionalEmails') AS emails FROM humans WHERE id = 'h-maya'",
        )[0]["emails"]
            .clone()
    };
    folder_rows(
        &app,
        r#"UPDATE humans SET metadata_json = '{"additionalEmails":["a@x.example","b@x.example"]}' WHERE id = 'h-maya'"#,
    );
    app.open(Route::Human("h-maya".into()));
    app.focus(field("a@x.example"));
    app.key_press("end");
    app.keys(&["s"]);

    let (release, held) = futures::channel::oneshot::channel::<()>();
    let waiting = app.runtime.submit(move |services| async move {
        let replaced = r#"UPDATE humans SET metadata_json = '{"additionalEmails":["new@x.example","b@x.example"]}' WHERE id = 'h-maya'"#;
        services.executor.execute(replaced.into(), vec![]).await.unwrap();
        let _ = held.await;
        Ok(())
    });
    app.key_press("enter");
    release.send(()).unwrap();
    futures::executor::block_on(waiting.unwrap().receive()).unwrap();
    field("new@x.example");
    assert_eq!(stored(), r#"["new@x.example","b@x.example"]"#);

    app.focus(field("a@x.examples"));
    app.key_press("enter");
    assert_eq!(
        stored(),
        r#"["new@x.example","b@x.example","a@x.examples"]"#
    );

    let hold = |list: &'static str| {
        let (release, held) = futures::channel::oneshot::channel::<()>();
        let waiting = app.runtime.submit(move |services| async move {
            services
                .executor
                .execute(list.into(), vec![])
                .await
                .unwrap();
            let _ = held.await;
            Ok(())
        });
        (release, waiting.unwrap())
    };
    app.focus(field("new@x.example"));
    app.key_press("end");
    app.keys(&["s"]);
    let (release, replaced) = hold(
        r#"UPDATE humans SET metadata_json = '{"additionalEmails":["b@x.example"]}' WHERE id = 'h-maya'"#,
    );
    app.key_press("enter");
    app.focus(field("b@x.example"));
    app.key_press("end");
    app.keys(&["s"]);
    let (finish, restored) = hold(
        r#"UPDATE humans SET metadata_json = '{"additionalEmails":["b@x.example","new@x.example"]}' WHERE id = 'h-maya'"#,
    );
    app.key_press("enter");
    let refusals = || {
        let tree = app.tree();
        let alerts = tree.root().items(Role::Alert);
        alerts
            .iter()
            .filter(|alert| alert.label().contains("record changed"))
            .count()
    };
    let earlier = refusals();
    release.send(()).unwrap();
    futures::executor::block_on(replaced.receive()).unwrap();
    app.until("the second refusal", |_| {
        (refusals() > earlier).then_some(())
    });
    app.focus(field("new@x.examples"));
    app.key_press("enter");
    finish.send(()).unwrap();
    futures::executor::block_on(restored.receive()).unwrap();
    assert_eq!(
        stored(),
        r#"["b@x.examples","new@x.example","new@x.examples"]"#
    );
}

#[test]
fn a_refused_edit_does_not_make_a_note_forget_that_it_stopped_updating() {
    const STOPPED: &str =
        "This note stopped updating. Copy all its text to another app before you leave.";
    let app = Harness::start();
    run_sql(
        &app,
        r#"INSERT INTO sessions (id, title) VALUES ('stopped', 'Stopped');
         INSERT INTO session_documents (id, session_id, kind, body_format, body, updated_at)
         VALUES ('stopped', 'stopped', 'note', 'prosemirror_json',
             '{"type":"doc","content":[{"type":"bulletList","content":[{"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":"Only item"}]}]}]}]}',
             '2026-01-01T00:00:00.000Z');"#,
    );
    app.open(Route::Session(SessionId("stopped".into())));
    run_sql(
        &app,
        "UPDATE session_documents SET updated_at = CAST(x'ff' AS TEXT) WHERE id = 'stopped';",
    );
    let stopped = || {
        app.until("the stopped note", |tree| {
            tree.try_find(Role::Status, STOPPED).map(|_| ())
        })
    };
    stopped();
    app.focus(app.tree().root().items(Role::MultilineTextInput)[0].id);
    app.keys(&["tab"]);
    assert!(app.tree().try_find(Role::Status, STOPPED).is_none());
    app.keys(&["right"]);
    stopped();
}

#[test]
fn slash_commands_leave_another_slash_alone_after_a_merge_or_a_removed_attachment() {
    const MERGE: &str = "Merge nonoverlapping remote changes";
    for (target, texts) in [
        (MERGE, ["See             /", "", "Mine /"]),
        ("Remove attachment", ["Mine /", "See /code", ""]),
    ] {
        let app = Harness::start();
        if target == MERGE {
            run_sql(
                &app,
                r#"INSERT INTO session_documents (id, session_id, kind, body_format, body, updated_at)
                   VALUES ('hiring-summary', 's-hiring', 'summary', 'prosemirror_json',
                     '{"type":"doc","content":[
                       {"type":"heading","attrs":{"level":1},"content":[{"type":"text","text":"Hiring debrief"}]},
                       {"type":"paragraph","content":[{"type":"text","text":"See 12345"}]},
                       {"type":"paragraph"}]}',
                     '2026-01-01T00:00:01.000Z');
                   CREATE TRIGGER fail_text BEFORE UPDATE ON session_documents WHEN NEW.body LIKE '%Mine%'
                   BEGIN SELECT RAISE(ABORT, 'no such column'); END;"#,
            );
        } else {
            run_sql(
                &app,
                r#"INSERT INTO session_documents (id, session_id, kind, body_format, body, updated_at)
                   VALUES ('hiring-summary', 's-hiring', 'summary', 'prosemirror_json',
                     '{"type":"doc","content":[
                       {"type":"heading","attrs":{"level":1},"content":[{"type":"text","text":"Hiring debrief"}]},
                       {"type":"paragraph"},
                       {"type":"paragraph","content":[{"type":"text","text":"See /code"}]},
                       {"type":"fileAttachment","attrs":{"attachmentId":"missing","name":"plan.txt"}}]}',
                     '2026-01-01T00:00:01.000Z');"#,
            );
        }
        app.open(Route::Session(SessionId("s-hiring".into())));
        app.focus(app.tree().root().items(Role::MultilineTextInput)[0].id);
        app.keys(&["secondary-home", "down"]);
        if target == MERGE {
            app.keys(&["down"]);
        }
        app.keys(&["M", "i", "n", "e", "space", "/"]);
        if target == MERGE {
            app.until("the draft held back", |tree| {
                tree.try_find(Role::Button, "Unsaved · Retry save")
                    .map(|_| ())
            });
            run_sql(
                &app,
                "UPDATE session_documents
                 SET body = json_set(body, '$.content[1].content[0].text', 'See             /'),
                     updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
                 WHERE id = 'hiring-summary';",
            );
            app.until("the other version", |tree| {
                tree.try_find(Role::Button, MERGE).map(|_| ())
            });
            run_sql(&app, "DROP TRIGGER fail_text;");
        }
        let tree = app.tree();
        tree.find(Role::ListBox, "Commands");
        let button = tree.find(Role::Button, target).raw().bounds();
        app.click(center(button.unwrap()));
        app.until("the changed note", |tree| {
            tree.try_find(Role::Button, target).is_none().then_some(())
        });
        assert!(app.tree().try_find(Role::ListBox, "Commands").is_none());
        app.keys(&["enter"]);
        app.until("the untouched text", |_| {
            let stored = folder_rows(
                &app,
                "SELECT body FROM session_documents WHERE id = 'hiring-summary'",
            );
            let body: serde_json::Value =
                serde_json::from_str(stored[0]["body"].as_str().unwrap()).unwrap();
            let blocks = &body["content"].as_array().unwrap()[1..];
            (blocks.len() == texts.len()
                && blocks.iter().zip(texts).all(|(block, text)| {
                    block["type"] == "paragraph"
                        && block["content"][0]["text"].as_str().unwrap_or("") == text
                }))
            .then_some(())
        });
    }
}
