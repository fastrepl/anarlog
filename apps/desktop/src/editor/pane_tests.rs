use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
    sync::Arc,
    time::Duration,
};

use desktop_runtime::{
    CancellationToken, DocumentSnapshot, DocumentWatchEvent, OpenSession, Profile, RuntimeHandle,
    ServiceError, SessionId,
};
use futures::executor::block_on;
use gpui::{
    Context, Entity, ExternalPaths, FileDropEvent, Focusable, Modifiers, MouseButton, Render,
    TestAppContext, VisualTestContext, Window, div, point, prelude::*, px,
};
use serde_json::{Value, json};

use super::{
    EditorPane,
    document::{Document, inline_text},
    drop::SessionDrag,
    find::FindOptions,
    menu::{BlockCommand, EditorRequest},
    pane::{ConflictRemote, DocumentLifecycle, EditorReadOnlyReason, SyncState},
};
use crate::contracts::{EditorEvent, EditorInit, LaneContext};
use crate::test_support::wait_until;

struct Harness {
    editor: Entity<EditorPane>,
    passed: Rc<RefCell<Vec<PathBuf>>>,
    away: bool,
}

impl Render for Harness {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let passed = self.passed.clone();
        div()
            .id("note")
            .size_full()
            .flex()
            .on_drop(move |paths: &ExternalPaths, _, _| {
                passed.borrow_mut().extend(paths.paths().iter().cloned())
            })
            .child(div().id("timeline-note").w(px(100.)).h(px(40.)).on_drag(
                SessionDrag::new(SessionId("weekly".into()), "Weekly sync"),
                |drag, _, _, cx| cx.new(|_| drag.clone()),
            ))
            .when(!self.away, |view| {
                view.child(div().flex_1().h_full().child(self.editor.clone()))
            })
    }
}

struct Fixture {
    harness: Entity<Harness>,
    editor: Entity<EditorPane>,
    directory: tempfile::TempDir,
    _runtime: RuntimeHandle,
}

fn paragraph(text: &str) -> Value {
    json!({"type": "paragraph", "content": [{"type": "text", "text": text}]})
}

fn fixture(cx: &mut TestAppContext, content: Vec<Value>) -> (Fixture, &mut VisualTestContext) {
    cx.executor().allow_parking();
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("library.sqlite"),
    })
    .unwrap();
    block_on(ready.receive()).unwrap();
    let open = block_on(runtime.create_note("Drops".into()).unwrap().receive()).unwrap();
    let session = open.summary.id.clone();
    let document: DocumentSnapshot = open.note.unwrap();
    let context = LaneContext {
        runtime: runtime.clone(),
    };
    let passed = Rc::default();
    cx.update(crate::ui::theme::UiFonts::init);
    let (harness, cx) = cx.add_window_view(|window, cx| {
        let init = EditorInit {
            session_id: session.clone(),
            document,
            return_focus: cx.focus_handle(),
        };
        let editor = cx.new(|cx| EditorPane::new(context, init, window, cx));
        Harness {
            editor,
            passed,
            away: false,
        }
    });
    let editor = harness.read_with(cx, |harness, _| harness.editor.clone());
    settle(cx, |cx| {
        editor.read_with(cx, |editor, _| editor.model.is_some())
    });
    if !content.is_empty() {
        let fragment = Document::parse(
            json!({"type": "doc", "content": content})
                .to_string()
                .into(),
        );
        editor.update(cx, |editor, cx| {
            let model = editor.model.as_mut().unwrap();
            let before = model.revision;
            let result = model.replace_all(fragment.unwrap());
            editor.edited(before, result, cx);
        });
    }
    frame(cx);
    let fixture = Fixture {
        harness,
        editor,
        directory,
        _runtime: runtime,
    };
    (fixture, cx)
}

fn frame(cx: &mut VisualTestContext) {
    cx.update(|window, cx| window.draw(cx).clear(cx));
}

#[track_caller]
fn settle(cx: &mut VisualTestContext, done: impl Fn(&mut VisualTestContext) -> bool) {
    wait_until(cx.executor(), "the editor settle", || {
        frame(cx);
        cx.run_until_parked();
        done(cx)
    });
}

fn body(editor: &Entity<EditorPane>, cx: &mut VisualTestContext) -> Value {
    editor.read_with(cx, |editor, _| {
        serde_json::from_str(&editor.model.as_ref().unwrap().document.serialize().unwrap()).unwrap()
    })
}

fn texts(editor: &Entity<EditorPane>, cx: &mut VisualTestContext) -> Vec<String> {
    editor.read_with(cx, |editor, _| {
        let root = &editor.model.as_ref().unwrap().document.root;
        (0..root.children.len())
            .map(|index| inline_text(&root.children.get(index).unwrap().children))
            .collect()
    })
}

#[gpui::test]
fn replace_moves_to_the_next_match_and_replace_all_is_one_undo(cx: &mut TestAppContext) {
    let (fixture, cx) = fixture(
        cx,
        vec![
            paragraph("one fish two fish"),
            paragraph("red Fish blue fish"),
        ],
    );
    let editor = fixture.editor.clone();
    editor.update(cx, |editor, cx| {
        editor.find("fish", FindOptions::default(), cx)
    });
    assert_eq!(editor.update(cx, |editor, _| editor.find_status()), (0, 4));
    editor.update(cx, |editor, cx| {
        editor.find_step(true, cx);
        editor.replace_found("cat", false, cx);
    });
    assert_eq!(editor.update(cx, |editor, _| editor.find_status()), (1, 3));
    assert_eq!(
        texts(&editor, cx),
        ["one fish two cat", "red Fish blue fish"]
    );
    editor.update(cx, |editor, cx| {
        editor.find(
            "fish",
            FindOptions {
                case_sensitive: true,
                whole_word: false,
            },
            cx,
        );
        editor.replace_found("dog", true, cx);
    });
    assert_eq!(texts(&editor, cx), ["one dog two cat", "red Fish blue dog"]);
    assert_eq!(editor.update(cx, |editor, _| editor.find_status()), (0, 0));
    editor.update(cx, |editor, _| {
        editor.model.as_mut().unwrap().undo().unwrap()
    });
    assert_eq!(
        texts(&editor, cx),
        ["one fish two cat", "red Fish blue fish"]
    );
}

#[gpui::test]
fn undo_takes_back_a_run_of_typing_and_stops_at_a_pause(cx: &mut TestAppContext) {
    let (fixture, cx) = fixture(cx, vec![paragraph("replace")]);
    let editor = fixture.editor.clone();
    editor.update_in(cx, |editor, window, cx| editor.focus.focus(window, cx));
    cx.simulate_keystrokes("secondary-a");
    cx.simulate_input("alpha beta");
    cx.executor().advance_clock(Duration::from_millis(500));
    cx.simulate_input(" gamma");
    assert_eq!(texts(&editor, cx), ["alpha beta gamma"]);
    cx.simulate_keystrokes("secondary-z");
    assert_eq!(texts(&editor, cx), ["alpha beta"]);
    cx.simulate_keystrokes("secondary-z");
    assert_eq!(texts(&editor, cx), ["replace"]);
    cx.simulate_keystrokes("secondary-shift-z secondary-shift-z");
    assert_eq!(texts(&editor, cx), ["alpha beta gamma"]);
}

#[gpui::test]
fn undoing_typed_text_leaves_a_dictated_character_beside_it(cx: &mut TestAppContext) {
    let (fixture, cx) = fixture(cx, vec![]);
    let editor = fixture.editor.clone();
    editor.update_in(cx, |editor, window, cx| editor.focus.focus(window, cx));
    frame(cx);
    let focus = editor.read_with(cx, |editor, _| editor.focus.clone());
    cx.simulate_input("ab");
    assert!(cx.update(|window, cx| {
        crate::ui::input::TypeDictation::send(Some("네".into()), &focus, window, cx)
    }));
    cx.simulate_input("cd");
    assert_eq!(texts(&editor, cx), ["ab네cd"]);
    cx.simulate_keystrokes("secondary-z");
    assert_eq!(texts(&editor, cx), ["ab네"]);
    cx.simulate_keystrokes("secondary-z");
    assert_eq!(texts(&editor, cx), ["ab"]);
}

#[gpui::test]
fn a_dragged_timeline_note_drops_into_the_note_as_a_session_mention(cx: &mut TestAppContext) {
    let (fixture, cx) = fixture(cx, vec![paragraph("Agenda")]);
    let editor = fixture.editor.clone();
    let target = point(px(400.), px(20.));
    frame(cx);
    cx.simulate_mouse_down(
        point(px(50.), px(20.)),
        MouseButton::Left,
        Modifiers::none(),
    );
    for position in [point(px(60.), px(20.)), target] {
        frame(cx);
        cx.simulate_mouse_move(position, MouseButton::Left, Modifiers::none());
    }
    frame(cx);
    assert!(editor.read_with(cx, |editor, _| editor.drop_cursor.is_some()));
    cx.simulate_mouse_up(target, MouseButton::Left, Modifiers::none());
    let content = body(&editor, cx)["content"][0]["content"].clone();
    let mention = content
        .as_array()
        .unwrap()
        .iter()
        .position(|node| node["type"] == "mention-@")
        .expect("session mention");
    assert_eq!(
        content[mention]["attrs"],
        json!({"id": "weekly", "type": "session", "label": "Weekly sync"})
    );
    assert!(
        content[mention + 1]["text"]
            .as_str()
            .unwrap()
            .starts_with(' ')
    );
}

#[gpui::test]
fn dropped_files_attach_at_the_drop_but_a_lone_recording_goes_to_the_note(cx: &mut TestAppContext) {
    let (fixture, cx) = fixture(cx, vec![paragraph("Photos")]);
    let editor = fixture.editor.clone();
    let vault = fixture.directory.path().join("vault");
    editor.update(cx, |editor, cx| editor.configure_attachments(vault, cx));
    let drop = |cx: &mut VisualTestContext, paths: Vec<PathBuf>| {
        let position = point(px(400.), px(20.));
        frame(cx);
        cx.simulate_event(FileDropEvent::Entered {
            position,
            paths: ExternalPaths(paths.into()),
        });
        frame(cx);
        cx.simulate_event(FileDropEvent::Pending { position });
        frame(cx);
        cx.simulate_event(FileDropEvent::Submit { position });
    };

    let recording = fixture.directory.path().join("call.m4a");
    std::fs::write(&recording, b"audio").unwrap();
    drop(cx, vec![recording.clone()]);
    let passed = fixture
        .harness
        .read_with(cx, |harness, _| harness.passed.clone());
    assert_eq!(*passed.borrow(), std::slice::from_ref(&recording));

    let photo = fixture.directory.path().join("photo.png");
    std::fs::write(&photo, b"\x89PNG\r\n\x1a\n").unwrap();
    drop(cx, vec![photo.clone()]);
    settle(cx, |cx| {
        body(&editor, cx)["content"]
            .as_array()
            .unwrap()
            .iter()
            .any(|node| node["type"] == "image")
    });
    let image = body(&editor, cx)["content"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["type"] == "image")
        .cloned()
        .unwrap();
    assert_eq!(image["attrs"]["mimeType"], "image/png");
    assert!(
        image["attrs"]["attachmentId"]
            .as_str()
            .is_some_and(|id| !id.is_empty())
    );
    assert_eq!(passed.borrow().len(), 1);

    let session = editor.read_with(cx, |editor, _| editor.init.session_id.clone());
    drop(cx, vec![photo, recording]);
    let uploads = cx.update(|_, cx| crate::meeting::upload::Uploads::global(cx));
    settle(cx, |cx| {
        uploads.read_with(cx, |uploads, _| uploads.job(&session).is_some())
    });
    assert_eq!(passed.borrow().len(), 1);
}

#[gpui::test]
fn image_resizing_keeps_shipping_limits_and_stores_a_percentage(cx: &mut TestAppContext) {
    let (fixture, cx) = fixture(
        cx,
        vec![
            json!({"type": "image", "attrs": {"src": "https://example.com/a.png"}}),
            json!({"type": "paragraph"}),
        ],
    );
    let editor = fixture.editor.clone();
    let width = |cx: &mut VisualTestContext| {
        body(&editor, cx)["content"][0]["attrs"]["editorWidth"].clone()
    };
    let id = editor.read_with(cx, |editor, _| {
        editor
            .model
            .as_ref()
            .unwrap()
            .document
            .root
            .children
            .get(0)
            .unwrap()
            .id
    });
    for (delta, expected) in [(100., 63.), (-1000., 15.), (2000., 100.)] {
        editor.update(cx, |editor, cx| {
            editor.image_container_widths.insert(id, px(800.));
            editor.resize = Some(super::pane::ImageResize {
                id,
                start: 0,
                left: false,
                origin: px(0.),
                initial: px(400.),
                max: px(800.),
                width: px(400.),
            });
            editor.resize_move(px(delta), cx);
            editor.resize_commit(cx);
        });
        assert_eq!(width(cx), json!(expected));
    }
}

#[gpui::test]
fn pasted_images_fill_the_column_at_their_aspect_ratio(cx: &mut TestAppContext) {
    let (fixture, cx) = fixture(cx, vec![paragraph("Call")]);
    let editor = fixture.editor.clone();
    let vault = fixture.directory.path().join("vault");
    editor.update(cx, |editor, cx| editor.configure_attachments(vault, cx));
    for (width, height) in [(3000, 500), (200, 100)] {
        let mut png = Vec::new();
        image::RgbaImage::new(width, height)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        editor.update(cx, |editor, cx| {
            editor.paste_image(gpui::Image::from_bytes(gpui::ImageFormat::Png, png), cx)
        });
        settle(cx, |cx| {
            editor.read_with(cx, |editor, _| !editor.is_attachment_importing())
        });
    }
    let blocks = |cx: &mut VisualTestContext| {
        editor.read_with(cx, |editor, _| {
            let root = &editor.model.as_ref().unwrap().document.root;
            (0..root.children.len())
                .map(|index| root.children.get(index).unwrap())
                .filter(|node| node.kind() == "image")
                .map(|node| {
                    Some((
                        editor.image_widths.get(&node.id).copied()?,
                        editor.image_container_widths.get(&node.id).copied()?,
                        editor.image_bounds.get(&node.id)?.1.size.height,
                    ))
                })
                .collect::<Option<Vec<_>>>()
        })
    };
    settle(cx, |cx| {
        blocks(cx).is_some_and(|blocks| {
            blocks.len() == 2 && blocks.iter().all(|(_, _, height)| *height > px(4.))
        })
    });
    let blocks = blocks(cx).unwrap();
    let close = |a: gpui::Pixels, b: gpui::Pixels| (a - b).abs() < px(1.);
    let (wide, column, row) = blocks[0];
    assert!(column < px(3000.));
    assert!(
        close(wide, column) && close(row, wide / 6. + px(8.)),
        "a 6:1 screenshot is {wide:?} wide in a {column:?} column and a {row:?} row"
    );
    let (narrow, column, row) = blocks[1];
    assert!(
        close(narrow, px(200.)) && close(row, px(108.)),
        "a 200x100 image is {narrow:?} wide in a {column:?} column and a {row:?} row"
    );
}

struct ClosedIssues;

impl crate::workspace::task::Github for ClosedIssues {
    fn get(
        &self,
        _: String,
    ) -> futures::future::BoxFuture<'static, desktop_runtime::Result<Value>> {
        Box::pin(async { Ok(json!({"state": "closed"})) })
    }
}

#[gpui::test]
fn a_plain_click_on_a_github_chip_opens_its_task_tab_and_leaves_the_caret(cx: &mut TestAppContext) {
    cx.update(|cx| {
        cx.set_global(crate::workspace::task::GithubOverride(std::sync::Arc::new(
            ClosedIssues,
        )))
    });
    let chip = |kind: &str, number: u64| json!({"type": "appLink", "attrs": {"provider": "github", "kind": kind, "owner": "acme", "repo": "app", "number": number, "url": "https://github.com/acme/app"}});
    let (fixture, cx) = fixture(
        cx,
        vec![json!({"type": "paragraph", "content": [
            {"type": "text", "text": "Fix "}, chip("issue", 42), {"type": "text", "text": " and "}, chip("pull_request", 43)
        ]})],
    );
    let editor = fixture.editor.clone();
    let opened = Rc::new(RefCell::new(Vec::new()));
    cx.update(|_, cx| {
        let opened = opened.clone();
        cx.subscribe(&editor, move |_, request: &EditorRequest, _| {
            if let EditorRequest::OpenTask(route) = request {
                opened.borrow_mut().push(route.clone());
            }
        })
        .detach();
    });
    let laid_out = |cx: &mut VisualTestContext| {
        editor.read_with(cx, |editor, _| {
            editor.layouts.values().any(|layout| {
                layout
                    .row
                    .spans
                    .iter()
                    .any(|span| span.node.kind() == "appLink")
            })
        })
    };
    settle(cx, laid_out);
    let (target, caret) = editor.read_with(cx, |editor, _| {
        let layout = editor
            .layouts
            .values()
            .find(|layout| {
                layout
                    .row
                    .spans
                    .iter()
                    .any(|span| span.node.kind() == "appLink")
            })
            .expect("the paragraph is laid out");
        assert!(
            !layout.row.text.contains("appLink"),
            "the chip replaces the node's placeholder text"
        );
        let span = layout
            .row
            .spans
            .iter()
            .find(|span| span.node.kind() == "appLink")
            .unwrap();
        let start = layout.block_start + layout.row.start + span.position;
        let bounds = layout.bounds_for(start..start + span.units).unwrap();
        (bounds.center(), editor.model.as_ref().unwrap().selection)
    });
    cx.simulate_mouse_down(target, MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_up(target, MouseButton::Left, Modifiers::none());
    assert_eq!(
        opened.borrow().as_slice(),
        [crate::workspace::navigation::Route::Task(
            "github_issue:acme/app#42 github_pr:acme/app#43".into()
        )]
    );
    assert_eq!(
        editor.read_with(cx, |editor, _| editor.model.as_ref().unwrap().selection),
        caret
    );
}

#[gpui::test]
fn pasting_an_address_over_a_label_links_it_and_keeps_the_label(cx: &mut TestAppContext) {
    let address = "https://example.invalid/\u{c11c}\u{c6b8}?q=a_b#c";
    let content = vec![
        json!({"type": "paragraph", "content": [
            {"type": "text", "text": "See "},
            {"type": "text", "text": "\u{d68c}\u{c758} \u{1f600}", "marks": [{"type": "bold"}]},
            {"type": "text", "text": " notes"},
            {"type": "text", "text": "code", "marks": [{"type": "code"}]}
        ]}),
        paragraph("next"),
        paragraph("last"),
    ];
    let (fixture, cx) = fixture(cx, content);
    let editor = fixture.editor.clone();
    editor.update_in(cx, |editor, window, cx| editor.focus.focus(window, cx));
    let original = body(&editor, cx);
    let label = super::model::Selection {
        anchor: 16,
        head: 5,
    };
    let paste = |cx: &mut VisualTestContext, range: super::model::Selection, text: &str, keys| {
        editor.update(cx, |editor, _| editor.model.as_mut().unwrap().select(range));
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(text.into()));
        cx.simulate_keystrokes(keys);
        cx.run_until_parked();
    };

    paste(cx, label, &format!(" {address}\r\n"), "secondary-v");
    let link = json!({"type": "link", "attrs": {"href": address, "target": null}});
    let linked = body(&editor, cx);
    assert_eq!(
        linked["content"][0]["content"],
        json!([
            {"type": "text", "text": "See "},
            {"type": "text", "text": "\u{d68c}\u{c758} \u{1f600}", "marks": [{"type": "bold"}, link]},
            {"type": "text", "text": " notes", "marks": [link]},
            {"type": "text", "text": "code", "marks": [{"type": "code"}]}
        ])
    );
    cx.simulate_keystrokes("secondary-z");
    assert_eq!(body(&editor, cx), original);
    cx.simulate_keystrokes("secondary-shift-z");
    assert_eq!(body(&editor, cx), linked);
    cx.simulate_keystrokes("secondary-z");

    let to = |head| super::model::Selection { anchor: 5, head };
    for (range, text, keys) in [
        (label, address, "secondary-shift-v"),
        (to(20), address, "secondary-v"),
        (to(24), address, "secondary-v"),
        (
            super::model::Selection {
                anchor: 22,
                head: 30,
            },
            address,
            "secondary-v",
        ),
        (label, "https://a.invalid https://b.invalid", "secondary-v"),
        (label, "https://a.invalid,https://b.invalid", "secondary-v"),
        (label, "https://a.invalid@b.invalid", "secondary-v"),
        (label, "a.invalid", "secondary-v"),
        (label, "mailto:a@b.invalid", "secondary-v"),
    ] {
        paste(cx, range, text, keys);
        let pasted = body(&editor, cx);
        assert!(pasted.to_string().contains(text), "{text}");
        assert!(!pasted.to_string().contains("\"link\""), "{text}");
        cx.simulate_keystrokes("secondary-z");
        assert_eq!(body(&editor, cx), original);
    }
}

#[gpui::test]
fn pasting_an_address_over_another_address_leaves_no_old_address_behind(cx: &mut TestAppContext) {
    let address = "https://new.invalid/b";
    let (fixture, cx) = fixture(cx, vec![]);
    let editor = fixture.editor.clone();
    editor.update_in(cx, |editor, window, cx| editor.focus.focus(window, cx));
    for (label, replaced) in [
        ("https://old.invalid/a", true),
        ("old.invalid", true),
        ("(www.old.invalid/a?b=1),", true),
        ("\u{c608}\u{c0b0}.OLD.INVALID", true),
        ("see old.invalid", false),
        ("report.pdf", false),
        ("Node.js", false),
        ("1.\u{c548}\u{ac74}", false),
        ("e.g.", false),
        ("v1.2", false),
    ] {
        for linked in [false, true] {
            editor.update(cx, |editor, cx| {
                let model = editor.model.as_mut().unwrap();
                let before = model.revision;
                model.replace_all_plain_text(label).unwrap();
                model.select(super::model::Selection {
                    anchor: 1,
                    head: model.document.edge_caret(true),
                });
                if linked {
                    model.set_link("https://old.invalid/a").unwrap();
                }
                editor.edited(before, Ok(()), cx);
            });
            let before = body(&editor, cx);
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(address.into()));
            cx.simulate_keystrokes("secondary-v");
            cx.run_until_parked();
            let pasted = body(&editor, cx);
            assert_eq!(
                texts(&editor, cx),
                [if replaced { address } else { label }],
                "{label}"
            );
            let marks = &pasted["content"][0]["content"][0]["marks"];
            if replaced {
                assert!(marks.is_null(), "{label}");
            } else {
                assert_eq!(
                    marks,
                    &json!([{"type": "link", "attrs": {"href": address, "target": null}}]),
                    "{label}"
                );
            }
            cx.simulate_keystrokes("secondary-z");
            assert_eq!(body(&editor, cx), before);
            cx.simulate_keystrokes("secondary-shift-z");
            assert_eq!(body(&editor, cx), pasted);
        }
    }
}

#[test]
fn an_address_copied_as_html_links_only_when_it_shows_that_address() {
    let address = "https://example.invalid";
    for (html, same) in [
        (
            "<a href='https://example.invalid/'>https://example.invalid</a><br>",
            true,
        ),
        ("<div><b>https://example.invalid</b></div>", true),
        (
            "<a href='https://other.invalid'>https://example.invalid</a>",
            false,
        ),
        ("<a href='https://example.invalid'>Example</a>", false),
        (
            "<img src='https://example.invalid/a.png'>https://example.invalid",
            false,
        ),
    ] {
        let (fragment, _) = super::html::parse(html).unwrap();
        assert_eq!(
            super::clipboard::shows_only_address(&fragment, address),
            same,
            "{html}"
        );
    }
}

#[gpui::test]
fn a_rich_paste_into_code_keeps_every_copied_block(cx: &mut TestAppContext) {
    let (fixture, cx) = fixture(
        cx,
        vec![json!({"type": "codeBlock", "content": [{"type": "text", "text": "code"}]})],
    );
    let editor = fixture.editor.clone();
    let copied = Document::parse(
        json!({"type": "doc", "content": [paragraph("one"), paragraph("two")]})
            .to_string()
            .into(),
    )
    .unwrap();
    let everything = super::model::Selection {
        anchor: 0,
        head: copied.units(),
    };
    let payload = super::clipboard::copy(&copied, everything, "other").unwrap();
    editor.update(cx, |editor, cx| {
        let model = editor.model.as_mut().unwrap();
        model.select(super::model::Selection::caret(
            model.document.edge_caret(true),
        ));
        editor.paste(payload.text, Some(payload.metadata), true, cx);
    });
    cx.run_until_parked();
    assert_eq!(texts(&editor, cx), ["codeone\n\ntwo"]);
}

#[gpui::test]
fn a_code_paste_lands_only_if_the_selection_holds_while_it_is_prepared(cx: &mut TestAppContext) {
    let (fixture, cx) = fixture(
        cx,
        vec![json!({"type": "codeBlock", "content": [{"type": "text", "text": "code"}]})],
    );
    let editor = fixture.editor.clone();
    let end = editor.update(cx, |editor, cx| {
        let model = editor.model.as_mut().unwrap();
        let end = model.document.edge_caret(true);
        model.select(super::model::Selection::caret(end));
        editor.paste("\r\none\rtwo".into(), None, false, cx);
        end
    });
    cx.run_until_parked();
    assert_eq!(texts(&editor, cx), ["code\none\ntwo"]);
    editor.update(cx, |editor, cx| {
        editor.paste("three".into(), None, false, cx);
        let model = editor.model.as_mut().unwrap();
        model.select(super::model::Selection::caret(end - 1));
    });
    cx.run_until_parked();
    assert_eq!(texts(&editor, cx), ["code\none\ntwo"]);
    editor.update(cx, |editor, cx| {
        editor.paste("three".into(), None, false, cx);
        let model = editor.model.as_ref().unwrap();
        let (revision, selection) = (model.revision, model.selection);
        let remote = json!({"type": "doc", "content": [
            {"type": "codeBlock", "content": [{"type": "text", "text": "edit\none\ntwo"}]}
        ]});
        let mut model =
            super::model::EditorModel::new(Document::parse(remote.to_string().into()).unwrap());
        model.revision = revision;
        model.select(selection);
        editor.model = Some(model);
    });
    cx.run_until_parked();
    assert_eq!(texts(&editor, cx), ["edit\none\ntwo"]);
}

#[gpui::test]
fn image_resize_escape_cancels_and_clamps_to_narrow_container(cx: &mut TestAppContext) {
    let (fixture, cx) = fixture(
        cx,
        vec![
            json!({"type": "image", "attrs": {"src": "https://example.com/a.png", "editorWidth": 50}}),
            paragraph("below"),
        ],
    );
    let editor = fixture.editor.clone();
    let id = editor.read_with(cx, |editor, _| {
        editor
            .model
            .as_ref()
            .unwrap()
            .document
            .root
            .children
            .get(0)
            .unwrap()
            .id
    });

    editor.update_in(cx, |editor, window, cx| {
        editor.focus.focus(window, cx);
        editor.resize = Some(super::pane::ImageResize {
            id,
            start: 0,
            left: false,
            origin: px(0.),
            initial: px(400.),
            max: px(800.),
            width: px(600.),
        });
    });
    cx.simulate_keystrokes("escape");
    assert!(editor.read_with(cx, |editor, _| editor.resize.is_none()));
    assert_eq!(
        body(&editor, cx)["content"][0]["attrs"]["editorWidth"],
        json!(50)
    );

    editor.update(cx, |editor, cx| {
        editor.image_container_widths.insert(id, px(500.));
        editor.resize = Some(super::pane::ImageResize {
            id,
            start: 0,
            left: false,
            origin: px(0.),
            initial: px(300.),
            max: px(800.),
            width: px(300.),
        });
        editor.resize_move(px(1000.), cx);
        assert_eq!(editor.resize.as_ref().unwrap().max, px(500.));
        assert_eq!(editor.resize.as_ref().unwrap().width, px(500.));
        editor.resize_commit(cx);
    });
    assert_eq!(
        body(&editor, cx)["content"][0]["attrs"]["editorWidth"],
        json!(100.)
    );

    editor.update(cx, |editor, cx| {
        editor.image_container_widths.insert(id, px(500.));
        editor.resize = Some(super::pane::ImageResize {
            id,
            start: 0,
            left: false,
            origin: px(0.),
            initial: px(400.),
            max: px(800.),
            width: px(600.),
        });
        editor.resize_commit(cx);
    });
    assert_eq!(
        body(&editor, cx)["content"][0]["attrs"]["editorWidth"],
        json!(100.)
    );
}

struct StubSpellChecker {
    flagged: std::collections::HashSet<String>,
    ignored: std::sync::RwLock<std::collections::HashSet<String>>,
    learned: std::sync::RwLock<Vec<String>>,
}

impl StubSpellChecker {
    fn new(words: &[&str]) -> Self {
        Self {
            flagged: words.iter().map(|w| (*w).to_owned()).collect(),
            ignored: std::sync::RwLock::new(std::collections::HashSet::new()),
            learned: std::sync::RwLock::new(Vec::new()),
        }
    }
}

impl crate::platform::spellcheck::SpellChecker for StubSpellChecker {
    fn check(&self, text: &str) -> Vec<crate::platform::spellcheck::Misspelling> {
        let ignored = self.ignored.read().unwrap();
        crate::platform::spellcheck::tokenize_words(text)
            .into_iter()
            .filter(|r| {
                let word = &text[r.clone()];
                self.flagged.contains(word) && !ignored.contains(word)
            })
            .map(|range| crate::platform::spellcheck::Misspelling { range })
            .collect()
    }

    fn suggestions(&self, word: &str) -> Vec<String> {
        if word == "speling" {
            vec!["spelling".into()]
        } else {
            Vec::new()
        }
    }

    fn ignore(&self, word: &str) {
        self.ignored.write().unwrap().insert(word.to_owned());
    }

    fn learn(&self, word: &str) {
        self.ignored.write().unwrap().insert(word.to_owned());
        self.learned.write().unwrap().push(word.to_owned());
    }
}

#[gpui::test]
fn misspelled_words_paint_no_squiggle_and_keep_underlines(cx: &mut TestAppContext) {
    let (fixture, cx) = fixture(
        cx,
        vec![json!({"type": "paragraph", "content": [
            {"type": "text", "text": "speling and "},
            {"type": "text", "text": "underlined", "marks": [{"type": "underline"}]},
        ]})],
    );
    let editor = fixture.editor.clone();
    let stub = std::sync::Arc::new(StubSpellChecker::new(&["speling"]));
    editor.update(cx, |editor, cx| editor.set_spell_checker(stub, cx));
    let id = editor.read_with(cx, |editor, _| {
        let root = &editor.model.as_ref().unwrap().document.root;
        root.children.get(0).unwrap().id
    });
    settle(cx, |cx| {
        editor.read_with(cx, |editor, _| editor.row_misspellings(id).len() == 1)
    });
    frame(cx);
    let wavy: Vec<_> = cx.update(|window, _| {
        window
            .painted_underlines()
            .iter()
            .map(|underline| underline.wavy.as_bool())
            .collect()
    });
    assert_eq!(wavy, [false]);
}

#[gpui::test]
fn spellcheck_context_menu_replaces_ignores_learns_and_skips_code(cx: &mut TestAppContext) {
    let (fixture, cx) = fixture(
        cx,
        vec![
            paragraph("Fix speling and wrogn"),
            json!({"type": "codeBlock", "content": [{"type": "text", "text": "speling"}]}),
        ],
    );
    let editor = fixture.editor.clone();
    let stub = std::sync::Arc::new(StubSpellChecker::new(&["speling", "wrogn"]));
    editor.update(cx, |editor, cx| editor.set_spell_checker(stub.clone(), cx));

    let (para_id, code_id) = editor.read_with(cx, |editor, _| {
        let root = &editor.model.as_ref().unwrap().document.root;
        (
            root.children.get(0).unwrap().id,
            root.children.get(1).unwrap().id,
        )
    });
    settle(cx, |cx| {
        editor.read_with(cx, |editor, _| editor.row_misspellings(para_id).len() == 2)
    });
    assert!(editor.read_with(cx, |editor, _| editor.row_misspellings(code_id).is_empty()));

    let target = editor.read_with(cx, |editor, _| {
        let layout = editor.layouts.get(&para_id).unwrap();
        let rects = layout.byte_rects(4..11);
        rects[0].center()
    });
    cx.simulate_mouse_down(target, MouseButton::Right, Modifiers::none());
    cx.simulate_mouse_up(target, MouseButton::Right, Modifiers::none());
    let suggestions = editor.read_with(cx, |editor, _| {
        editor
            .spell_menu
            .as_ref()
            .expect("spell menu")
            .suggestions
            .clone()
    });
    assert_eq!(suggestions, ["spelling"]);

    editor.update_in(cx, |editor, window, cx| {
        editor.activate_spell_menu_selection(window, cx)
    });
    assert_eq!(texts(&editor, cx)[0], "Fix spelling and wrogn");

    settle(cx, |cx| {
        editor.read_with(cx, |editor, _| editor.row_misspellings(para_id).len() == 1)
    });
    let target = editor.read_with(cx, |editor, _| {
        let layout = editor.layouts.get(&para_id).unwrap();
        let start = layout.row.text.find("wrogn").unwrap();
        layout.byte_rects(start..start + 5)[0].center()
    });
    cx.simulate_mouse_down(target, MouseButton::Right, Modifiers::none());
    cx.simulate_mouse_up(target, MouseButton::Right, Modifiers::none());
    editor.update_in(cx, |editor, window, cx| editor.learn_spelling(window, cx));
    settle(cx, |cx| {
        editor.read_with(cx, |editor, _| editor.row_misspellings(para_id).is_empty())
    });
    assert_eq!(*stub.learned.read().unwrap(), ["wrogn"]);
}

fn right_click(editor: &Entity<EditorPane>, text: &str, cx: &mut VisualTestContext) {
    frame(cx);
    let target = editor.read_with(cx, |editor, _| {
        editor
            .layouts
            .values()
            .find_map(|layout| {
                let start = layout.row.text.find(text)?;
                Some(layout.byte_rects(start..start + text.len())[0].center())
            })
            .expect("text on screen")
    });
    cx.simulate_mouse_down(target, MouseButton::Right, Modifiers::none());
    cx.simulate_mouse_up(target, MouseButton::Right, Modifiers::none());
    frame(cx);
}

fn select_text(editor: &Entity<EditorPane>, text: &str, cx: &mut VisualTestContext) {
    editor.update_in(cx, |editor, window, cx| {
        editor.focus.focus(window, cx);
        let range = editor
            .layouts
            .values()
            .find_map(|layout| {
                let start = layout.row.text.find(text)?;
                let at = |byte| layout.block_start + layout.row.position(byte);
                Some(at(start)..at(start + text.len()))
            })
            .expect("text on screen");
        editor
            .model
            .as_mut()
            .unwrap()
            .select(super::model::Selection {
                anchor: range.end,
                head: range.start,
            });
    });
}

#[gpui::test]
fn right_click_menu_edits_only_the_chosen_text_and_undoes_in_one_step(cx: &mut TestAppContext) {
    let (fixture, cx) = fixture(cx, vec![paragraph("회의 alpha 👩‍👧 omega")]);
    let editor = fixture.editor.clone();
    let clipboard = |cx: &mut VisualTestContext| cx.read_from_clipboard()?.text();
    let selection = |cx: &mut VisualTestContext| {
        editor.read_with(cx, |e, _| e.model.as_ref().unwrap().selection)
    };

    select_text(&editor, "alpha 👩‍👧", cx);
    let selected = selection(cx);
    right_click(&editor, "alpha", cx);
    cx.simulate_keystrokes("x tab");
    right_click(&editor, "alpha", cx);
    cx.simulate_keystrokes("escape");
    assert_eq!(selection(cx), selected);
    assert_eq!(texts(&editor, cx), ["회의 alpha 👩‍👧 omega"]);

    right_click(&editor, "alpha", cx);
    cx.simulate_keystrokes("down enter");
    cx.run_until_parked();
    assert_eq!(clipboard(cx).as_deref(), Some("alpha 👩‍👧"));
    assert_eq!(texts(&editor, cx), ["회의  omega"]);
    cx.simulate_keystrokes("secondary-z");
    assert_eq!(texts(&editor, cx), ["회의 alpha 👩‍👧 omega"]);

    right_click(&editor, "omega", cx);
    assert!(selection(cx).is_empty());
    cx.simulate_keystrokes("down enter");
    cx.run_until_parked();
    assert_eq!(clipboard(cx).as_deref(), Some("alpha 👩‍👧"));
    assert_eq!(texts(&editor, cx), ["회의 alpha 👩‍👧 omalpha 👩‍👧ega"]);
}

#[gpui::test]
fn right_click_menu_copies_but_never_edits_a_read_only_note(cx: &mut TestAppContext) {
    let (fixture, cx) = fixture(cx, vec![paragraph("Guarded note")]);
    let editor = fixture.editor.clone();
    cx.write_to_clipboard(gpui::ClipboardItem::new_string("before".into()));

    select_text(&editor, "Guarded", cx);
    right_click(&editor, "Guarded", cx);
    editor.update(cx, |editor, cx| {
        editor.lock_read_only(super::EditorReadOnlyReason::WritersPaused, cx)
    });
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert_eq!(
        cx.read_from_clipboard().and_then(|item| item.text()),
        Some("before".into())
    );

    right_click(&editor, "Guarded", cx);
    cx.simulate_keystrokes("down enter");
    cx.run_until_parked();
    assert_eq!(
        cx.read_from_clipboard().and_then(|item| item.text()),
        Some("Guarded".into())
    );
    assert_eq!(texts(&editor, cx), ["Guarded note"]);
}

#[gpui::test]
fn right_click_menu_refuses_a_choice_after_the_selection_or_view_changes(cx: &mut TestAppContext) {
    let (fixture, cx) = fixture(cx, vec![paragraph("alpha beta gamma")]);
    let editor = fixture.editor.clone();
    let menu = |cx: &mut VisualTestContext| {
        select_text(&editor, "alpha", cx);
        right_click(&editor, "alpha", cx);
        editor.read_with(cx, |e, _| e.text_menu.as_ref().unwrap().target.clone())
    };
    let cut = |target: &super::pane::MenuTarget, cx: &mut VisualTestContext| {
        editor.update_in(cx, |e, window, cx| {
            e.choose_from_text_menu(target, 0, window, cx)
        });
        cx.run_until_parked();
        texts(&editor, cx)
    };

    let target = menu(cx);
    select_text(&editor, "gamma", cx);
    assert_eq!(cut(&target, cx), ["alpha beta gamma"]);

    let target = menu(cx);
    let show = |away, cx: &mut VisualTestContext| {
        fixture.harness.update(cx, |harness, cx| {
            harness.away = away;
            cx.notify();
        });
        frame(cx);
    };
    show(true, cx);
    assert_eq!(cut(&target, cx), ["alpha beta gamma"]);
    show(false, cx);
    assert_eq!(cut(&target, cx), [" beta gamma"]);
}

struct TitleAndEditorHarness {
    title: Entity<crate::ui::input::TextInput>,
    editor: Entity<EditorPane>,
}

impl Render for TitleAndEditorHarness {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("title-and-editor")
            .size_full()
            .flex()
            .flex_col()
            .child(self.title.clone())
            .child(div().flex_1().child(self.editor.clone()))
    }
}

#[gpui::test]
fn title_and_editor_focus_transitions_preserve_cursor_and_transfer_text(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("library.sqlite"),
    })
    .unwrap();
    block_on(ready.receive()).unwrap();
    let open = block_on(runtime.create_note("Focus".into()).unwrap().receive()).unwrap();
    let context = LaneContext {
        runtime: runtime.clone(),
    };
    cx.update(crate::ui::theme::UiFonts::init);

    let (harness, cx) = cx.add_window_view(|window, cx| {
        let title = cx.new(|cx| {
            let mut title_field = crate::ui::input::TextInput::new("Untitled", cx).breadcrumb();
            title_field.set_text("Hello world".into(), cx);
            title_field
        });
        let init = EditorInit {
            session_id: open.summary.id.clone(),
            document: open.note.unwrap(),
            return_focus: title.focus_handle(cx),
        };
        let editor = cx.new(|cx| EditorPane::new(context, init, window, cx));
        TitleAndEditorHarness { title, editor }
    });
    let (title, editor) = harness.read_with(cx, |h, _| (h.title.clone(), h.editor.clone()));
    settle(cx, |cx| editor.read_with(cx, |e, _| e.model.is_some()));
    editor.update(cx, |editor, cx| {
        let model = editor.model.as_mut().unwrap();
        let before = model.revision;
        let doc = Document::parse(
            json!({"type": "doc", "content": [paragraph("Body text")]})
                .to_string()
                .into(),
        )
        .unwrap();
        let res = model.replace_all(doc);
        editor.edited(before, res, cx);
    });
    frame(cx);

    title.update_in(cx, |title, window, cx| {
        title.focus_handle(cx).focus(window, cx);
        title.buffer.move_to(0, false);
    });
    cx.simulate_keystrokes("tab");
    frame(cx);
    assert!(cx.update(|window, cx| editor.read(cx).focus.is_focused(window)));

    cx.simulate_keystrokes("tab");
    frame(cx);
    assert!(cx.update(|window, cx| editor.read(cx).focus.is_focused(window)));
    assert!(editor.read_with(cx, |e, _| e.message.is_empty()));

    cx.simulate_keystrokes("shift-tab");
    frame(cx);
    assert!(cx.update(|window, cx| title.focus_handle(cx).is_focused(window)));

    title.update_in(cx, |title, window, cx| {
        title.focus_handle(cx).focus(window, cx);
        title.buffer.move_to(5, false);
    });
    cx.simulate_keystrokes("enter");
    frame(cx);
    assert_eq!(title.read_with(cx, |t, _| t.buffer.text.clone()), "Hello");
    assert_eq!(texts(&editor, cx)[0], " worldBody text");
    assert!(cx.update(|window, cx| editor.read(cx).focus.is_focused(window)));

    cx.simulate_keystrokes("up");
    frame(cx);
    assert!(cx.update(|window, cx| title.focus_handle(cx).is_focused(window)));
}

#[gpui::test]
fn a_wrapped_title_date_takes_clicks_at_the_title_end_and_no_arrow_stops(cx: &mut TestAppContext) {
    let title = json!({
        "type": "heading",
        "attrs": {"level": 1},
        "content": [{"type": "text", "text": "Design sync"}]
    });
    let (fixture, cx) = fixture(cx, vec![title, paragraph("Body")]);
    let editor = fixture.editor.clone();
    editor.update(cx, |editor, cx| {
        editor.title = Some("Design sync".into());
        editor.set_title_date(
            Some(crate::ui::input::TitleDate {
                title: "Design sync".into(),
                date: "Dec 28, 2026".into(),
            }),
            cx,
        );
    });
    cx.simulate_resize(gpui::size(gpui::px(260.), gpui::px(400.)));
    frame(cx);
    frame(cx);
    let head = |cx: &mut VisualTestContext| {
        editor.read_with(cx, |editor, _| {
            editor.model.as_ref().unwrap().selection.head
        })
    };
    let (start, end, date) = editor.read_with(cx, |editor, _| {
        let start = editor.model.as_ref().unwrap().document.first_caret();
        let layout = editor.layout_for(start).unwrap();
        let bounds = layout.layout.bounds();
        assert!(layout.last_text_row_center() < bounds.bottom() - layout.layout.line_height());
        let date = gpui::point(
            bounds.left() + gpui::px(1.),
            bounds.bottom() - layout.layout.line_height() / 2.,
        );
        (start, start + "Design sync".len(), date)
    });
    cx.simulate_click(date, gpui::Modifiers::none());
    frame(cx);
    assert_eq!(head(cx), end);
    cx.simulate_keystrokes("down");
    frame(cx);
    assert!(head(cx) > end);
    cx.simulate_keystrokes("home");
    frame(cx);
    cx.simulate_keystrokes("up");
    frame(cx);
    assert!((start..end).contains(&head(cx)));
}

#[gpui::test]
fn link_input_entity_commits_on_submit_prepopulates_and_dismisses(cx: &mut TestAppContext) {
    let (fixture, cx) = fixture(cx, vec![paragraph("visit anarlog")]);
    let editor = fixture.editor.clone();
    editor.update_in(cx, |editor, window, cx| {
        editor.focus.focus(window, cx);
        let model = editor.model.as_mut().unwrap();
        let start = model.document.edge_caret(false) + 6;
        model.select(super::model::Selection {
            anchor: start,
            head: start + 7,
        });
        editor.open_link_editor(window, cx);
    });
    frame(cx);
    let link_entity = editor.read_with(cx, |e, _| {
        e.link_input
            .as_ref()
            .expect("link input open")
            .input
            .clone()
    });
    assert!(cx.update(|window, cx| link_entity.focus_handle(cx).is_focused(window)));

    link_entity.update(cx, |input, cx| {
        input.set_text("https://anarlog.so".into(), cx)
    });
    cx.simulate_keystrokes("enter");
    frame(cx);
    assert!(editor.read_with(cx, |e, _| e.link_input.is_none()));
    assert!(cx.update(|window, cx| editor.read(cx).focus.is_focused(window)));
    assert_eq!(
        editor.read_with(cx, |e, _| e.model.as_ref().unwrap().active_link_href()),
        Some("https://anarlog.so".into())
    );

    editor.update_in(cx, |editor, window, cx| editor.open_link_editor(window, cx));
    frame(cx);
    let existing = editor.read_with(cx, |e, cx| {
        e.link_input
            .as_ref()
            .unwrap()
            .input
            .read(cx)
            .buffer
            .text
            .clone()
    });
    assert_eq!(existing, "https://anarlog.so");
    cx.simulate_keystrokes("escape");
    frame(cx);
    assert!(editor.read_with(cx, |e, _| e.link_input.is_none()));
    assert!(cx.update(|window, cx| editor.read(cx).focus.is_focused(window)));
}

#[gpui::test]
fn holding_enter_in_the_link_field_adds_the_link_and_no_lines(cx: &mut TestAppContext) {
    let (fixture, cx) = fixture(cx, vec![paragraph("visit anarlog today")]);
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    let editor = fixture.editor.clone();
    let enter = || gpui::Keystroke::parse("enter").unwrap();
    let down = |cx: &mut VisualTestContext, is_held: bool| {
        cx.simulate_event(gpui::KeyDownEvent {
            keystroke: enter(),
            is_held,
            prefer_character_input: false,
        });
        frame(cx);
    };
    let release = |cx: &mut VisualTestContext| {
        cx.simulate_event(gpui::KeyUpEvent { keystroke: enter() });
    };
    for repeats_are_marked in [true, false] {
        let hold = |cx: &mut VisualTestContext| {
            down(cx, false);
            for _ in 0..3 {
                cx.executor().advance_clock(Duration::from_millis(33));
                if !repeats_are_marked {
                    release(cx);
                }
                down(cx, repeats_are_marked);
            }
            release(cx);
            cx.executor().advance_clock(Duration::from_millis(50));
        };
        editor.update_in(cx, |e, window, cx| {
            let model = e.model.as_mut().unwrap();
            model.replace_all_plain_text("visit anarlog today").unwrap();
            let start = model.document.edge_caret(false);
            model.select(super::model::Selection {
                anchor: start + 6,
                head: start + 13,
            });
            e.open_link_editor(window, cx);
        });
        frame(cx);
        let input = editor.read_with(cx, |e, _| e.link_input.as_ref().unwrap().input.clone());
        input.update(cx, |i, cx| i.set_text("https://example.com".into(), cx));
        let blocks =
            |cx: &mut VisualTestContext| body(&editor, cx)["content"].as_array().unwrap().len();
        let before = blocks(cx);
        hold(cx);
        assert!(body(&editor, cx).to_string().contains("example.com"));
        assert_eq!(blocks(cx), before);
        hold(cx);
        assert_eq!(blocks(cx), before + 4);
    }
}

#[gpui::test]
fn a_link_field_never_links_a_note_that_was_replaced(cx: &mut TestAppContext) {
    let (fixture, cx) = fixture(cx, vec![paragraph("visit anarlog today")]);
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    let editor = fixture.editor.clone();
    let show = |cx: &mut VisualTestContext, text: &str| {
        let content = json!({"type": "doc", "content": [paragraph(text)]});
        let document = Document::parse(content.to_string().into()).unwrap();
        editor.update(cx, |e, cx| {
            e.replace_external_document(document, false, cx);
            let model = e.model.as_mut().unwrap();
            let start = model.document.edge_caret(false);
            model.select(super::model::Selection {
                anchor: start + 6,
                head: start + 13,
            });
            cx.notify();
        });
        body(&editor, cx)
    };
    show(cx, "visit anarlog today");
    editor.update_in(cx, |e, window, cx| e.open_link_editor(window, cx));
    frame(cx);
    let input = editor.read_with(cx, |e, _| e.link_input.as_ref().unwrap().input.clone());
    input.update(cx, |i, cx| i.set_text("https://example.com".into(), cx));
    let replaced = show(cx, "email support first");
    cx.simulate_keystrokes("enter");
    frame(cx);
    assert!(editor.read_with(cx, |e, _| e.link_input.is_none()));
    assert_eq!(body(&editor, cx), replaced);
}

#[gpui::test]
fn a_link_field_never_changes_text_it_was_not_opened_for(cx: &mut TestAppContext) {
    let (fixture, cx) = fixture(cx, vec![paragraph("visit anarlog today")]);
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    let editor = fixture.editor.clone();
    let start = editor.read_with(cx, |e, _| {
        e.model.as_ref().unwrap().document.edge_caret(false)
    });
    let select = |editor: &mut EditorPane, from: usize, to: usize| {
        editor
            .model
            .as_mut()
            .unwrap()
            .select(super::model::Selection {
                anchor: start + from,
                head: start + to,
            });
    };
    for change in ["selection", "text", "document", "read-only"] {
        for repaint in [false, true] {
            editor.update_in(cx, |e, window, cx| {
                select(e, 6, 13);
                e.open_link_editor(window, cx);
            });
            frame(cx);
            let input = editor.read_with(cx, |e, _| e.link_input.as_ref().unwrap().input.clone());
            input.update(cx, |i, cx| i.set_text("https://example.com".into(), cx));
            let change_note = |cx: &mut gpui::App| {
                editor.update(cx, |e, cx| {
                    match change {
                        "selection" => select(e, 14, 19),
                        "text" => {
                            let model = e.model.as_mut().unwrap();
                            let before = model.revision;
                            let result = model.replace(start..start, "please ");
                            select(e, 6, 13);
                            e.edited(before, result, cx);
                        }
                        "document" => {
                            let document = e.model.as_ref().unwrap().document.clone();
                            e.replace_external_document(document, false, cx);
                            select(e, 0, 5);
                        }
                        _ => {
                            e.set_read_only_reason(
                                super::pane::EditorReadOnlyReason::WritersPaused,
                                true,
                                cx,
                            );
                        }
                    }
                    cx.notify();
                    e.model.as_ref().unwrap().document.serialize().unwrap()
                })
            };
            let enter = gpui::Keystroke::parse("enter").unwrap();
            let changed = if repaint {
                let changed = cx.update(|_, cx| change_note(cx));
                frame(cx);
                cx.simulate_keystrokes("m enter");
                changed
            } else {
                cx.update(|window, cx| {
                    let changed = change_note(cx);
                    window.dispatch_keystroke(enter, cx);
                    changed
                })
            };
            frame(cx);
            assert!(
                cx.update(|window, cx| editor.read(cx).focus.is_focused(window)),
                "{change} {repaint}"
            );
            editor.update(cx, |e, cx| {
                assert!(e.link_input.is_none(), "{change}");
                e.set_read_only_reason(super::pane::EditorReadOnlyReason::WritersPaused, false, cx);
                let now = e.model.as_ref().unwrap().document.serialize().unwrap();
                assert_eq!(now, changed, "{change} {repaint}");
            });
        }
    }
}

#[gpui::test]
fn drag_scroll_sign_word_block_drag_and_cmd_a_shift_click(cx: &mut TestAppContext) {
    let viewport = gpui::Bounds::new(point(px(0.), px(100.)), gpui::size(px(400.), px(200.)));
    assert!(super::pane::drag_scroll_delta(px(80.), viewport) < px(0.));
    assert!(super::pane::drag_scroll_delta(px(320.), viewport) > px(0.));
    assert_eq!(super::pane::drag_scroll_delta(px(200.), viewport), px(0.));

    let (fixture, cx) = fixture(
        cx,
        vec![paragraph("alpha beta gamma"), paragraph("second block")],
    );
    let editor = fixture.editor.clone();
    let (p1_id, p2_id) = editor.read_with(cx, |editor, _| {
        let root = &editor.model.as_ref().unwrap().document.root;
        (
            root.children.get(0).unwrap().id,
            root.children.get(1).unwrap().id,
        )
    });
    settle(cx, |cx| {
        editor.read_with(cx, |e, _| {
            e.layouts.contains_key(&p1_id) && e.layouts.contains_key(&p2_id)
        })
    });

    let (pt_alpha, pt_gamma, pt_second) = editor.read_with(cx, |e, _| {
        let l1 = e.layouts.get(&p1_id).unwrap();
        let l2 = e.layouts.get(&p2_id).unwrap();
        (
            l1.byte_rects(0..5)[0].center(),
            l1.byte_rects(11..16)[0].center(),
            l2.byte_rects(0..6)[0].center(),
        )
    });
    cx.simulate_event(gpui::MouseDownEvent {
        position: pt_alpha,
        modifiers: Modifiers::none(),
        button: MouseButton::Left,
        click_count: 2,
        first_mouse: false,
    });
    cx.simulate_mouse_move(pt_gamma, MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_up(pt_gamma, MouseButton::Left, Modifiers::none());
    let sel = editor.read_with(cx, |e, _| e.model.as_ref().unwrap().selection);
    assert_eq!((sel.anchor, sel.head), (1, 17));

    cx.simulate_event(gpui::MouseDownEvent {
        position: pt_alpha,
        modifiers: Modifiers::none(),
        button: MouseButton::Left,
        click_count: 3,
        first_mouse: false,
    });
    cx.simulate_mouse_move(pt_second, MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_up(pt_second, MouseButton::Left, Modifiers::none());
    let sel = editor.read_with(cx, |e, _| e.model.as_ref().unwrap().selection);
    let end = editor.read_with(cx, |e, _| {
        e.model.as_ref().unwrap().document.edge_caret(true)
    });
    assert_eq!((sel.anchor, sel.head), (1, end));

    editor.update(cx, |e, _| {
        let model = e.model.as_mut().unwrap();
        model.select(super::model::Selection {
            anchor: 0,
            head: model.document.units(),
        });
    });
    cx.simulate_mouse_down(pt_second, MouseButton::Left, Modifiers::shift());
    cx.simulate_mouse_up(pt_second, MouseButton::Left, Modifiers::shift());
    let sel = editor.read_with(cx, |e, _| e.model.as_ref().unwrap().selection);
    assert_eq!(sel.anchor, 0);
    assert!(sel.head > 17);
    assert!(editor.read_with(cx, |e, _| e.message.is_empty()));
}

#[gpui::test]
fn accesskit_editor_actions_update_selection_and_plain_text(cx: &mut TestAppContext) {
    use crate::ui::a11y::TestA11ySink;

    let (fixture, cx) = fixture(cx, vec![paragraph("first line"), paragraph("second line")]);
    let editor = fixture.editor.clone();
    editor.update(cx, |editor, cx| {
        let model = editor.model.as_mut().unwrap();
        let before = model.revision;
        let res = model.replace_all_plain_text("one\ntwo");
        editor.edited(before, res, cx);
    });
    frame(cx);
    assert_eq!(texts(&editor, cx), ["one", "two"]);

    editor.update(cx, |editor, _| {
        let model = editor.model.as_mut().unwrap();
        let mut sink = TestA11ySink::new(gpui::Role::MultilineTextInput);
        let map = super::accessibility::emit_editor_a11y(
            &mut sink,
            &model.document,
            super::model::Selection { anchor: 1, head: 4 },
            &editor.layouts,
            1.0,
            false,
        );
        sink.assert_valid_tree();
        let emitted = sink.parent.text_selection().expect("text selection");
        assert_eq!(map.resolve(emitted.anchor), Some(1));
        assert_eq!(map.resolve(emitted.focus), Some(4));
        *editor.a11y_map.borrow_mut() = map;
        let run1 = sink.parent.children()[1];
        let a = editor
            .a11y_map
            .borrow()
            .resolve(gpui::accesskit::TextPosition {
                node: run1,
                character_index: 0,
            })
            .expect("second paragraph start");
        let b = editor
            .a11y_map
            .borrow()
            .resolve(gpui::accesskit::TextPosition {
                node: run1,
                character_index: 3,
            })
            .expect("second paragraph end");
        model.select(super::model::Selection { anchor: a, head: b });
        assert_eq!(
            super::clipboard::copy(&model.document, model.selection, "doc")
                .unwrap()
                .text,
            "two"
        );
    });
}

#[gpui::test]
fn drop_on_image_boundary_preserves_selection_and_block_drop_agrees_with_model(
    cx: &mut TestAppContext,
) {
    let (fixture, cx) = fixture(
        cx,
        vec![
            paragraph("keep selected"),
            json!({"type": "image", "attrs": {"src": "https://example.com/a.png"}}),
            paragraph("abcdef"),
        ],
    );
    let editor = fixture.editor.clone();
    let img_end = editor.read_with(cx, |e, _| {
        let doc = &e.model.as_ref().unwrap().document;
        doc.root.children.prefix(2)
    });
    editor.update(cx, |e, cx| {
        let model = e.model.as_mut().unwrap();
        model.select(super::model::Selection {
            anchor: 1,
            head: 14,
        });
        let preview = super::AttachmentPreview {
            id: "pdf-1".into(),
            path: std::sync::Arc::new(PathBuf::from("/tmp/spec.pdf")),
            name: "spec.pdf".into(),
            mime: "application/pdf".into(),
            size: 128,
            backup: None,
        };
        e.insert_attachments(
            vec![preview],
            Some(super::pane::DropTarget::BlockBoundary(img_end)),
            cx,
        );
    });
    let blocks = body(&editor, cx)["content"].as_array().unwrap().clone();
    assert_eq!(blocks[0]["content"][0]["text"], "keep selected");
    assert_eq!(blocks[1]["type"], "image");
    assert_eq!(blocks[2]["type"], "paragraph");
    assert_eq!(blocks[3]["type"], "fileAttachment");
    assert_eq!(blocks[4]["content"][0]["text"], "abcdef");

    editor.read_with(cx, |e, _| {
        let doc = &e.model.as_ref().unwrap().document;
        let para_idx = (0..doc.root.children.len())
            .find(|&i| {
                doc.root
                    .children
                    .get(i)
                    .is_some_and(|n| inline_text(&n.children) == "abcdef")
            })
            .unwrap();
        let para_start = doc.root.children.prefix(para_idx);
        assert_eq!(doc.top_level_drop_index(para_start + 2), para_idx);
        assert_eq!(doc.top_level_drop_index(para_start + 6), para_idx + 1);
    });
}

#[gpui::test]
fn title_enter_preserves_suffix_while_loading_and_splits_atom_only_notes(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("library.sqlite"),
    })
    .unwrap();
    block_on(ready.receive()).unwrap();
    let open = block_on(runtime.create_note("Project".into()).unwrap().receive()).unwrap();
    let context = LaneContext {
        runtime: runtime.clone(),
    };
    cx.update(crate::ui::theme::UiFonts::init);

    let (harness, cx) = cx.add_window_view(|window, cx| {
        let title = cx.new(|cx| {
            let mut field = crate::ui::input::TextInput::new("Untitled", cx).breadcrumb();
            field.set_text("Project notes".into(), cx);
            field
        });
        let init = EditorInit {
            session_id: open.summary.id.clone(),
            document: open.note.unwrap(),
            return_focus: title.focus_handle(cx),
        };
        let editor = cx.new(|cx| EditorPane::new(context, init, window, cx));
        TitleAndEditorHarness { title, editor }
    });
    let (title, editor) = harness.read_with(cx, |h, _| (h.title.clone(), h.editor.clone()));
    settle(cx, |cx| editor.read_with(cx, |e, _| e.model.is_some()));

    let saved_model = editor.update(cx, |e, _| e.model.take());
    frame(cx);
    title.update_in(cx, |t, window, cx| {
        t.focus_handle(cx).focus(window, cx);
        t.buffer.move_to(7, false);
    });
    cx.simulate_keystrokes("enter");
    frame(cx);
    assert_eq!(
        title.read_with(cx, |t, _| t.buffer.text.clone()),
        "Project notes"
    );

    editor.update(cx, |e, cx| {
        e.model = saved_model;
        let model = e.model.as_mut().unwrap();
        let before = model.revision;
        let doc = Document::parse(
            json!({"type": "doc", "content": [{"type": "horizontalRule"}]})
                .to_string()
                .into(),
        )
        .unwrap();
        let res = model.replace_all(doc);
        e.edited(before, res, cx);
    });
    frame(cx);
    title.update_in(cx, |t, window, cx| {
        t.focus_handle(cx).focus(window, cx);
        t.buffer.move_to(7, false);
    });
    cx.simulate_keystrokes("enter");
    frame(cx);
    assert_eq!(title.read_with(cx, |t, _| t.buffer.text.clone()), "Project");
    let content = body(&editor, cx)["content"].as_array().unwrap().clone();
    assert_eq!(content[0]["content"][0]["text"], " notes");
    assert_eq!(content[1]["type"], "horizontalRule");
    assert!(cx.update(|window, cx| editor.read(cx).focus.is_focused(window)));
}

#[gpui::test]
fn select_all_clears_selected_image_and_macos_shifted_list_shortcuts_work(cx: &mut TestAppContext) {
    let (fixture, cx) = fixture(
        cx,
        vec![
            json!({"type": "image", "attrs": {"src": "https://example.com/a.png"}}),
            paragraph("keep me"),
        ],
    );
    let editor = fixture.editor.clone();
    let img_id = editor.read_with(cx, |e, _| {
        e.model
            .as_ref()
            .unwrap()
            .document
            .root
            .children
            .get(0)
            .unwrap()
            .id
    });
    editor.update_in(cx, |e, window, cx| {
        e.focus.focus(window, cx);
        e.selected_image = Some((0, img_id));
    });
    cx.simulate_keystrokes("secondary-a");
    frame(cx);
    assert!(editor.read_with(cx, |e, _| e.selected_image.is_none()));
    cx.simulate_keystrokes("backspace");
    frame(cx);
    assert_eq!(texts(&editor, cx), [""]);

    editor.update_in(cx, |e, window, cx| {
        let model = e.model.as_mut().unwrap();
        let before = model.revision;
        let res = model.replace_all_plain_text("item");
        e.edited(before, res, cx);
        e.focus.focus(window, cx);
    });
    let mut secondary = Modifiers::none();
    if cfg!(target_os = "macos") {
        secondary.platform = true;
    } else {
        secondary.control = true;
    }
    for (key, expected) in [("&", "orderedList"), ("*", "bulletList"), ("(", "taskList")] {
        editor.update(cx, |e, cx| {
            let model = e.model.as_mut().unwrap();
            let before = model.revision;
            let res = model.replace_all_plain_text("item");
            e.edited(before, res, cx);
        });
        cx.simulate_event(gpui::KeyDownEvent {
            keystroke: gpui::Keystroke {
                modifiers: secondary,
                key: key.into(),
                key_char: None,
            },
            is_held: false,
            prefer_character_input: false,
        });
        frame(cx);
        assert_eq!(body(&editor, cx)["content"][0]["type"], expected);
    }
}

#[gpui::test]
fn secondary_enter_toggles_only_the_task_at_the_caret(cx: &mut TestAppContext) {
    use super::comment_anchors::ResolvedCommentAnchor;

    let task = |id: &str, status: &str, content: Vec<Value>| {
        json!({"type": "taskItem", "attrs": {"status": status, "checked": status == "done",
            "taskId": id, "taskItemId": format!("{id}-item")}, "content": content})
    };
    let list = |status: &str, nested: &str, text: &str| {
        json!({"type": "taskList", "content": [task("outer", status, vec![
            paragraph("합성 할 일"),
            json!({"type": "taskList", "content": [task("inner", nested, vec![paragraph(text)])]}),
        ])]})
    };
    let (fixture, cx) = fixture(
        cx,
        vec![list("in_progress", "todo", "Nested"), paragraph("last")],
    );
    let editor = fixture.editor.clone();
    caret_to_start(&editor, cx);
    let selection = |cx: &mut VisualTestContext| {
        editor.read_with(cx, |editor, _| editor.model.as_ref().unwrap().selection)
    };
    let saved = |cx: &mut VisualTestContext| body(&editor, cx)["content"][0].clone();

    let caret = selection(cx);
    cx.simulate_keystrokes("secondary-enter");
    assert_eq!(saved(cx), list("done", "todo", "Nested"));
    assert_eq!(selection(cx), caret);
    let held = cx.update(|_, cx| Modifiers::secondary_key(cx));
    cx.simulate_event(gpui::KeyDownEvent {
        keystroke: gpui::Keystroke {
            modifiers: held,
            key: "enter".into(),
            key_char: None,
        },
        is_held: true,
        prefer_character_input: false,
    });
    assert_eq!(saved(cx), list("done", "todo", "Nested"));
    cx.simulate_keystrokes("secondary-z");
    assert_eq!(saved(cx), list("in_progress", "todo", "Nested"));

    cx.simulate_keystrokes("down end");
    cx.simulate_input("!");
    let anchors = vec![ResolvedCommentAnchor {
        comment_id: "after".into(),
        from: selection(cx).head + 5,
        to: selection(cx).head + 7,
        added: None,
    }];
    editor.update(cx, |editor, cx| {
        editor.set_comment_anchors(anchors.clone(), cx)
    });
    cx.simulate_keystrokes("secondary-enter");
    assert_eq!(saved(cx), list("in_progress", "done", "Nested!"));
    assert_eq!(
        editor.read_with(cx, |editor, _| editor.comment_anchors().to_vec()),
        anchors
    );

    editor.update_in(cx, |editor, window, cx| {
        gpui::EntityInputHandler::replace_and_mark_text_in_range(
            editor, None, "한", None, window, cx,
        );
    });
    cx.simulate_keystrokes("secondary-enter");
    assert_eq!(saved(cx), list("in_progress", "done", "Nested!한"));
}

#[gpui::test]
fn secondary_enter_outside_one_task_row_still_splits(cx: &mut TestAppContext) {
    let task = json!({"type": "taskItem", "attrs": {"status": "todo", "checked": false,
        "taskId": "task", "taskItemId": "item"}, "content": [paragraph("Task"),
        {"type": "bulletList", "content": [{"type": "listItem", "content": [paragraph("Bullet")]}]}]});
    let (fixture, cx) = fixture(
        cx,
        vec![
            json!({"type": "taskList", "content": [task]}),
            paragraph("Plain"),
        ],
    );
    let editor = fixture.editor.clone();
    caret_to_start(&editor, cx);
    cx.simulate_keystrokes("down end secondary-enter");
    assert_eq!(
        body(&editor, cx)["content"][0]["content"][0]["content"][1]["content"][1],
        json!({"type": "listItem", "content": [{"type": "paragraph", "content": []}]})
    );
    cx.simulate_keystrokes("down end secondary-enter");
    assert_eq!(texts(&editor, cx)[1..], ["Plain", ""]);
    cx.simulate_keystrokes("secondary-home shift-down secondary-enter");
    assert!(!body(&editor, cx).to_string().contains(r#""status":"done""#));

    let only_task = json!({"type": "doc", "content": [{"type": "horizontalRule"},
        {"type": "taskList", "content": [{"type": "taskItem", "attrs": {"status": "todo", "checked": false,
            "taskId": "task", "taskItemId": "item"}, "content": [paragraph("Task")]}]}]});
    editor.update(cx, |editor, cx| {
        let model = editor.model.as_mut().unwrap();
        let before = model.revision;
        let document = Document::parse(only_task.to_string().into()).unwrap();
        let result = model.replace_all(document);
        editor.edited(before, result, cx);
    });
    cx.simulate_keystrokes("secondary-a secondary-enter");
    assert!(!body(&editor, cx).to_string().contains(r#""status":"done""#));
}

#[gpui::test]
fn windows_altgr_text_is_typed_instead_of_running_ctrl_shortcuts(cx: &mut TestAppContext) {
    let (fixture, cx) = fixture(cx, vec![paragraph("Note")]);
    let editor = fixture.editor.clone();
    editor.update_in(cx, |e, window, cx| {
        e.focus.focus(window, cx);
        let model = e.model.as_mut().unwrap();
        let end = model.document.edge_caret(true);
        model.select(super::model::Selection::caret(end));
    });
    let mut altgr = Modifiers {
        alt: true,
        ..Modifiers::none()
    };
    if cfg!(target_os = "macos") {
        altgr.platform = true;
    } else {
        altgr.control = true;
    }
    for (key, typed) in [("a", "ą"), ("2", "@")] {
        cx.simulate_event(gpui::KeyDownEvent {
            keystroke: gpui::Keystroke {
                modifiers: altgr,
                key: key.into(),
                key_char: Some(typed.into()),
            },
            is_held: false,
            prefer_character_input: true,
        });
        editor.update_in(cx, |e, window, cx| {
            gpui::EntityInputHandler::replace_text_in_range(e, None, typed, window, cx)
        });
        frame(cx);
    }
    assert_eq!(texts(&editor, cx), ["Noteą@"]);
    assert_eq!(body(&editor, cx)["content"][0]["type"], "paragraph");
}

#[gpui::test]
fn escape_after_the_linux_compose_key_cancels_it_and_stays_in_the_note(cx: &mut TestAppContext) {
    let (fixture, cx) = fixture(cx, vec![paragraph("Note")]);
    let editor = fixture.editor.clone();
    cx.update(|window, _| window.activate_window());
    editor.update_in(cx, |e, window, cx| e.focus.focus(window, cx));
    frame(cx);
    let press = |cx: &mut VisualTestContext, key: &str, composing: bool| {
        if composing {
            editor.update_in(cx, |e, window, cx| {
                gpui::EntityInputHandler::replace_and_mark_text_in_range(
                    e, None, "", None, window, cx,
                )
            });
        }
        cx.simulate_event(gpui::KeyDownEvent {
            keystroke: gpui::Keystroke {
                modifiers: Modifiers::none(),
                key: key.into(),
                key_char: None,
            },
            is_held: false,
            prefer_character_input: false,
        });
        frame(cx);
        editor.update_in(cx, |e, window, _| e.focus.is_focused(window))
    };
    for sequence in [
        &["multi_key"][..],
        &["multi_key", "'"],
        &["multi_key", "space"],
    ] {
        for key in sequence {
            press(cx, key, true);
        }
        assert!(press(cx, "escape", false));
    }
    press(cx, "multi_key", true);
    cx.deactivate_window();
    frame(cx);
    cx.update(|window, _| window.activate_window());
    frame(cx);
    assert!(!press(cx, "escape", false));
    editor.update_in(cx, |e, window, cx| e.focus.focus(window, cx));
    frame(cx);
    press(cx, "multi_key", true);
    press(cx, "left", false);
    assert!(!press(cx, "escape", false));
    assert_eq!(texts(&editor, cx), ["Note"]);
}

#[gpui::test]
fn native_spelling_pick_after_document_replacement_is_dropped(cx: &mut TestAppContext) {
    let shared = |text: &str| {
        let value = json!({"type": "doc", "content": [paragraph(text)]});
        Document::parse(value.to_string().into()).unwrap()
    };
    let (fixture, cx) = fixture(cx, vec![paragraph("Fix speling")]);
    let editor = fixture.editor.clone();
    editor.update(cx, |e, cx| {
        e.replace_external_document(shared("Fix speling"), false, cx)
    });
    let stub = std::sync::Arc::new(StubSpellChecker::new(&["speling"]));
    editor.update(cx, |e, cx| e.set_spell_checker(stub.clone(), cx));
    let para_id = editor.read_with(cx, |e, _| {
        e.model
            .as_ref()
            .unwrap()
            .document
            .root
            .children
            .get(0)
            .unwrap()
            .id
    });
    settle(cx, |cx| {
        editor.read_with(cx, |e, _| e.row_misspellings(para_id).len() == 1)
    });
    let target = editor.read_with(cx, |e, _| {
        e.layouts.get(&para_id).unwrap().byte_rects(4..11)[0].center()
    });
    cx.simulate_mouse_down(target, MouseButton::Right, Modifiers::none());
    cx.simulate_mouse_up(target, MouseButton::Right, Modifiers::none());
    let (menu, root) = editor.read_with(cx, |e, _| {
        let model = e.model.as_ref().unwrap();
        (
            e.spell_menu.clone().expect("spell menu"),
            model.document.root.clone(),
        )
    });
    assert_eq!(menu.revision, 0);
    editor.update_in(cx, |e, window, cx| {
        e.replace_external_document(shared("Unrelated shared text"), false, cx);
        e.choose_native_spelling(menu, &root, 0, window, cx);
    });
    assert_eq!(texts(&editor, cx), ["Unrelated shared text"]);
}

#[gpui::test]
fn spellcheck_discards_stale_menu_and_invalidates_on_formatting_and_generation(
    cx: &mut TestAppContext,
) {
    let (fixture, cx) = fixture(cx, vec![paragraph("Fix speling")]);
    let editor = fixture.editor.clone();
    let stub = std::sync::Arc::new(StubSpellChecker::new(&["speling"]));
    editor.update(cx, |e, cx| e.set_spell_checker(stub.clone(), cx));
    let para_id = editor.read_with(cx, |e, _| {
        e.model
            .as_ref()
            .unwrap()
            .document
            .root
            .children
            .get(0)
            .unwrap()
            .id
    });
    settle(cx, |cx| {
        editor.read_with(cx, |e, _| e.row_misspellings(para_id).len() == 1)
    });

    let target = editor.read_with(cx, |e, _| {
        e.layouts.get(&para_id).unwrap().byte_rects(4..11)[0].center()
    });
    cx.simulate_mouse_down(target, MouseButton::Right, Modifiers::none());
    cx.simulate_mouse_up(target, MouseButton::Right, Modifiers::none());
    assert!(editor.read_with(cx, |e, _| e.spell_menu.is_some()));

    editor.update_in(cx, |e, window, cx| {
        let model = e.model.as_mut().unwrap();
        model.replace(1..1, "Please ").unwrap();
        e.apply_spell_suggestion("spelling", window, cx);
    });
    assert_eq!(texts(&editor, cx)[0], "Please Fix speling");

    editor.update(cx, |e, cx| {
        let model = e.model.as_mut().unwrap();
        let before = model.revision;
        let res = model.replace_all_plain_text("Fix speling");
        e.edited(before, res, cx);
    });
    let para_id = editor.read_with(cx, |e, _| {
        e.model
            .as_ref()
            .unwrap()
            .document
            .root
            .children
            .get(0)
            .unwrap()
            .id
    });
    settle(cx, |cx| {
        editor.read_with(cx, |e, _| e.row_misspellings(para_id).len() == 1)
    });
    editor.update(cx, |e, cx| {
        let model = e.model.as_mut().unwrap();
        let before = model.revision;
        model.select(super::model::Selection {
            anchor: 5,
            head: 12,
        });
        let res = model.toggle_mark("code");
        e.edited(before, res, cx);
    });
    frame(cx);
    assert!(
        editor.read_with(cx, |e, _| e.row_misspellings(para_id).is_empty()),
        "code-formatted word must not retain cached misspelling underline"
    );

    editor.update(cx, |e, cx| {
        let model = e.model.as_mut().unwrap();
        let before = model.revision;
        let res = model.replace_all_plain_text("Fix speling");
        e.edited(before, res, cx);
    });
    let para_id = editor.read_with(cx, |e, _| {
        e.model
            .as_ref()
            .unwrap()
            .document
            .root
            .children
            .get(0)
            .unwrap()
            .id
    });
    settle(cx, |cx| {
        editor.read_with(cx, |e, _| e.row_misspellings(para_id).len() == 1)
    });
    editor.update(cx, |e, cx| {
        let model = e.model.as_mut().unwrap();
        let before = model.revision;
        model.select(super::model::Selection::caret(1));
        let res = model.set_block("codeBlock", None);
        e.edited(before, res, cx);
    });
    frame(cx);
    assert!(
        editor.read_with(cx, |e, _| e.row_misspellings(para_id).is_empty()),
        "codeBlock must not retain cached paragraph misspellings"
    );
}

#[gpui::test]
fn link_editor_defers_remote_reload_and_modifier_click_hits_last_glyph_and_hard_break_paints(
    cx: &mut TestAppContext,
) {
    let (fixture, cx) = fixture(
        cx,
        vec![
            json!({"type": "paragraph", "content": [
                {"type": "text", "text": "visit "},
                {"type": "text", "text": "anarlog", "marks": [{"type": "link", "attrs": {"href": "https://anarlog.so"}}]},
                {"type": "text", "text": " plain"}
            ]}),
            json!({"type": "paragraph", "content": [
                {"type": "text", "text": "a"},
                {"type": "hardBreak"},
                {"type": "text", "text": "b"}
            ]}),
        ],
    );
    let editor = fixture.editor.clone();
    let (p1_id, p2_id) = editor.read_with(cx, |e, _| {
        let root = &e.model.as_ref().unwrap().document.root;
        (
            root.children.get(0).unwrap().id,
            root.children.get(1).unwrap().id,
        )
    });
    settle(cx, |cx| {
        editor.read_with(cx, |e, _| {
            e.layouts.contains_key(&p1_id) && e.layouts.contains_key(&p2_id)
        })
    });

    editor.read_with(cx, |e, _| {
        let l2 = e.layouts.get(&p2_id).unwrap();
        let rects = l2.byte_rects(1..2);
        assert_eq!(rects.len(), 1);
        assert!(rects[0].size.width > px(0.));
    });

    let opened = Rc::new(RefCell::new(Vec::<String>::new()));
    let opened_sub = opened.clone();
    cx.update(|_, cx| {
        cx.subscribe(&editor, move |_, event, _| {
            if let crate::contracts::EditorEvent::OpenLink(url) = event {
                opened_sub.borrow_mut().push(url.to_string());
            }
        })
        .detach();
    });
    let right_edge_of_link = editor.read_with(cx, |e, _| {
        let l1 = e.layouts.get(&p1_id).unwrap();
        let rect = l1.byte_rects(6..13)[0];
        point(rect.right() - px(0.5), rect.center().y)
    });
    let mut secondary = Modifiers::none();
    if cfg!(target_os = "macos") {
        secondary.platform = true;
    } else {
        secondary.control = true;
    }
    cx.simulate_mouse_down(right_edge_of_link, MouseButton::Left, secondary);
    cx.simulate_mouse_up(right_edge_of_link, MouseButton::Left, secondary);
    assert_eq!(*opened.borrow(), ["https://anarlog.so"]);

    let flushed = editor.update(cx, |e, _| e.flush());
    block_on(flushed).unwrap().unwrap();
    settle(cx, |cx| editor.read_with(cx, |e, _| !e.is_dirty()));

    let mut remote_snapshot = editor.read_with(cx, |e, _| e.init.document.clone());
    remote_snapshot.observed_seq = None;
    remote_snapshot.updated_at = "2099-01-01T00:00:01.000Z".into();
    remote_snapshot.body = json!({"type": "doc", "content": [paragraph("remote body")]})
        .to_string()
        .into();

    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    editor.update_in(cx, |e, window, cx| {
        e.focus.focus(window, cx);
    });
    frame(cx);
    editor.update_in(cx, |e, window, cx| {
        e.apply_external_revision(remote_snapshot.clone(), window, cx);
        let model = e.model.as_mut().unwrap();
        model.select(super::model::Selection { anchor: 1, head: 6 });
        e.open_link_editor(window, cx);
    });
    frame(cx);
    assert_eq!(texts(&editor, cx)[0], "visit anarlog plain");
    let sel = editor.read_with(cx, |e, _| e.model.as_ref().unwrap().selection);
    assert_eq!((sel.anchor, sel.head), (1, 6));

    editor.update_in(cx, |e, window, cx| {
        e.init.return_focus.focus(window, cx);
    });
    frame(cx);
    assert!(editor.read_with(cx, |e, _| e.link_input.is_none()));
    settle(cx, |cx| texts(&editor, cx) == ["remote body"]);
    editor.read_with(cx, |e, _| {
        assert_eq!(
            e.message, "",
            "clean deferred remote reload must clear stale notice without showing a banner"
        );
    });

    let mut remote_snapshot_2 = remote_snapshot;
    remote_snapshot_2.observed_seq = None;
    remote_snapshot_2.updated_at = "2099-01-01T00:00:02.000Z".into();
    remote_snapshot_2.body = json!({"type": "doc", "content": [paragraph("remote body 2")]})
        .to_string()
        .into();
    editor.update_in(cx, |e, window, cx| {
        e.focus.focus(window, cx);
    });
    frame(cx);
    editor.update_in(cx, |e, window, cx| {
        e.apply_external_revision(remote_snapshot_2, window, cx);
        let model = e.model.as_mut().unwrap();
        model.select(super::model::Selection { anchor: 1, head: 7 });
        e.open_link_editor(window, cx);
    });
    frame(cx);
    let link_input = editor.read_with(cx, |e, _| e.link_input.as_ref().unwrap().input.clone());
    link_input.update(cx, |i, cx| i.set_text("https://example.com".into(), cx));
    cx.simulate_keystrokes("enter");
    frame(cx);
    assert_eq!(
        editor.read_with(cx, |e, _| e.model.as_ref().unwrap().active_link_href()),
        Some("https://example.com".into())
    );
}

#[gpui::test]
fn focused_blank_editor_takes_a_remote_revision_but_focused_text_defers_it(
    cx: &mut TestAppContext,
) {
    let (fixture, cx) = fixture(cx, vec![]);
    let editor = fixture.editor.clone();
    editor.update(cx, |e, _| e.take_remote_revisions_when_blank());
    let remote = |editor: &Entity<EditorPane>, cx: &mut VisualTestContext, at: &str, text: &str| {
        let mut snapshot = editor.read_with(cx, |e, _| e.init.document.clone());
        snapshot.observed_seq = None;
        snapshot.updated_at = at.into();
        snapshot.body = json!({"type": "doc", "content": [paragraph(text)]})
            .to_string()
            .into();
        snapshot
    };
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    editor.update_in(cx, |e, window, cx| e.focus.focus(window, cx));
    frame(cx);

    let brief = remote(&editor, cx, "2099-01-01T00:00:01.000Z", "Prepared brief");
    editor.update_in(cx, |e, window, cx| {
        e.apply_external_revision(brief, window, cx)
    });
    settle(cx, |cx| texts(&editor, cx) == ["Prepared brief"]);
    assert_eq!(editor.read_with(cx, |e, _| e.message.clone()), "");

    let newer = remote(&editor, cx, "2099-01-01T00:00:02.000Z", "Remote rewrite");
    editor.update_in(cx, |e, window, cx| {
        e.apply_external_revision(newer, window, cx)
    });
    frame(cx);
    cx.run_until_parked();
    assert_eq!(texts(&editor, cx), ["Prepared brief"]);
    assert!(editor.read_with(cx, |e, _| {
        e.message.starts_with("A remote revision is available")
    }));
}

#[gpui::test]
fn a_memo_cleared_by_hand_keeps_deferring_remote_revisions_while_focused(cx: &mut TestAppContext) {
    let (fixture, cx) = fixture(cx, vec![]);
    let editor = fixture.editor.clone();
    editor.update(cx, |e, _| e.take_remote_revisions_when_blank());
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    editor.update_in(cx, |e, window, cx| {
        e.focus.focus(window, cx);
        for text in ["My agenda", ""] {
            let model = e.model.as_mut().unwrap();
            let before = model.revision;
            let result = model.replace_all_plain_text(text);
            e.edited(before, result, cx);
        }
    });
    let flushed = editor.update(cx, |e, _| e.flush());
    block_on(flushed).unwrap().unwrap();
    settle(cx, |cx| {
        editor.read_with(cx, |e, _| !e.is_dirty() && e.is_pristine())
    });

    let mut remote = editor.read_with(cx, |e, _| e.init.document.clone());
    remote.observed_seq = None;
    remote.updated_at = "2099-01-01T00:00:01.000Z".into();
    remote.body = json!({"type": "doc", "content": [paragraph("Prepared brief")]})
        .to_string()
        .into();
    editor.update_in(cx, |e, window, cx| {
        e.apply_external_revision(remote, window, cx)
    });
    frame(cx);
    cx.run_until_parked();
    assert_eq!(texts(&editor, cx), [""]);
    assert!(editor.read_with(cx, |e, _| {
        e.message.starts_with("A remote revision is available")
    }));
}

#[gpui::test]
fn cut_after_select_all_and_shift_left_removes_leading_image_consistently(cx: &mut TestAppContext) {
    let (fixture, cx) = fixture(
        cx,
        vec![
            json!({"type": "image", "attrs": {"src": "https://example.com/a.png"}}),
            paragraph("abc"),
        ],
    );
    let editor = fixture.editor.clone();
    editor.update_in(cx, |e, window, cx| {
        e.focus.focus(window, cx);
    });
    cx.simulate_keystrokes("secondary-a");
    cx.simulate_keystrokes("shift-left");
    cx.simulate_keystrokes("secondary-x");
    frame(cx);

    let clip = cx.read_from_clipboard().expect("cut wrote clipboard");
    let meta = clip.metadata().expect("slice metadata");
    assert!(meta.contains("\"type\":\"image\""));
    assert_eq!(
        clip.text().as_deref(),
        Some("![](https://example.com/a.png)\n\nab")
    );

    let doc = body(&editor, cx);
    let blocks = doc["content"].as_array().unwrap();
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0]["type"], "paragraph");
    assert_eq!(texts(&editor, cx), ["c"]);
}

#[gpui::test]
fn dropping_attachment_onto_nested_image_inserts_into_list_item(cx: &mut TestAppContext) {
    let (fixture, cx) = fixture(
        cx,
        vec![json!({
            "type": "bulletList",
            "content": [{
                "type": "listItem",
                "content": [
                    paragraph("before"),
                    {"type": "image", "attrs": {"src": "https://example.com/nested.png"}},
                    paragraph("after")
                ]
            }]
        })],
    );
    let editor = fixture.editor.clone();
    let (img_id, img_pos, nested_img_end) = editor.read_with(cx, |e, _| {
        use super::sequence::Measured;
        let doc = &e.model.as_ref().unwrap().document;
        let node = doc.node(&[0, 0, 1]).unwrap();
        let pos = doc.position_at_path(&[0, 0, 1]).unwrap();
        (node.id, pos, pos + node.units())
    });
    settle(cx, |cx| {
        editor.read_with(cx, |e, _| e.image_bounds.contains_key(&img_id))
    });
    let img_bounds = editor.read_with(cx, |e, _| e.image_bounds.get(&img_id).unwrap().1);

    cx.simulate_mouse_down(img_bounds.center(), MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_move(
        point(img_bounds.center().x, img_bounds.top() - px(24.)),
        MouseButton::Left,
        Modifiers::none(),
    );
    assert!(
        !cx.update(|_, cx| cx.has_active_drag()),
        "nested image should not register a top-level BlockDrag"
    );
    cx.simulate_mouse_up(
        point(img_bounds.center().x, img_bounds.top() - px(24.)),
        MouseButton::Left,
        Modifiers::none(),
    );

    let top_point = point(img_bounds.center().x, img_bounds.top() + px(1.));
    let bottom_point = point(img_bounds.center().x, img_bounds.bottom() - px(1.));
    let (top_target, bottom_target) = editor.read_with(cx, |e, _| {
        (e.drop_hit(top_point, true), e.drop_hit(bottom_point, true))
    });
    assert_eq!(
        top_target,
        Some(super::pane::DropTarget::BlockBoundary(img_pos))
    );
    assert_eq!(
        bottom_target,
        Some(super::pane::DropTarget::BlockBoundary(nested_img_end))
    );

    let preview = super::AttachmentPreview {
        id: "att-pdf".into(),
        name: "report.pdf".into(),
        mime: "application/pdf".into(),
        size: 12,
        path: std::sync::Arc::new(PathBuf::from("/tmp/report.pdf")),
        backup: None,
    };
    editor.update(cx, |e, cx| {
        e.insert_attachments(vec![preview], bottom_target, cx);
    });
    let doc = body(&editor, cx);
    let item_children = doc["content"][0]["content"][0]["content"]
        .as_array()
        .unwrap();
    assert_eq!(item_children.len(), 4);
    assert_eq!(item_children[1]["type"], "image");
    assert_eq!(item_children[2]["type"], "fileAttachment");
    assert_eq!(item_children[2]["attrs"]["attachmentId"], "att-pdf");
}

#[gpui::test]
fn partial_cut_across_image_only_first_cell_preserves_table_columns_and_failed_cut_keeps_clipboard(
    cx: &mut TestAppContext,
) {
    let (fixture, cx) = fixture(
        cx,
        vec![json!({
            "type": "table",
            "content": [
                {
                    "type": "tableRow",
                    "content": [
                        {
                            "type": "tableCell",
                            "attrs": {"colspan": 1, "rowspan": 1, "colwidth": [120]},
                            "content": [{"type": "image", "attrs": {"src": "https://example.com/a.png"}}]
                        },
                        {
                            "type": "tableCell",
                            "content": [paragraph("ab")]
                        }
                    ]
                },
                {
                    "type": "tableRow",
                    "content": [
                        {"type": "tableCell", "content": [paragraph("c")]},
                        {"type": "tableCell", "content": [paragraph("d")]}
                    ]
                }
            ]
        })],
    );
    let editor = fixture.editor.clone();
    editor.update_in(cx, |e, window, cx| {
        e.focus.focus(window, cx);
    });
    cx.simulate_keystrokes("secondary-a");
    for _ in 0..5 {
        cx.simulate_keystrokes("shift-left");
    }
    cx.simulate_keystrokes("secondary-x");
    frame(cx);

    let clip = cx.read_from_clipboard().expect("cut wrote clipboard");
    assert!(clip.metadata().unwrap().contains("\"type\":\"image\""));
    assert_eq!(
        clip.text().as_deref(),
        Some("![](https://example.com/a.png)\n\na")
    );

    let doc = body(&editor, cx);
    let rows = doc["content"][0]["content"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    let row0 = rows[0]["content"].as_array().unwrap();
    assert_eq!(
        row0.len(),
        2,
        "first row must retain both columns: {row0:?}"
    );
    assert_eq!(row0[0]["type"], "tableCell");
    assert_eq!(
        row0[0]["attrs"],
        json!({"colspan": 1, "rowspan": 1, "colwidth": [120]})
    );
    assert_eq!(
        row0[0]["content"],
        json!([{"type": "paragraph", "content": []}])
    );
    assert_eq!(row0[1]["content"][0]["content"][0]["text"], "b");
    let row1 = rows[1]["content"].as_array().unwrap();
    assert_eq!(row1.len(), 2);
    assert_eq!(row1[0]["content"][0]["content"][0]["text"], "c");
    assert_eq!(row1[1]["content"][0]["content"][0]["text"], "d");

    cx.write_to_clipboard(gpui::ClipboardItem::new_string("keep-clipboard".into()));
    editor.update_in(cx, |e, window, cx| {
        let model = e.model.as_mut().unwrap();
        let before = model.revision;
        let doc = Document::parse(
            json!({
                "type": "doc",
                "content": [
                    {"type": "futureWidget"},
                    paragraph("ab")
                ]
            })
            .to_string()
            .into(),
        )
        .unwrap();
        let res = model.replace_all(doc);
        e.edited(before, res, cx);
        e.focus.focus(window, cx);
    });
    cx.simulate_keystrokes("secondary-a");
    cx.simulate_keystrokes("shift-left");
    cx.simulate_keystrokes("secondary-x");
    frame(cx);
    assert_eq!(
        cx.read_from_clipboard().and_then(|item| item.text()),
        Some("keep-clipboard".into())
    );
    let doc = body(&editor, cx);
    assert_eq!(doc["content"][0]["type"], "futureWidget");
    assert_eq!(doc["content"][1]["content"][0]["text"], "ab");
}

#[gpui::test]
fn toggling_note_attachment_cloud_backup_updates_db_jobs_and_editor_state(cx: &mut TestAppContext) {
    let (fixture, cx) = fixture(cx, vec![paragraph("Attachments")]);
    let harness = fixture.harness.clone();
    let editor = fixture.editor.clone();
    let runtime = fixture._runtime.clone();
    let vault = fixture.directory.path().join("vault");
    let session = editor.read_with(cx, |editor, _| editor.init.session_id.clone());

    let pro_account = || crate::product::account::Account {
        user: Some(crate::product::account::User {
            id: "user-1".into(),
            email: Some("owner@example.com".into()),
            created_at: None,
        }),
        claims: Some(crate::product::account::Claims {
            entitlements: vec!["hyprnote_pro".into()],
            ..Default::default()
        }),
        ..Default::default()
    };
    let downgraded_account = || crate::product::account::Account {
        user: Some(crate::product::account::User {
            id: "user-1".into(),
            email: Some("owner@example.com".into()),
            created_at: None,
        }),
        claims: None,
        ..Default::default()
    };

    let signed_out_account = || crate::product::account::Account::default();

    cx.update(|_, cx| {
        crate::product::account::set(pro_account(), cx);
        crate::product::cloud::attachments::set_cloud_sync_enabled(false, cx);
    });

    editor.update(cx, |editor, cx| {
        editor.configure_attachments(vault.clone(), cx);
    });
    let service = editor
        .read_with(cx, |editor, _| editor.attachment_service())
        .expect("configured attachment service");

    let source = fixture.directory.path().join("design-spec.pdf");
    std::fs::write(&source, b"%PDF-1.7-test-payload").unwrap();
    let imported = block_on(service.import(session.clone(), source)).unwrap();
    let doc_id = imported.id.clone();
    let catalog_id = imported
        .backup
        .as_ref()
        .expect("imported local attachment must carry catalog backup metadata")
        .catalog_id
        .clone();

    editor.update(cx, |editor, cx| {
        editor.insert_attachments(vec![imported], None, cx);
    });
    frame(cx);
    cx.update(|_, cx| crate::product::cloud::attachments::set_cloud_sync_enabled(true, cx));

    let object_key = format!("ws/{}.anb1", uuid::Uuid::new_v4());
    let upload_seen = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let delete_seen = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let fail_next_upload = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let fail_next_delete = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (release_upload_tx, release_upload_rx) = futures::channel::oneshot::channel::<()>();
    let (release_delete_tx, release_delete_rx) = futures::channel::oneshot::channel::<()>();
    let release_upload = std::sync::Arc::new(std::sync::Mutex::new(Some(release_upload_rx)));
    let release_delete = std::sync::Arc::new(std::sync::Mutex::new(Some(release_delete_rx)));
    let watcher_runtime = runtime.clone();
    let watcher_catalog_id = catalog_id.clone();
    let watcher_object_key = object_key.clone();
    let watcher_upload_seen = upload_seen.clone();
    let watcher_delete_seen = delete_seen.clone();
    let watcher_fail_upload = fail_next_upload.clone();
    let watcher_fail_delete = fail_next_delete.clone();
    harness.update(cx, |_, cx| {
        crate::application::attachment_sync::watch_passes(
            Duration::from_secs(60),
            cx,
            |_, cx| {
                let mode = cx.update(|cx| {
                    if !crate::product::account::current(cx).signed_in() {
                        return None;
                    }
                    Some(
                        if crate::product::account::is_pro(cx)
                            && crate::product::cloud::attachments::cloud_sync_enabled(cx)
                        {
                            crate::product::cloud::attachments::AttachmentSyncPassMode::Full
                        } else {
                            crate::product::cloud::attachments::AttachmentSyncPassMode::DeleteOnly
                        },
                    )
                });
                Box::pin(async move { mode })
            },
            |_, _| false,
            |_, _| Some(desktop_runtime::CancellationToken::new()),
            move |mode, _| {
                let runtime = watcher_runtime.clone();
                let catalog_id = watcher_catalog_id.clone();
                let object_key = watcher_object_key.clone();
                let upload_seen = watcher_upload_seen.clone();
                let delete_seen = watcher_delete_seen.clone();
                let fail_upload = watcher_fail_upload.clone();
                let fail_delete = watcher_fail_delete.clone();
                let release_upload = release_upload.clone();
                let release_delete = release_delete.clone();
                Box::pin(async move {
                    let check_id = catalog_id.clone();
                    let delete_only = mode
                        == crate::product::cloud::attachments::AttachmentSyncPassMode::DeleteOnly;
                    let pending_direction: Option<String> = runtime
                        .submit(move |services| async move {
                            let sql = if delete_only {
                                "SELECT direction FROM attachment_transfer_jobs
                                 WHERE attachment_id = ? AND direction = 'delete' AND phase = 'queued'
                                 ORDER BY created_at, id LIMIT 1"
                            } else {
                                "SELECT direction FROM attachment_transfer_jobs
                                 WHERE attachment_id = ? AND phase = 'queued'
                                 ORDER BY created_at, id LIMIT 1"
                            };
                            let direction: Option<String> = sqlx::query_scalar(sql)
                                .bind(&check_id)
                                .fetch_optional(services.db.pool())
                                .await
                                .unwrap();
                            Ok(direction)
                        })?
                        .receive()
                        .await?;
                    match pending_direction.as_deref() {
                        Some("upload") => {
                            if fail_upload.swap(false, std::sync::atomic::Ordering::AcqRel) {
                                let fail_id = catalog_id.clone();
                                runtime
                                    .submit(move |services| async move {
                                        sqlx::query(
                                            "UPDATE attachment_transfer_jobs
                                             SET phase = 'failed', last_error = 'HTTP 507 storage quota exceeded'
                                             WHERE attachment_id = ? AND direction = 'upload' AND phase = 'queued'",
                                        )
                                        .bind(&fail_id)
                                        .execute(services.db.pool())
                                        .await
                                        .unwrap();
                                        Ok(())
                                    })?
                                    .receive()
                                    .await?;
                                return Ok(
                                    crate::product::cloud::attachments::AttachmentSyncPassReport {
                                        processed: 1,
                                        queued: 0,
                                        uploaded: 0,
                                        deleted: 0,
                                        failed: 1,
                                        restored: Vec::new(),
                                    },
                                );
                            }
                            upload_seen.store(true, std::sync::atomic::Ordering::Release);
                            let rx = release_upload.lock().unwrap().take();
                            if let Some(rx) = rx {
                                let _ = rx.await;
                            }
                            let done_id = catalog_id.clone();
                            let done_key = object_key.clone();
                            runtime
                                .submit(move |services| async move {
                                    sqlx::query(
                                        "UPDATE session_attachments
                                         SET storage_kind = 'private_cloud', cloud_object_key = ?
                                         WHERE id = ?",
                                    )
                                    .bind(&done_key)
                                    .bind(&done_id)
                                    .execute(services.db.pool())
                                    .await
                                    .unwrap();
                                    sqlx::query(
                                        "UPDATE attachment_transfer_jobs
                                         SET phase = 'completed'
                                         WHERE attachment_id = ? AND direction = 'upload'",
                                    )
                                    .bind(&done_id)
                                    .execute(services.db.pool())
                                    .await
                                    .unwrap();
                                    Ok(())
                                })?
                                .receive()
                                .await?;
                            Ok(
                                crate::product::cloud::attachments::AttachmentSyncPassReport {
                                    processed: 1,
                                    queued: 0,
                                    uploaded: 1,
                                    deleted: 0,
                                    failed: 0,
                                    restored: Vec::new(),
                                },
                            )
                        }
                        Some("delete") => {
                            if fail_delete.swap(false, std::sync::atomic::Ordering::AcqRel) {
                                let fail_id = catalog_id.clone();
                                runtime
                                    .submit(move |services| async move {
                                        sqlx::query(
                                            "UPDATE attachment_transfer_jobs
                                             SET phase = 'failed', last_error = 'HTTP 400 delete rejected'
                                             WHERE attachment_id = ? AND direction = 'delete' AND phase = 'queued'",
                                        )
                                        .bind(&fail_id)
                                        .execute(services.db.pool())
                                        .await
                                        .unwrap();
                                        Ok(())
                                    })?
                                    .receive()
                                    .await?;
                                return Ok(
                                    crate::product::cloud::attachments::AttachmentSyncPassReport {
                                        processed: 1,
                                        queued: 0,
                                        uploaded: 0,
                                        deleted: 0,
                                        failed: 1,
                                        restored: Vec::new(),
                                    },
                                );
                            }
                            delete_seen.store(true, std::sync::atomic::Ordering::Release);
                            let rx = release_delete.lock().unwrap().take();
                            if let Some(rx) = rx {
                                let _ = rx.await;
                            }
                            let done_id = catalog_id.clone();
                            runtime
                                .submit(move |services| async move {
                                    sqlx::query(
                                        "UPDATE session_attachments
                                         SET storage_kind = 'local_file', cloud_object_key = ''
                                         WHERE id = ?",
                                    )
                                    .bind(&done_id)
                                    .execute(services.db.pool())
                                    .await
                                    .unwrap();
                                    sqlx::query(
                                        "UPDATE attachment_transfer_jobs
                                         SET phase = 'completed'
                                         WHERE attachment_id = ? AND direction = 'delete'",
                                    )
                                    .bind(&done_id)
                                    .execute(services.db.pool())
                                    .await
                                    .unwrap();
                                    Ok(())
                                })?
                                .receive()
                                .await?;
                            Ok(
                                crate::product::cloud::attachments::AttachmentSyncPassReport {
                                    processed: 1,
                                    queued: 0,
                                    uploaded: 0,
                                    deleted: 1,
                                    failed: 0,
                                    restored: Vec::new(),
                                },
                            )
                        }
                        _ => Ok(
                            crate::product::cloud::attachments::AttachmentSyncPassReport::default(),
                        ),
                    }
                })
            },
        );
    });
    cx.run_until_parked();

    let initial = editor
        .read_with(cx, |editor, _| {
            editor.attachment_backup_state(&doc_id).cloned()
        })
        .expect("cached backup state");
    assert!(!initial.enabled);
    assert!(!initial.backed_up);
    assert_eq!(initial.status(), super::AttachmentBackupStatus::LocalOnly);

    block_on(
        runtime
            .submit(|services| async move {
                sqlx::query(
                    "INSERT OR REPLACE INTO app_settings (id, value_json)
                     VALUES ('cloud_sync_enabled', 'false')",
                )
                .execute(services.db.pool())
                .await
                .unwrap();
                Ok(())
            })
            .unwrap()
            .receive(),
    )
    .unwrap();
    assert!(editor.read_with(cx, |editor, cx| editor.can_enable_cloud_backup(cx)));
    editor.update(cx, |editor, cx| {
        editor.toggle_attachment_cloud_backup(doc_id.clone(), catalog_id.clone(), true, cx);
    });
    settle(cx, |cx| {
        editor.read_with(cx, |editor, cx| {
            !editor.attachment_backup_pending(&doc_id) && !editor.can_enable_cloud_backup(cx)
        })
    });
    assert!(!cx.update(|_, cx| crate::product::cloud::attachments::cloud_sync_enabled(cx)));
    let check_id = catalog_id.clone();
    let (flag_persisted_off, jobs_persisted_off): (i64, i64) = block_on(
        runtime
            .submit(move |services| async move {
                let flag: i64 = sqlx::query_scalar(
                    "SELECT cloud_sync_enabled FROM session_attachments WHERE id = ?",
                )
                .bind(&check_id)
                .fetch_one(services.db.pool())
                .await
                .unwrap();
                let jobs: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM attachment_transfer_jobs WHERE attachment_id = ?",
                )
                .bind(&check_id)
                .fetch_one(services.db.pool())
                .await
                .unwrap();
                Ok((flag, jobs))
            })
            .unwrap()
            .receive(),
    )
    .unwrap();
    assert_eq!(flag_persisted_off, 0);
    assert_eq!(jobs_persisted_off, 0);

    block_on(
        runtime
            .submit(|services| async move {
                sqlx::query(
                    "INSERT OR REPLACE INTO app_settings (id, value_json)
                     VALUES ('cloud_sync_enabled', 'true')",
                )
                .execute(services.db.pool())
                .await
                .unwrap();
                Ok(())
            })
            .unwrap()
            .receive(),
    )
    .unwrap();
    cx.update(|_, cx| {
        crate::product::cloud::attachments::set_cloud_sync_enabled(true, cx);
    });
    frame(cx);

    fail_next_upload.store(true, std::sync::atomic::Ordering::Release);
    editor.update(cx, |editor, cx| {
        editor.toggle_attachment_cloud_backup(doc_id.clone(), catalog_id.clone(), true, cx);
    });
    settle(cx, |cx| {
        editor.read_with(cx, |editor, _| {
            !editor.attachment_backup_pending(&doc_id)
                && editor
                    .attachment_backup_state(&doc_id)
                    .is_some_and(|backup| backup.status() == super::AttachmentBackupStatus::Failed)
        })
    });
    let after_fail = editor
        .read_with(cx, |editor, _| {
            editor.attachment_backup_state(&doc_id).cloned()
        })
        .expect("failed backup state");
    assert!(after_fail.enabled);
    assert!(!after_fail.backed_up);
    assert!(after_fail.upload_failed);
    assert_eq!(after_fail.status(), super::AttachmentBackupStatus::Failed);

    editor.update(cx, |editor, cx| {
        editor.toggle_attachment_cloud_backup(doc_id.clone(), catalog_id.clone(), false, cx);
    });
    settle(cx, |cx| {
        editor.read_with(cx, |editor, _| {
            !editor.attachment_backup_pending(&doc_id)
                && editor
                    .attachment_backup_state(&doc_id)
                    .is_some_and(|backup| {
                        backup.status() == super::AttachmentBackupStatus::LocalOnly
                    })
        })
    });

    editor.update(cx, |editor, cx| {
        editor.toggle_attachment_cloud_backup(doc_id.clone(), catalog_id.clone(), true, cx);
    });
    settle(cx, |cx| {
        editor.read_with(cx, |editor, _| {
            !editor.attachment_backup_pending(&doc_id)
                && editor
                    .attachment_backup_state(&doc_id)
                    .is_some_and(|backup| backup.enabled)
        }) && upload_seen.load(std::sync::atomic::Ordering::Acquire)
    });

    let after_enable = editor
        .read_with(cx, |editor, _| {
            editor.attachment_backup_state(&doc_id).cloned()
        })
        .expect("refreshed backup state");
    assert!(after_enable.enabled);
    assert!(!after_enable.backed_up);
    assert!(after_enable.uploading);
    assert!(!after_enable.upload_failed);
    assert_eq!(
        after_enable.status(),
        super::AttachmentBackupStatus::Syncing
    );

    let check_id = catalog_id.clone();
    let (flag_on, upload_jobs): (i64, i64) = block_on(
        runtime
            .submit(move |services| async move {
                let flag: i64 = sqlx::query_scalar(
                    "SELECT cloud_sync_enabled FROM session_attachments WHERE id = ?",
                )
                .bind(&check_id)
                .fetch_one(services.db.pool())
                .await
                .unwrap();
                let jobs: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM attachment_transfer_jobs
                     WHERE attachment_id = ? AND direction = 'upload' AND phase = 'queued'",
                )
                .bind(&check_id)
                .fetch_one(services.db.pool())
                .await
                .unwrap();
                Ok((flag, jobs))
            })
            .unwrap()
            .receive(),
    )
    .unwrap();
    assert_eq!(flag_on, 1);
    assert_eq!(upload_jobs, 1);

    release_upload_tx.send(()).unwrap();
    settle(cx, |cx| {
        editor.read_with(cx, |editor, _| {
            editor
                .attachment_backup_state(&doc_id)
                .is_some_and(|backup| backup.status() == super::AttachmentBackupStatus::BackedUp)
        })
    });

    cx.update(|_, cx| {
        crate::product::account::set(signed_out_account(), cx);
    });
    frame(cx);
    assert!(!editor.read_with(cx, |editor, cx| editor.can_disable_cloud_backup(cx)));
    assert!(
        editor
            .read_with(cx, |editor, _| editor
                .rendered_attachment_backup_focus_handles())
            .is_empty()
    );
    editor.update(cx, |editor, cx| {
        editor.toggle_attachment_cloud_backup(doc_id.clone(), catalog_id.clone(), false, cx);
    });
    frame(cx);
    assert!(!editor.read_with(cx, |editor, _| editor.attachment_backup_pending(&doc_id)));

    cx.update(|_, cx| {
        crate::product::account::set(downgraded_account(), cx);
    });
    editor.update(cx, |editor, cx| {
        editor.lock_read_only(super::EditorReadOnlyReason::WritersPaused, cx);
    });
    frame(cx);
    assert!(!editor.read_with(cx, |editor, cx| editor.can_disable_cloud_backup(cx)));
    editor.update(cx, |editor, cx| {
        editor.toggle_attachment_cloud_backup(doc_id.clone(), catalog_id.clone(), false, cx);
    });
    frame(cx);
    assert!(!editor.read_with(cx, |editor, _| editor.attachment_backup_pending(&doc_id)));

    editor.update(cx, |editor, cx| {
        editor.unlock_read_only(super::EditorReadOnlyReason::WritersPaused, cx);
    });
    frame(cx);
    assert!(!editor.read_with(cx, |editor, cx| editor.can_enable_cloud_backup(cx)));
    assert!(editor.read_with(cx, |editor, cx| editor.can_disable_cloud_backup(cx)));
    assert_eq!(
        editor
            .read_with(cx, |editor, _| editor
                .rendered_attachment_backup_focus_handles())
            .len(),
        1,
        "downgraded signed-in owner must retain an interactive removal switch for an existing backup"
    );

    fail_next_delete.store(true, std::sync::atomic::Ordering::Release);
    editor.update(cx, |editor, cx| {
        editor.toggle_attachment_cloud_backup(doc_id.clone(), catalog_id.clone(), false, cx);
    });
    settle(cx, |cx| {
        editor.read_with(cx, |editor, _| {
            !editor.attachment_backup_pending(&doc_id)
                && editor
                    .attachment_backup_state(&doc_id)
                    .is_some_and(|backup| {
                        backup.status() == super::AttachmentBackupStatus::Failed
                            && backup.removal_failed()
                    })
        })
    });
    frame(cx);
    let failed_removal = editor
        .read_with(cx, |editor, _| {
            editor.attachment_backup_state(&doc_id).cloned()
        })
        .expect("failed removal state");
    assert!(!failed_removal.enabled);
    assert!(failed_removal.backed_up);
    assert!(failed_removal.delete_failed);
    assert!(editor.read_with(cx, |editor, cx| {
        editor.can_toggle_cloud_backup_for(&failed_removal, cx)
    }));
    assert_eq!(
        editor
            .read_with(cx, |editor, _| editor
                .rendered_attachment_backup_focus_handles())
            .len(),
        1,
        "downgraded signed-in owner must retain an interactive retry control when backup removal fails"
    );

    editor.update(cx, |editor, cx| {
        editor.toggle_attachment_cloud_backup(doc_id.clone(), catalog_id.clone(), false, cx);
    });
    settle(cx, |cx| {
        editor.read_with(cx, |editor, _| {
            !editor.attachment_backup_pending(&doc_id)
                && editor
                    .attachment_backup_state(&doc_id)
                    .is_some_and(|backup| {
                        backup.status() == super::AttachmentBackupStatus::Removing
                    })
        }) && delete_seen.load(std::sync::atomic::Ordering::Acquire)
    });

    let after_disable = editor
        .read_with(cx, |editor, _| {
            editor.attachment_backup_state(&doc_id).cloned()
        })
        .expect("refreshed disabled backup state");
    assert!(!after_disable.enabled);
    assert!(after_disable.backed_up);
    assert_eq!(
        after_disable.status(),
        super::AttachmentBackupStatus::Removing
    );
    frame(cx);
    assert!(
        editor
            .read_with(cx, |editor, _| editor
                .rendered_attachment_backup_focus_handles())
            .is_empty(),
        "downgraded owner must not get a re-enable switch while backup is removing"
    );

    let check_id = catalog_id.clone();
    let (flag_off, delete_jobs): (i64, i64) = block_on(
        runtime
            .submit(move |services| async move {
                let flag: i64 = sqlx::query_scalar(
                    "SELECT cloud_sync_enabled FROM session_attachments WHERE id = ?",
                )
                .bind(&check_id)
                .fetch_one(services.db.pool())
                .await
                .unwrap();
                let jobs: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM attachment_transfer_jobs
                     WHERE attachment_id = ? AND direction = 'delete' AND object_key = ?
                       AND phase = 'queued'",
                )
                .bind(&check_id)
                .bind(&object_key)
                .fetch_one(services.db.pool())
                .await
                .unwrap();
                Ok((flag, jobs))
            })
            .unwrap()
            .receive(),
    )
    .unwrap();
    assert_eq!(flag_off, 0);
    assert_eq!(delete_jobs, 1);

    release_delete_tx.send(()).unwrap();
    settle(cx, |cx| {
        editor.read_with(cx, |editor, _| {
            editor
                .attachment_backup_state(&doc_id)
                .is_some_and(|backup| backup.status() == super::AttachmentBackupStatus::LocalOnly)
        })
    });

    editor.update(cx, |editor, cx| {
        editor.toggle_attachment_cloud_backup(doc_id.clone(), catalog_id.clone(), true, cx);
    });
    frame(cx);
    assert!(!editor.read_with(cx, |editor, _| editor.attachment_backup_pending(&doc_id)));

    cx.update(|_, cx| {
        crate::product::account::set(pro_account(), cx);
    });
    editor.update(cx, |editor, cx| {
        editor.lock_read_only(super::EditorReadOnlyReason::WritersPaused, cx);
        editor.toggle_attachment_cloud_backup(doc_id.clone(), catalog_id.clone(), true, cx);
    });
    frame(cx);
    assert!(!editor.read_with(cx, |editor, _| editor.attachment_backup_pending(&doc_id)));
    let flag_readonly: i64 = block_on(
        runtime
            .submit(move |services| async move {
                Ok(sqlx::query_scalar(
                    "SELECT cloud_sync_enabled FROM session_attachments WHERE id = ?",
                )
                .bind(&catalog_id)
                .fetch_one(services.db.pool())
                .await
                .unwrap())
            })
            .unwrap()
            .receive(),
    )
    .unwrap();
    assert_eq!(flag_readonly, 0);
}

#[gpui::test]
fn pathless_attachment_with_failed_removal_keeps_retry_control_while_open_unavailable(
    cx: &mut TestAppContext,
) {
    let (fixture, cx) = fixture(cx, vec![paragraph("Missing local file opt-out")]);
    let editor = fixture.editor.clone();
    let runtime = fixture._runtime.clone();
    let vault = fixture.directory.path().join("vault");
    let session = editor.read_with(cx, |editor, _| editor.init.session_id.clone());

    let downgraded_account = crate::product::account::Account {
        user: Some(crate::product::account::User {
            id: "user-1".into(),
            email: Some("owner@example.com".into()),
            created_at: None,
        }),
        claims: Some(crate::product::account::Claims {
            entitlements: Vec::new(),
            ..Default::default()
        }),
        ..Default::default()
    };
    cx.update(|_, cx| {
        crate::product::account::set(downgraded_account.clone(), cx);
        crate::product::cloud::attachments::set_cloud_sync_enabled(false, cx);
    });

    editor.update(cx, |editor, cx| {
        editor.configure_attachments(vault.clone(), cx);
    });
    let service = editor
        .read_with(cx, |editor, _| editor.attachment_service())
        .expect("configured attachment service");

    let pdf_path = fixture.directory.path().join("missing-optout.pdf");
    std::fs::write(&pdf_path, b"%PDF-1.7-pathless-retry").unwrap();
    let imported = block_on(service.import(session.clone(), pdf_path)).unwrap();
    let doc_id = imported.id.clone();
    let catalog_id = imported
        .backup
        .as_ref()
        .expect("catalog backup state")
        .catalog_id
        .clone();
    let vault_copy_path = imported.path.as_ref().clone();

    editor.update(cx, |editor, cx| {
        editor.insert_attachments(vec![imported], None, cx);
    });
    frame(cx);

    std::fs::remove_file(&vault_copy_path).unwrap();
    let object_key = format!("ws/{}.anb1", uuid::Uuid::new_v4());
    {
        let att_id = catalog_id.clone();
        let sess_id = session.clone();
        let obj_key = object_key.clone();
        block_on(
            runtime
                .submit(move |services| async move {
                    sqlx::query(
                        "UPDATE session_attachments
                         SET storage_kind = 'private_cloud', cloud_object_key = ?, cloud_sync_enabled = 0
                         WHERE id = ?",
                    )
                    .bind(&obj_key)
                    .bind(&att_id)
                    .execute(services.db.pool())
                    .await
                    .unwrap();
                    sqlx::query(
                        "UPDATE attachment_local_state
                         SET availability = 'absent'
                         WHERE attachment_id = ?",
                    )
                    .bind(&att_id)
                    .execute(services.db.pool())
                    .await
                    .unwrap();
                    sqlx::query(
                        "INSERT INTO attachment_transfer_jobs (
                           id, attachment_id, session_id, workspace_id, direction,
                           expected_sha256, expected_size_bytes, object_key, phase, last_error
                         )
                         SELECT 'dl-preserve-failed', id, session_id, workspace_id, 'download',
                                sha256, size_bytes, cloud_object_key, 'failed', 'HTTP 500 download failed'
                         FROM session_attachments
                         WHERE id = ? AND session_id = ?",
                    )
                    .bind(&att_id)
                    .bind(sess_id.0.as_ref())
                    .execute(services.db.pool())
                    .await
                    .unwrap();
                    Ok(())
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
    }

    let next_gen =
        cx.update(|_, cx| crate::product::cloud::attachments::bump_attachments_synced(cx));
    editor.update(cx, |editor, cx| {
        let refreshed = service.clone().with_generation(next_gen);
        editor.set_attachment_service(refreshed, cx);
    });
    settle(cx, |cx| {
        editor.read_with(cx, |editor, _| {
            editor.attachment_preview_path(&doc_id).is_none()
                && editor
                    .attachment_backup_state(&doc_id)
                    .is_some_and(|backup| {
                        backup.status() == super::AttachmentBackupStatus::Failed
                            && backup.removal_failed()
                    })
        })
    });
    frame(cx);

    assert!(
        block_on(service.resolve(
            session.clone(),
            doc_id.clone(),
            desktop_runtime::CancellationToken::new(),
        ))
        .is_err(),
        "opening a pathless attachment must stay unavailable while the local file is missing"
    );
    let failed_backup = editor
        .read_with(cx, |editor, _| {
            editor.attachment_backup_state(&doc_id).cloned()
        })
        .expect("pathless attachment must keep cloud backup state");
    assert_eq!(
        failed_backup.status(),
        super::AttachmentBackupStatus::Failed
    );
    assert!(failed_backup.removal_failed());
    assert!(!failed_backup.enabled);
    assert!(failed_backup.backed_up);

    let failed_phase: String = block_on(
        runtime
            .submit(|services| async move {
                Ok(sqlx::query_scalar(
                    "SELECT phase FROM attachment_transfer_jobs WHERE id = 'dl-preserve-failed'",
                )
                .fetch_one(services.db.pool())
                .await
                .unwrap())
            })
            .unwrap()
            .receive(),
    )
    .unwrap();
    assert_eq!(failed_phase, "failed");

    let handles = editor.read_with(cx, |editor, _| {
        editor.rendered_attachment_backup_focus_handles()
    });
    assert_eq!(
        handles.len(),
        1,
        "eligible owner must get an interactive retry-removal control on the pathless error card"
    );

    editor.update_in(cx, |editor, window, cx| {
        editor.focus.focus(window, cx);
    });
    frame(cx);
    cx.simulate_keystrokes("tab");
    frame(cx);
    assert!(
        cx.update(|window, _| handles[0].is_focused(window)),
        "Tab must focus the retry-removal control on a pathless attachment error card"
    );
    cx.simulate_keystrokes("space");
    settle(cx, |cx| {
        editor.read_with(cx, |editor, _| {
            !editor.attachment_backup_pending(&doc_id)
                && editor
                    .attachment_backup_state(&doc_id)
                    .is_some_and(|backup| {
                        backup.status() == super::AttachmentBackupStatus::Removing
                            && !backup.removal_failed()
                    })
        })
    });

    assert!(
        editor.read_with(cx, |editor, _| editor
            .attachment_preview_path(&doc_id)
            .is_none()),
        "attachment must remain pathless until preservation download restores the local file"
    );
    assert_eq!(
        editor
            .read_with(cx, |editor, _| editor.document_attachment_node_ids())
            .len(),
        1,
        "retrying cloud backup removal must leave the attachment block in the document"
    );
    let check_id = catalog_id.clone();
    let (flag_after_retry, old_phase, queued_downloads): (i64, String, i64) = block_on(
        runtime
            .submit(move |services| async move {
                let flag: i64 = sqlx::query_scalar(
                    "SELECT cloud_sync_enabled FROM session_attachments WHERE id = ?",
                )
                .bind(&check_id)
                .fetch_one(services.db.pool())
                .await
                .unwrap();
                let old: String = sqlx::query_scalar(
                    "SELECT phase FROM attachment_transfer_jobs WHERE id = 'dl-preserve-failed'",
                )
                .fetch_one(services.db.pool())
                .await
                .unwrap();
                let queued: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM attachment_transfer_jobs
                     WHERE attachment_id = ? AND direction = 'download' AND phase = 'queued'",
                )
                .bind(&check_id)
                .fetch_one(services.db.pool())
                .await
                .unwrap();
                Ok((flag, old, queued))
            })
            .unwrap()
            .receive(),
    )
    .unwrap();
    assert_eq!(flag_after_retry, 0);
    assert_eq!(old_phase, "completed");
    assert_eq!(queued_downloads, 1);

    cx.update(|_, cx| {
        crate::product::account::set(crate::product::account::Account::default(), cx);
    });
    frame(cx);
    assert!(
        editor
            .read_with(cx, |editor, _| editor
                .rendered_attachment_backup_focus_handles())
            .is_empty()
    );
}

#[gpui::test]
fn keyboard_focus_and_local_only_image_expose_cloud_backup_switch_without_hover(
    cx: &mut TestAppContext,
) {
    const ONE_PX_PNG: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0a, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];

    let (fixture, cx) = fixture(cx, vec![paragraph("Keyboard attachments")]);
    let editor = fixture.editor.clone();
    let vault = fixture.directory.path().join("vault");
    let session = editor.read_with(cx, |editor, _| editor.init.session_id.clone());

    cx.update(|_, cx| {
        crate::product::account::set(
            crate::product::account::Account {
                user: Some(crate::product::account::User {
                    id: "user-1".into(),
                    email: Some("owner@example.com".into()),
                    created_at: None,
                }),
                claims: Some(crate::product::account::Claims {
                    entitlements: vec!["hyprnote_pro".into()],
                    ..Default::default()
                }),
                ..Default::default()
            },
            cx,
        );
        crate::product::cloud::attachments::set_cloud_sync_enabled(false, cx);
    });

    editor.update(cx, |editor, cx| {
        editor.configure_attachments(vault.clone(), cx);
    });
    let service = editor
        .read_with(cx, |editor, _| editor.attachment_service())
        .expect("configured attachment service");

    let pdf_path = fixture.directory.path().join("notes.pdf");
    std::fs::write(&pdf_path, b"%PDF-1.7-keyboard").unwrap();
    let imported_pdf = block_on(service.import(session.clone(), pdf_path)).unwrap();
    let pdf_doc_id = imported_pdf.id.clone();

    let png_path = fixture.directory.path().join("diagram.png");
    std::fs::write(&png_path, ONE_PX_PNG).unwrap();
    let imported_png = block_on(service.import(session.clone(), png_path)).unwrap();
    let png_doc_id = imported_png.id.clone();

    editor.update(cx, |editor, cx| {
        editor.insert_attachments(vec![imported_pdf, imported_png], None, cx);
    });
    frame(cx);
    cx.update(|_, cx| crate::product::cloud::attachments::set_cloud_sync_enabled(true, cx));

    assert!(editor.read_with(cx, |editor, _| editor.selected_image.is_none()));
    let handles = editor.read_with(cx, |editor, _| {
        editor.rendered_attachment_backup_focus_handles()
    });
    assert_eq!(
        handles.len(),
        2,
        "both file and LocalOnly image must render focusable backup controls without hover"
    );

    editor.update_in(cx, |editor, window, cx| {
        editor.focus.focus(window, cx);
    });
    frame(cx);
    cx.simulate_keystrokes("tab");
    frame(cx);
    assert!(
        cx.update(|window, _| handles[0].is_focused(window)),
        "Tab from editor must move focus to the first attachment backup switch"
    );

    cx.simulate_keystrokes("space");
    settle(cx, |cx| {
        editor.read_with(cx, |editor, _| {
            !editor.attachment_backup_pending(&pdf_doc_id)
                && editor
                    .attachment_backup_state(&pdf_doc_id)
                    .is_some_and(|backup| backup.enabled)
        })
    });

    cx.simulate_keystrokes("enter");
    settle(cx, |cx| {
        editor.read_with(cx, |editor, _| {
            !editor.attachment_backup_pending(&pdf_doc_id)
                && editor
                    .attachment_backup_state(&pdf_doc_id)
                    .is_some_and(|backup| !backup.enabled)
        })
    });

    cx.simulate_keystrokes("tab");
    frame(cx);
    assert!(
        cx.update(|window, _| handles[1].is_focused(window)),
        "Tab must reach the newly imported LocalOnly image backup switch without hover"
    );
    cx.simulate_keystrokes("space");
    settle(cx, |cx| {
        editor.read_with(cx, |editor, _| {
            !editor.attachment_backup_pending(&png_doc_id)
                && editor
                    .attachment_backup_state(&png_doc_id)
                    .is_some_and(|backup| backup.enabled)
        })
    });

    cx.simulate_keystrokes("shift-tab");
    frame(cx);
    assert!(cx.update(|window, _| handles[0].is_focused(window)));

    editor.update(cx, |editor, cx| {
        editor.lock_read_only(super::EditorReadOnlyReason::WritersPaused, cx);
    });
    frame(cx);
    assert!(
        editor
            .read_with(cx, |editor, _| editor
                .rendered_attachment_backup_focus_handles())
            .is_empty()
    );
}

#[gpui::test]
fn tab_reaches_offscreen_attachment_backup_switch_and_traverses_table_cell_attachments(
    cx: &mut TestAppContext,
) {
    const ONE_PX_PNG: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0a, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];

    let mut content: Vec<Value> = (0..60)
        .map(|index| paragraph(&format!("Long note paragraph {index}")))
        .collect();
    let (fixture, cx) = fixture(cx, content.clone());
    let editor = fixture.editor.clone();
    let vault = fixture.directory.path().join("vault");
    let session = editor.read_with(cx, |editor, _| editor.init.session_id.clone());

    cx.update(|_, cx| {
        crate::product::account::set(
            crate::product::account::Account {
                user: Some(crate::product::account::User {
                    id: "user-1".into(),
                    email: Some("owner@example.com".into()),
                    created_at: None,
                }),
                claims: Some(crate::product::account::Claims {
                    entitlements: vec!["hyprnote_pro".into()],
                    ..Default::default()
                }),
                ..Default::default()
            },
            cx,
        );
        crate::product::cloud::attachments::set_cloud_sync_enabled(true, cx);
    });

    editor.update(cx, |editor, cx| {
        editor.configure_attachments(vault.clone(), cx);
    });
    let service = editor
        .read_with(cx, |editor, _| editor.attachment_service())
        .expect("configured attachment service");

    let pdf1_path = fixture.directory.path().join("top.pdf");
    std::fs::write(&pdf1_path, b"%PDF-1.7-first").unwrap();
    let pdf1 = block_on(service.import(session.clone(), pdf1_path)).unwrap();

    let img_path = fixture.directory.path().join("cell.png");
    std::fs::write(&img_path, ONE_PX_PNG).unwrap();
    let cell_img = block_on(service.import(session.clone(), img_path)).unwrap();

    let pdf2_path = fixture.directory.path().join("bottom.pdf");
    std::fs::write(&pdf2_path, b"%PDF-1.7-second").unwrap();
    let pdf2 = block_on(service.import(session.clone(), pdf2_path)).unwrap();

    content.push(json!({
        "type": "fileAttachment",
        "attrs": {"attachmentId": pdf1.id, "name": pdf1.name, "mimeType": pdf1.mime, "size": pdf1.size}
    }));
    content.push(json!({
        "type": "table",
        "content": [{
            "type": "tableRow",
            "content": [{
                "type": "tableCell",
                "content": [{
                    "type": "image",
                    "attrs": {"attachmentId": cell_img.id, "alt": cell_img.name}
                }]
            }]
        }]
    }));
    content.push(json!({
        "type": "fileAttachment",
        "attrs": {"attachmentId": pdf2.id, "name": pdf2.name, "mimeType": pdf2.mime, "size": pdf2.size}
    }));
    content.push(paragraph("Trailing"));

    let doc = Document::parse(
        json!({"type": "doc", "content": content})
            .to_string()
            .into(),
    )
    .unwrap();
    editor.update(cx, |editor, cx| {
        let (before, result) = {
            let model = editor.model.as_mut().unwrap();
            let before = model.revision;
            let result = model.replace_all(doc);
            (before, result)
        };
        editor.edited(before, result, cx);
        editor
            .model
            .as_mut()
            .unwrap()
            .select(super::model::Selection::caret(1));
    });
    frame(cx);

    let node_ids = editor.read_with(cx, |editor, _| editor.document_attachment_node_ids());
    assert_eq!(
        node_ids.len(),
        3,
        "document must list pdf1, table image, pdf2"
    );
    assert!(
        editor
            .read_with(cx, |editor, _| editor
                .rendered_attachment_backup_focus_handles())
            .is_empty(),
        "attachments at bottom of long note should start offscreen and unrendered"
    );

    editor.update_in(cx, |editor, window, cx| {
        editor.focus.focus(window, cx);
    });
    frame(cx);
    cx.simulate_keystrokes("tab");
    settle(cx, |cx| {
        editor
            .read_with(cx, |editor, _| {
                editor.attachment_backup_focus_handle(node_ids[0])
            })
            .is_some_and(|handle| cx.update(|window, _| handle.is_focused(window)))
    });

    cx.simulate_keystrokes("tab");
    settle(cx, |cx| {
        editor
            .read_with(cx, |editor, _| {
                editor.attachment_backup_focus_handle(node_ids[1])
            })
            .is_some_and(|handle| cx.update(|window, _| handle.is_focused(window)))
    });

    cx.simulate_keystrokes("tab");
    settle(cx, |cx| {
        editor
            .read_with(cx, |editor, _| {
                editor.attachment_backup_focus_handle(node_ids[2])
            })
            .is_some_and(|handle| cx.update(|window, _| handle.is_focused(window)))
    });

    cx.simulate_keystrokes("shift-tab");
    settle(cx, |cx| {
        editor
            .read_with(cx, |editor, _| {
                editor.attachment_backup_focus_handle(node_ids[1])
            })
            .is_some_and(|handle| cx.update(|window, _| handle.is_focused(window)))
    });
    cx.simulate_keystrokes("shift-tab");
    settle(cx, |cx| {
        editor
            .read_with(cx, |editor, _| {
                editor.attachment_backup_focus_handle(node_ids[0])
            })
            .is_some_and(|handle| cx.update(|window, _| handle.is_focused(window)))
    });
}

#[gpui::test]
fn external_editors_leave_dropped_recordings_alone(cx: &mut TestAppContext) {
    cx.update(crate::ui::theme::UiFonts::init);
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("external.sqlite"),
    })
    .unwrap();
    block_on(ready.receive()).unwrap();
    let doc = Document::parse(
        json!({"type": "doc", "content": [paragraph("Prompt")]})
            .to_string()
            .into(),
    )
    .unwrap();
    let context = LaneContext {
        runtime: runtime.clone(),
    };
    let (editor, cx) = cx.add_window_view(|window, cx| {
        EditorPane::external(context, doc, false, cx.focus_handle(), window, cx)
    });
    let recording = directory.path().join("call.m4a");
    std::fs::write(&recording, b"audio").unwrap();
    let photo = directory.path().join("photo.png");
    std::fs::write(&photo, b"\x89PNG\r\n\x1a\n").unwrap();
    editor.update_in(cx, |editor, window, cx| {
        editor.drop_files(&[photo, recording], window, cx)
    });
    cx.run_until_parked();
    let session = editor.read_with(cx, |editor, _| editor.init.session_id.clone());
    let uploads = cx.update(|_, cx| crate::meeting::upload::Uploads::global(cx));
    assert!(uploads.read_with(cx, |uploads, _| uploads.job(&session).is_none()));
    drop(editor);
    block_on(runtime.shutdown()).unwrap();
}

#[gpui::test]
fn external_backend_supports_read_only_and_editable_modes_without_journal(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    cx.update(crate::ui::theme::UiFonts::init);
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("external.sqlite"),
    })
    .unwrap();
    block_on(ready.receive()).unwrap();

    let doc = Document::parse(
        json!({"type": "doc", "content": [paragraph("Shared read-only")]})
            .to_string()
            .into(),
    )
    .unwrap();
    let context = LaneContext {
        runtime: runtime.clone(),
    };
    let (editor, cx) = cx.add_window_view(|window, cx| {
        EditorPane::external(context, doc, true, cx.focus_handle(), window, cx)
    });
    assert!(editor.read_with(cx, |e, _| e.is_loaded()));
    assert_eq!(
        editor.read_with(cx, |e, _| e.backend()),
        super::pane::EditorBackend::External
    );
    assert!(editor.read_with(cx, |e, _| e.journal.is_none()));

    let changed = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let changed_ref = changed.clone();
    cx.update(|_, cx| {
        cx.subscribe(
            &editor,
            move |_, event: &super::comment_anchors::EditorExternalEvent, _| {
                let super::comment_anchors::EditorExternalEvent::Changed { revision } = event;
                changed_ref.borrow_mut().push(*revision);
            },
        )
        .detach();
    });

    editor.update(cx, |e, cx| {
        let model = e.model.as_mut().unwrap();
        let before = model.revision;
        let res = model.replace(1..1, "blocked");
        assert!(res.is_err());
        e.edited(before, res, cx);
    });
    assert!(changed.borrow().is_empty());

    let editable_doc = Document::parse(
        json!({"type": "doc", "content": [paragraph("Editable body")]})
            .to_string()
            .into(),
    )
    .unwrap();
    editor.update(cx, |e, cx| {
        e.replace_external_document(editable_doc, false, cx);
        let model = e.model.as_mut().unwrap();
        let before = model.revision;
        let res = model.replace(1..1, "Live ");
        assert!(res.is_ok());
        e.edited(before, res, cx);
    });
    cx.run_until_parked();
    assert_eq!(changed.borrow().len(), 1);
    assert!(editor.read_with(cx, |e, _| e.is_dirty()));
    assert_eq!(texts(&editor, cx), ["Live Editable body"]);

    let rev = changed.borrow()[0];
    editor.update(cx, |e, cx| e.mark_external_clean(rev, cx));
    assert!(!editor.read_with(cx, |e, _| e.is_dirty()));

    drop(editor);
    block_on(runtime.shutdown()).unwrap();
}

#[gpui::test]
fn comment_anchor_highlight_click_and_selection_comment_action_emit_events(
    cx: &mut TestAppContext,
) {
    use super::comment_anchors::{EditorCommentEvent, ResolvedCommentAnchor};

    let (fixture, cx) = fixture(cx, vec![paragraph("Alpha beta gamma")]);
    let editor = fixture.editor.clone();
    let p_id = editor.read_with(cx, |e, _| {
        e.model
            .as_ref()
            .unwrap()
            .document
            .root
            .children
            .get(0)
            .unwrap()
            .id
    });
    let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::<EditorCommentEvent>::new()));
    let events_ref = events.clone();
    cx.update(|_, cx| {
        cx.subscribe(&editor, move |_, event: &EditorCommentEvent, _| {
            events_ref.borrow_mut().push(event.clone());
        })
        .detach();
    });

    editor.update(cx, |e, cx| {
        e.set_can_comment(true, cx);
        e.set_comment_anchors(
            vec![ResolvedCommentAnchor {
                comment_id: "c-beta".into(),
                from: 7,
                to: 11,
                added: None,
            }],
            cx,
        );
    });
    settle(cx, |cx| {
        editor.read_with(cx, |e, _| e.layouts.contains_key(&p_id))
    });

    let beta_point = editor.read_with(cx, |e, _| {
        let layout = e.layouts.get(&p_id).expect("row layout");
        let rect = layout.line_rects(7, 11).into_iter().next().expect("rect");
        rect.center()
    });
    cx.simulate_mouse_down(beta_point, MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_up(beta_point, MouseButton::Left, Modifiers::none());
    cx.run_until_parked();

    assert_eq!(
        editor.read_with(cx, |e, _| e
            .active_comment_id()
            .map(|id| id.as_ref().to_owned())),
        Some("c-beta".into())
    );
    assert!(events.borrow().iter().any(|event| matches!(
        event,
        EditorCommentEvent::AnchorClicked { comment_ids, .. }
            if comment_ids.first().map(|s| s.as_ref()) == Some("c-beta")
    )));

    editor.update(cx, |e, cx| {
        e.model.as_mut().unwrap().select(super::model::Selection {
            anchor: 12,
            head: 17,
        });
        assert!(e.request_comment_on_selection(cx));
    });
    cx.run_until_parked();
    assert!(events.borrow().iter().any(|event| matches!(
        event,
        EditorCommentEvent::CommentSelectionRequested(anchor)
            if anchor.quote_exact == "gamma" && anchor.from_hint == Some(12) && anchor.to_hint == Some(17)
    )));

    editor.update(cx, |e, cx| {
        let model = e.model.as_mut().unwrap();
        let before = model.revision;
        let res = model.replace(1..1, "Lead ");
        e.edited(before, res, cx);
    });
    let remapped = editor.read_with(cx, |e, _| e.comment_anchors().to_vec());
    assert_eq!(remapped.len(), 1);
    assert_eq!((remapped[0].from, remapped[0].to), (12, 16));
}

#[gpui::test]
fn a11y_editor_map_preserves_soft_wrap_end_affinity_round_trip(cx: &mut TestAppContext) {
    use crate::ui::a11y::TestA11ySink;

    let long_line = "word ".repeat(45);
    let (fixture, cx) = fixture(cx, vec![paragraph(long_line.trim_end())]);
    let editor = fixture.editor.clone();
    let p_id = editor.read_with(cx, |e, _| {
        e.model
            .as_ref()
            .unwrap()
            .document
            .root
            .children
            .get(0)
            .unwrap()
            .id
    });
    settle(cx, |cx| {
        editor.read_with(cx, |e, _| e.layouts.contains_key(&p_id))
    });

    let (run0_id, run0_len, run1_id, wrap_doc_pos) = editor.read_with(cx, |editor, _| {
        let model = editor.model.as_ref().unwrap();
        let mut sink = TestA11ySink::new(gpui::Role::MultilineTextInput);
        let map = super::accessibility::emit_editor_a11y_with_affinity(
            &mut sink,
            &model.document,
            model.selection,
            false,
            &editor.layouts,
            1.0,
            false,
        );
        sink.assert_valid_tree();
        let children = sink.parent.children();
        assert!(
            children.len() >= 2,
            "expected wrapped paragraph to emit >= 2 TextRuns, got {}",
            children.len()
        );
        let run0 = children[0];
        let run1 = children[1];
        let run0_len = sink
            .nodes
            .get(&run0)
            .expect("run0 node")
            .character_lengths()
            .len();
        let (pos0, wrap0) = map
            .resolve_with_affinity(gpui::accesskit::TextPosition {
                node: run0,
                character_index: run0_len,
            })
            .expect("resolve wrap end");
        let (pos1, wrap1) = map
            .resolve_with_affinity(gpui::accesskit::TextPosition {
                node: run1,
                character_index: 0,
            })
            .expect("resolve next row start");
        assert_eq!(pos0, pos1, "soft-wrap boundary shares one document offset");
        assert!(wrap0, "end of nonfinal wrapped row must set wrap_end");
        assert!(!wrap1, "start of next wrapped row must clear wrap_end");
        (run0, run0_len, run1, pos0)
    });

    editor.update(cx, |editor, cx| {
        let model = editor.model.as_ref().unwrap();
        let mut sink = TestA11ySink::new(gpui::Role::MultilineTextInput);
        let map = super::accessibility::emit_editor_a11y_with_affinity(
            &mut sink,
            &model.document,
            model.selection,
            false,
            &editor.layouts,
            1.0,
            false,
        );
        *editor.a11y_map.borrow_mut() = map;
        let pos = gpui::accesskit::TextPosition {
            node: run0_id,
            character_index: run0_len,
        };
        editor.apply_a11y_selection(
            gpui::accesskit::TextSelection {
                anchor: pos,
                focus: pos,
            },
            cx,
        );
    });
    editor.read_with(cx, |editor, _| {
        assert!(
            editor.wrap_end,
            "apply_a11y_selection must preserve wrap_end"
        );
        assert_eq!(editor.model.as_ref().unwrap().selection.head, wrap_doc_pos);

        let model = editor.model.as_ref().unwrap();
        let mut sink = TestA11ySink::new(gpui::Role::MultilineTextInput);
        super::accessibility::emit_editor_a11y_with_affinity(
            &mut sink,
            &model.document,
            model.selection,
            editor.wrap_end,
            &editor.layouts,
            1.0,
            false,
        );
        let emitted = sink.parent.text_selection().expect("emitted selection");
        assert_eq!(
            emitted.focus,
            gpui::accesskit::TextPosition {
                node: run0_id,
                character_index: run0_len,
            }
        );
    });

    editor.update(cx, |editor, cx| {
        let pos = gpui::accesskit::TextPosition {
            node: run1_id,
            character_index: 0,
        };
        editor.apply_a11y_selection(
            gpui::accesskit::TextSelection {
                anchor: pos,
                focus: pos,
            },
            cx,
        );
    });
    editor.read_with(cx, |editor, _| {
        assert!(!editor.wrap_end);
        let model = editor.model.as_ref().unwrap();
        let mut sink = TestA11ySink::new(gpui::Role::MultilineTextInput);
        super::accessibility::emit_editor_a11y_with_affinity(
            &mut sink,
            &model.document,
            model.selection,
            editor.wrap_end,
            &editor.layouts,
            1.0,
            false,
        );
        let emitted = sink.parent.text_selection().expect("emitted selection");
        assert_eq!(
            emitted.focus,
            gpui::accesskit::TextPosition {
                node: run1_id,
                character_index: 0,
            }
        );
    });
}

#[gpui::test]
fn external_shared_editor_disables_underline_and_canonicalizes_enter_blank_paragraph(
    cx: &mut TestAppContext,
) {
    use crate::product::sharing::shared_note::canonicalize_shared_note_document;

    cx.executor().allow_parking();
    cx.update(crate::ui::theme::UiFonts::init);
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("external_caps.sqlite"),
    })
    .unwrap();
    block_on(ready.receive()).unwrap();

    let doc = Document::parse(
        json!({"type": "doc", "content": [paragraph("Hello shared")]})
            .to_string()
            .into(),
    )
    .unwrap();
    let (editor, cx) = cx.add_window_view(|window, cx| {
        EditorPane::external(
            LaneContext {
                runtime: runtime.clone(),
            },
            doc,
            false,
            cx.focus_handle(),
            window,
            cx,
        )
    });

    editor.update(cx, |editor, cx| {
        assert!(!editor.supports_mark("underline"));
        assert!(editor.supports_mark("bold"));
        let (before, res) = {
            let model = editor.model.as_mut().unwrap();
            model.select(super::model::Selection { anchor: 1, head: 6 });
            let before = model.revision;
            let res = model.toggle_mark("underline");
            (before, res)
        };
        editor.edited(before, res, cx);
        assert_eq!(
            editor.model.as_ref().unwrap().revision,
            before,
            "underline must be ignored"
        );
        let (before_bold, res) = {
            let model = editor.model.as_mut().unwrap();
            let before_bold = model.revision;
            let res = model.toggle_mark("bold");
            (before_bold, res)
        };
        editor.edited(before_bold, res, cx);
        assert!(
            editor.model.as_ref().unwrap().revision > before_bold,
            "bold must remain enabled"
        );
    });

    editor.update(cx, |editor, cx| {
        editor
            .model
            .as_mut()
            .unwrap()
            .select(super::model::Selection {
                anchor: 7,
                head: 13,
            });
        cx.notify();
    });
    cx.update(|window, cx| {
        editor.update(cx, |editor, cx| editor.focus.focus(window, cx));
    });
    cx.simulate_keystrokes("secondary-u");
    cx.run_until_parked();
    let raw_after_shortcut = editor.read_with(cx, |e, _| e.document_value().unwrap());
    assert!(
        !raw_after_shortcut.to_string().contains("\"underline\""),
        "Secondary+U must not add underline in external shared-note editor"
    );

    editor.update(cx, |editor, cx| {
        let model = editor.model.as_mut().unwrap();
        let end = model.document.units();
        model.select(super::model::Selection::caret(end - 1));
        let before = model.revision;
        let res = model.split_block();
        editor.edited(before, res, cx);
    });
    let raw = editor.read_with(cx, |e, _| e.document_value().unwrap());
    assert_eq!(raw["content"].as_array().unwrap().len(), 2);
    assert!(
        raw["content"][1].get("content").is_some(),
        "raw split_block produces explicit empty content array"
    );

    let canonical = canonicalize_shared_note_document(&raw, &[]);
    assert_eq!(
        canonical["content"][1],
        json!({"type": "paragraph"}),
        "blank paragraph after Enter must omit empty content array for api-sync"
    );
    assert_eq!(
        canonical["content"][0],
        json!({
            "type": "paragraph",
            "content": [
                {"type": "text", "text": "Hello", "marks": [{"type": "bold"}]},
                {"type": "text", "text": " shared"}
            ]
        })
    );

    drop(editor);
    block_on(runtime.shutdown()).unwrap();
}

#[gpui::test]
fn external_editor_resolves_cached_shared_image_without_mutating_shared_id(
    cx: &mut TestAppContext,
) {
    use std::collections::HashMap;

    cx.executor().allow_parking();
    cx.update(crate::ui::theme::UiFonts::init);
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("external_img.sqlite"),
    })
    .unwrap();
    block_on(ready.receive()).unwrap();

    let image_path = directory.path().join("cached-diagram.png");
    std::fs::write(&image_path, b"\x89PNG\r\n\x1a\n").unwrap();
    let shared_id = "55555555-5555-4555-8555-555555555555";
    let doc = Document::parse(
        json!({
            "type": "doc",
            "content": [
                {"type": "image", "attrs": {"sharedAttachmentId": shared_id}},
                {"type": "paragraph"}
            ]
        })
        .to_string()
        .into(),
    )
    .unwrap();
    let (editor, cx) = cx.add_window_view(|window, cx| {
        EditorPane::external(
            LaneContext {
                runtime: runtime.clone(),
            },
            doc,
            true,
            cx.focus_handle(),
            window,
            cx,
        )
    });

    assert!(editor.read_with(cx, |e, _| e.attachment_preview_path(shared_id).is_none()));

    let mut previews = HashMap::new();
    previews.insert(
        shared_id.to_owned(),
        super::AttachmentPreview {
            id: shared_id.to_owned(),
            name: "cached-diagram.png".into(),
            mime: "image/png".into(),
            size: 8,
            path: std::sync::Arc::new(image_path.clone()),
            backup: None,
        },
    );
    editor.update(cx, |editor, cx| {
        editor.set_external_attachment_previews(previews, cx);
    });
    frame(cx);

    editor.read_with(cx, |editor, _| {
        assert_eq!(
            editor.attachment_preview_path(shared_id),
            Some(image_path.as_path())
        );
        let value = editor.document_value().unwrap();
        assert_eq!(
            value["content"][0]["attrs"]["sharedAttachmentId"],
            shared_id
        );
    });

    drop(editor);
    block_on(runtime.shutdown()).unwrap();
}

#[gpui::test]
fn memo_edits_do_not_advance_share_revisions_while_summary_edits_do(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    cx.update(crate::ui::theme::UiFonts::init);
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("share-revisions.sqlite"),
    })
    .unwrap();
    block_on(ready.receive()).unwrap();
    let open = block_on(runtime.create_note("Shared Note".into()).unwrap().receive()).unwrap();
    let session = open.summary.id.clone();
    let memo_doc: DocumentSnapshot = open.note.unwrap();

    let summary_id = desktop_runtime::DocumentId("summary-doc-1".into());
    let initial_summary_body =
        json!({"type": "doc", "content": [paragraph("Initial summary")]}).to_string();
    let summary_ts = "2026-01-01T00:00:00Z";
    block_on(
        runtime
            .service({
                let sid = session.0.to_string();
                let doc_id = summary_id.0.to_string();
                let body = initial_summary_body.clone();
                move |services| async move {
                    sqlx::query(
                        "INSERT INTO session_documents
                           (id, session_id, kind, title, body, body_format, sort_order, created_at, updated_at)
                         VALUES (?, ?, 'summary', '', ?, 'prosemirror_json', 0, ?, ?)",
                    )
                    .bind(doc_id)
                    .bind(sid)
                    .bind(body)
                    .bind(summary_ts)
                    .bind(summary_ts)
                    .execute(services.db.pool())
                    .await
                    .unwrap();
                    Ok(())
                }
            })
            .unwrap()
            .receive(),
    )
    .unwrap();
    let summary_doc = DocumentSnapshot {
        id: summary_id,
        session_id: session.clone(),
        body_format: "prosemirror_json".into(),
        body: initial_summary_body.into(),
        updated_at: summary_ts.into(),
        observed_seq: None,
    };

    let (memo, cx) = cx.add_window_view(|window, cx| {
        EditorPane::new(
            LaneContext {
                runtime: runtime.clone(),
            },
            EditorInit {
                session_id: session.clone(),
                document: memo_doc,
                return_focus: cx.focus_handle(),
            },
            window,
            cx,
        )
    });
    let summary = cx.update(|window, cx| {
        cx.new(|cx| {
            EditorPane::titled(
                LaneContext {
                    runtime: runtime.clone(),
                },
                EditorInit {
                    session_id: session.clone(),
                    document: summary_doc,
                    return_focus: cx.focus_handle(),
                },
                "Shared Note".into(),
                window,
                cx,
            )
        })
    });
    settle(cx, |cx| {
        memo.read_with(cx, |editor, _| editor.model.is_some())
            && summary.read_with(cx, |editor, _| editor.model.is_some())
    });

    let revisions = cx.update(|_, cx| cx.default_global::<super::holds::EditorRevisions>().clone());
    assert_eq!(revisions.current(&session), 0);

    let memo_edit = Document::parse(
        json!({"type": "doc", "content": [paragraph("Memo note")]})
            .to_string()
            .into(),
    )
    .unwrap();
    let memo_flush = memo.update(cx, |editor, cx| {
        let model = editor.model.as_mut().unwrap();
        let before = model.revision;
        let result = model.replace_all(memo_edit);
        editor.edited(before, result, cx);
        editor.flush()
    });
    assert_eq!(
        revisions.current(&session),
        0,
        "memo edits must not advance publication-source EditorRevisions"
    );

    let summary_edit = Document::parse(
        json!({"type": "doc", "content": [paragraph("Edited summary")]})
            .to_string()
            .into(),
    )
    .unwrap();
    let summary_flush = summary.update(cx, |editor, cx| {
        let model = editor.model.as_mut().unwrap();
        let before = model.revision;
        let result = model.replace_all(summary_edit);
        editor.edited(before, result, cx);
        editor.flush()
    });
    assert_eq!(
        revisions.current(&session),
        1,
        "summary edits must advance publication-source EditorRevisions"
    );

    block_on(memo_flush).unwrap().unwrap();
    block_on(summary_flush).unwrap().unwrap();
    drop(memo);
    drop(summary);
    block_on(runtime.shutdown()).unwrap();
}

#[gpui::test]
fn unmark_text_on_clean_or_read_only_editor_does_not_publish_to_journal(cx: &mut TestAppContext) {
    use gpui::EntityInputHandler;

    let (fixture, cx) = fixture(cx, vec![paragraph("Clean body")]);
    let editor = fixture.editor.clone();
    let runtime = fixture._runtime.clone();
    let doc_id = editor.read_with(cx, |e, _| e.init.document.id.clone());

    let flushed = editor.update(cx, |e, _| e.flush());
    block_on(flushed).unwrap().unwrap();
    settle(cx, |cx| {
        editor.read_with(cx, |e, _| {
            !e.is_dirty() && e.journal.as_ref().is_some_and(|j| j.is_clean())
        })
    });

    let updated_at = || -> String {
        let id = doc_id.clone();
        block_on(
            runtime
                .submit(move |services| async move {
                    Ok(
                        sqlx::query_scalar("SELECT updated_at FROM session_documents WHERE id = ?")
                            .bind(id.0.as_ref())
                            .fetch_one(services.db.pool())
                            .await
                            .unwrap(),
                    )
                })
                .unwrap()
                .receive(),
        )
        .unwrap()
    };
    let clean_updated_at = updated_at();

    editor.update_in(cx, |e, window, cx| {
        EntityInputHandler::unmark_text(e, window, cx);
    });
    cx.run_until_parked();
    editor.read_with(cx, |e, _| {
        assert!(!e.is_dirty());
        assert!(e.journal.as_ref().unwrap().is_clean());
    });
    assert_eq!(updated_at(), clean_updated_at);

    editor.update_in(cx, |e, window, cx| {
        e.lock_read_only(super::EditorReadOnlyReason::WritersPaused, cx);
        EntityInputHandler::unmark_text(e, window, cx);
    });
    cx.run_until_parked();
    editor.read_with(cx, |e, _| {
        assert!(!e.is_dirty());
        assert!(e.journal.as_ref().unwrap().is_clean());
    });
    assert_eq!(updated_at(), clean_updated_at);

    editor.update_in(cx, |e, window, cx| {
        e.unlock_read_only(super::EditorReadOnlyReason::WritersPaused, cx);
        let start = e.model.as_ref().unwrap().document.edge_caret(true);
        e.model
            .as_mut()
            .unwrap()
            .select(super::model::Selection::caret(start));
        EntityInputHandler::replace_and_mark_text_in_range(e, None, " 漢", None, window, cx);
    });
    editor.read_with(cx, |e, _| {
        assert!(e.is_dirty());
        assert!(e.model.as_ref().unwrap().composing());
        assert!(e.journal.as_ref().unwrap().is_clean());
    });
    editor.update_in(cx, |e, window, cx| {
        EntityInputHandler::unmark_text(e, window, cx);
    });
    let flushed = editor.update(cx, |e, _| e.flush());
    block_on(flushed).unwrap().unwrap();
    settle(cx, |cx| editor.read_with(cx, |e, _| !e.is_dirty()));
    assert_eq!(texts(&editor, cx), ["Clean body 漢"]);
}

#[gpui::test]
fn erasing_a_composing_letter_gives_the_keys_back_and_keeps_undo_steps(cx: &mut TestAppContext) {
    use gpui::EntityInputHandler;

    let (fixture, cx) = fixture(cx, vec![paragraph("abc")]);
    let editor = fixture.editor.clone();
    let mark = |cx: &mut VisualTestContext, text: &str| {
        editor.update_in(cx, |editor, window, cx| {
            editor.replace_and_mark_text_in_range(None, text, None, window, cx);
        });
    };
    cx.update(|window, cx| editor.focus_handle(cx).focus(window, cx));
    frame(cx);
    cx.simulate_keystrokes("secondary-end");

    mark(cx, "ㅎ");
    mark(cx, "");
    block_on(editor.update(cx, |editor, _| editor.flush()))
        .unwrap()
        .unwrap();
    cx.simulate_keystrokes("backspace left enter");
    assert_eq!(texts(&editor, cx), ["a", "b"]);
    cx.simulate_keystrokes("secondary-z secondary-z");
    assert_eq!(texts(&editor, cx), ["abc"]);

    cx.simulate_keystrokes("secondary-end shift-left shift-left");
    for text in ["", "ㅎ", "", "ㅎ", "하", "한", ""] {
        mark(cx, text);
    }
    editor.update_in(cx, |editor, window, cx| {
        editor.replace_text_in_range(None, "한", window, cx);
    });
    assert_eq!(texts(&editor, cx), ["a한"]);
    cx.simulate_keystrokes("secondary-z");
    mark(cx, "");
    assert_eq!(texts(&editor, cx), ["abc"]);

    mark(cx, "ㅎ");
    mark(cx, "");
    cx.simulate_keystrokes("left right");
    mark(cx, "ㅎ");
    cx.simulate_keystrokes("escape");
    assert_eq!(texts(&editor, cx), ["a"]);
    cx.simulate_keystrokes("secondary-z");
    assert_eq!(texts(&editor, cx), ["abc"]);

    mark(cx, "ㅎ");
    mark(cx, "");
    editor.update_in(cx, |editor, window, cx| editor.unmark_text(window, cx));
    mark(cx, "ㅎ");
    cx.simulate_keystrokes("escape");
    assert_eq!(texts(&editor, cx), ["a"]);
    cx.simulate_keystrokes("secondary-z");
    assert_eq!(texts(&editor, cx), ["abc"]);

    mark(cx, "ㅎ");
    mark(cx, "");
    let refused = "x".repeat(1024 * 1024 + 1);
    mark(cx, &refused);
    editor.update_in(cx, |editor, window, cx| {
        editor.replace_text_in_range(None, &refused, window, cx);
    });
    cx.simulate_keystrokes("secondary-z");
    assert_eq!(texts(&editor, cx), ["abc"]);

    mark(cx, "ㅎ");
    mark(cx, "");
    assert_eq!(texts(&editor, cx), ["a"]);
    cx.simulate_keystrokes("secondary-z");
    assert_eq!(texts(&editor, cx), ["abc"]);

    cx.simulate_keystrokes("secondary-end");
    mark(cx, "ㅎ");
    editor.update_in(cx, |editor, window, cx| {
        editor.replace_and_mark_text_in_range(Some(2..5), "", None, window, cx);
    });
    assert_eq!(texts(&editor, cx), ["a"]);
    cx.simulate_keystrokes("secondary-z");
    assert_eq!(texts(&editor, cx), ["abc"]);
}

#[gpui::test]
fn ime_unmark_while_read_only_clears_mark_without_writing_and_preserves_caret_on_unlock(
    cx: &mut TestAppContext,
) {
    use gpui::EntityInputHandler;

    cx.executor().allow_parking();
    cx.update(crate::ui::theme::UiFonts::init);
    let ext_dir = tempfile::tempdir().unwrap();
    let (ext_runtime, ready) = RuntimeHandle::start(Profile {
        database: ext_dir.path().join("external_ime.sqlite"),
    })
    .unwrap();
    block_on(ready.receive()).unwrap();
    let doc = Document::parse(
        json!({"type": "doc", "content": [paragraph("Alpha")]})
            .to_string()
            .into(),
    )
    .unwrap();
    let (ext_editor, vcx) = cx.add_window_view(|window, cx| {
        EditorPane::external(
            LaneContext {
                runtime: ext_runtime.clone(),
            },
            doc,
            false,
            cx.focus_handle(),
            window,
            cx,
        )
    });
    let emitted = Rc::new(RefCell::new(Vec::<u64>::new()));
    let emitted_sub = emitted.clone();
    let _sub = vcx.update(|_, cx| {
        cx.subscribe(
            &ext_editor,
            move |_, event: &super::comment_anchors::EditorExternalEvent, _| {
                let super::comment_anchors::EditorExternalEvent::Changed { revision } = event;
                emitted_sub.borrow_mut().push(*revision);
            },
        )
    });

    ext_editor.update_in(vcx, |e, window, cx| {
        let end = e.model.as_ref().unwrap().document.edge_caret(true);
        e.model
            .as_mut()
            .unwrap()
            .select(super::model::Selection::caret(end));
        EntityInputHandler::replace_and_mark_text_in_range(e, None, " one", None, window, cx);
    });
    assert!(emitted.borrow().is_empty());
    ext_editor.update_in(vcx, |e, window, cx| {
        EntityInputHandler::unmark_text(e, window, cx);
    });
    assert_eq!(emitted.borrow().len(), 1);
    assert_eq!(texts(&ext_editor, vcx), ["Alpha one"]);

    ext_editor.update_in(vcx, |e, window, cx| {
        let end = e.model.as_ref().unwrap().document.edge_caret(true);
        e.model
            .as_mut()
            .unwrap()
            .select(super::model::Selection::caret(end));
        EntityInputHandler::replace_and_mark_text_in_range(e, None, " 漢", None, window, cx);
        e.lock_read_only(super::EditorReadOnlyReason::SharedReadOnly, cx);
        EntityInputHandler::unmark_text(e, window, cx);
    });
    frame(vcx);
    ext_editor.read_with(vcx, |e, _| {
        assert!(!e.model.as_ref().unwrap().composing());
        assert!(e.model.as_ref().unwrap().marked_range().is_none());
    });
    assert_eq!(
        emitted.borrow().len(),
        1,
        "unmark_text and render while read-only must not emit external change"
    );

    ext_editor.update(vcx, |e, cx| {
        e.unlock_read_only(super::EditorReadOnlyReason::SharedReadOnly, cx);
    });
    assert_eq!(
        emitted.borrow().len(),
        2,
        "unlocking alone must publish the retained IME revision"
    );
    assert_eq!(texts(&ext_editor, vcx), ["Alpha one 漢"]);

    ext_editor.update_in(vcx, |e, window, cx| {
        e.model
            .as_mut()
            .unwrap()
            .select(super::model::Selection::caret(1));
        EntityInputHandler::replace_text_in_range(e, None, "x", window, cx);
    });
    assert_eq!(
        emitted.borrow().len(),
        3,
        "typing after unlock must emit a new external change"
    );
    assert_eq!(texts(&ext_editor, vcx), ["xAlpha one 漢"]);
    drop(_sub);
    drop(ext_editor);
    block_on(ext_runtime.shutdown()).unwrap();

    let (fixture, cx) = fixture(cx, vec![paragraph("Body")]);
    let editor = fixture.editor.clone();
    let flushed = editor.update(cx, |e, _| e.flush());
    block_on(flushed).unwrap().unwrap();
    settle(cx, |cx| {
        editor.read_with(cx, |e, _| {
            !e.is_dirty() && e.journal.as_ref().is_some_and(|j| j.is_clean())
        })
    });

    editor.update_in(cx, |e, window, cx| {
        let end = e.model.as_ref().unwrap().document.edge_caret(true);
        e.model
            .as_mut()
            .unwrap()
            .select(super::model::Selection::caret(end));
        EntityInputHandler::replace_and_mark_text_in_range(e, None, " 漢", None, window, cx);
        e.lock_read_only(super::EditorReadOnlyReason::WritersPaused, cx);
        EntityInputHandler::unmark_text(e, window, cx);
    });
    cx.run_until_parked();
    editor.read_with(cx, |e, _| {
        assert!(!e.model.as_ref().unwrap().composing());
        assert!(e.model.as_ref().unwrap().marked_range().is_none());
        assert!(
            e.journal.as_ref().unwrap().is_clean(),
            "unmark_text while read-only must not write to SaveJournal"
        );
    });

    let before_unlock_save_seq =
        editor.read_with(cx, |e, _| e.saved_snapshot().map_or(0, |(seq, _)| seq));
    editor.update(cx, |e, cx| {
        e.unlock_read_only(super::EditorReadOnlyReason::WritersPaused, cx);
    });
    settle(cx, |cx| {
        editor.read_with(cx, |e, _| {
            e.saved_snapshot().is_some_and(|(seq, snapshot)| {
                seq > before_unlock_save_seq && snapshot.body.contains("Body 漢")
            })
        })
    });
    editor.update_in(cx, |e, window, cx| {
        e.model
            .as_mut()
            .unwrap()
            .select(super::model::Selection::caret(1));
        EntityInputHandler::replace_text_in_range(e, None, "x", window, cx);
    });
    let flushed = editor.update(cx, |e, _| e.flush());
    block_on(flushed).unwrap().unwrap();
    settle(cx, |cx| editor.read_with(cx, |e, _| !e.is_dirty()));
    assert_eq!(texts(&editor, cx), ["xBody 漢"]);

    editor.update_in(cx, |e, window, cx| {
        let end = e.model.as_ref().unwrap().document.edge_caret(true);
        e.model
            .as_mut()
            .unwrap()
            .select(super::model::Selection::caret(end));
        EntityInputHandler::replace_and_mark_text_in_range(e, None, " end", None, window, cx);
        e.lock_read_only(super::EditorReadOnlyReason::WritersPaused, cx);
        EntityInputHandler::unmark_text(e, window, cx);
    });
    assert!(editor.read_with(cx, |e, _| e.journal.as_ref().unwrap().is_clean()));
    let flushed = editor.update(cx, |e, _| e.flush());
    block_on(flushed).unwrap().unwrap();
    settle(cx, |cx| editor.read_with(cx, |e, _| !e.is_dirty()));
    assert_eq!(texts(&editor, cx), ["xBody 漢 end"]);

    editor.update_in(cx, |e, window, cx| {
        e.unlock_read_only(super::EditorReadOnlyReason::WritersPaused, cx);
        let end = e.model.as_ref().unwrap().document.edge_caret(true);
        e.model
            .as_mut()
            .unwrap()
            .select(super::model::Selection::caret(end));
        EntityInputHandler::replace_and_mark_text_in_range(e, None, " gone", None, window, cx);
        e.lock_read_only(super::EditorReadOnlyReason::WritersPaused, cx);
        EntityInputHandler::unmark_text(e, window, cx);
        e.handle_watch_result(
            Ok(desktop_runtime::DocumentWatchEvent::Absent { observed_seq: None }),
            window,
            cx,
        );
    });
    assert!(editor.read_with(cx, |e, _| {
        e.is_dirty() && e.is_remotely_deleted() && e.journal.as_ref().unwrap().is_clean()
    }));
    let mut deleted_flush = editor.update(cx, |e, _| e.flush());
    assert!(
        matches!(
            deleted_flush.try_recv(),
            Ok(Some(Err(desktop_runtime::ServiceError::Conflict)))
        ),
        "flushing a remotely deleted note with an unpublished IME edit must immediately return Conflict"
    );
}

#[gpui::test]
fn read_only_guards_paste_image_and_drop_files_and_vault_switch_ignores_stale_callbacks(
    cx: &mut TestAppContext,
) {
    const ONE_PX_PNG: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0a, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];

    let (fixture, cx) = fixture(cx, vec![paragraph("Guarded note")]);
    let editor = fixture.editor.clone();
    let runtime = fixture._runtime.clone();
    let vault_a = fixture.directory.path().join("vault-a");
    let vault_b = fixture.directory.path().join("vault-b");
    let session = editor.read_with(cx, |e, _| e.init.session_id.clone());

    editor.update(cx, |e, cx| e.configure_attachments(vault_a.clone(), cx));

    let count_attachments = || -> i64 {
        let sess = session.clone();
        block_on(
            runtime
                .submit(move |services| async move {
                    Ok(sqlx::query_scalar(
                        "SELECT COUNT(*) FROM session_attachments WHERE session_id = ?",
                    )
                    .bind(sess.0.as_ref())
                    .fetch_one(services.db.pool())
                    .await
                    .unwrap())
                })
                .unwrap()
                .receive(),
        )
        .unwrap()
    };

    let dropped_png = fixture.directory.path().join("blocked.png");
    std::fs::write(&dropped_png, ONE_PX_PNG).unwrap();
    editor.update_in(cx, |e, window, cx| {
        e.lock_read_only(super::EditorReadOnlyReason::WritersPaused, cx);
        e.paste_image(
            gpui::Image::from_bytes(gpui::ImageFormat::Png, ONE_PX_PNG.to_vec()),
            cx,
        );
        e.drop_files(std::slice::from_ref(&dropped_png), window, cx);
    });
    cx.run_until_parked();
    frame(cx);
    assert_eq!(count_attachments(), 0);
    assert!(
        !vault_a.exists(),
        "read-only paste/drop must not write to vault"
    );
    assert_eq!(texts(&editor, cx), ["Guarded note"]);
    editor.read_with(cx, |e, _| {
        assert!(!e.is_attachment_importing());
        assert!(e.pending_attachment_preview().is_none());
    });

    let count_vault_files = |vault: &std::path::Path| -> usize {
        let dir = vault
            .join("sessions")
            .join(session.0.as_ref())
            .join("attachments");
        std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .filter(|entry| entry.path().is_file())
                    .count()
            })
            .unwrap_or(0)
    };
    editor.update(cx, |e, cx| {
        e.unlock_read_only(super::EditorReadOnlyReason::WritersPaused, cx)
    });
    let (gate_tx, gate_rx) = futures::channel::oneshot::channel::<()>();
    let gate = runtime
        .submit(move |_| async move {
            let _ = gate_rx.await;
            Ok(())
        })
        .unwrap();
    editor.update_in(cx, |e, window, cx| {
        e.drop_files(std::slice::from_ref(&dropped_png), window, cx);
        let model = e.model.as_mut().unwrap();
        let before = model.revision;
        let res = model.replace(1..1, "Edited ");
        e.edited(before, res, cx);
    });
    assert!(editor.read_with(cx, |e, _| e.is_attachment_importing()));
    gate_tx.send(()).unwrap();
    block_on(gate.receive()).unwrap();
    settle(cx, |cx| {
        editor.read_with(cx, |e, _| !e.is_attachment_importing())
    });
    assert_eq!(texts(&editor, cx), ["Edited Guarded note"]);
    assert!(
        !body(&editor, cx).to_string().contains("\"image\""),
        "stale UTF-16 DropTarget must not mutate a changed document"
    );
    assert_eq!(count_attachments(), 1);
    assert_eq!(count_vault_files(&vault_a), 1);
    editor.read_with(cx, |e, _| {
        assert!(
            e.message.contains("Document changed"),
            "expected stale-drop notice, got: {}",
            e.message
        );
        assert_eq!(
            e.pending_attachment_previews().len(),
            1,
            "committed stale-drop import must be retained for cursor insertion"
        );
    });
    editor.update(cx, |e, cx| e.insert_pending_attachment(cx));
    assert!(body(&editor, cx).to_string().contains("\"image\""));
    assert_eq!(count_attachments(), 1);
    assert_eq!(count_vault_files(&vault_a), 1);
    editor.read_with(cx, |e, _| {
        assert!(e.pending_attachment_previews().is_empty());
    });

    let (lock_gate_tx, lock_gate_rx) = futures::channel::oneshot::channel::<()>();
    let lock_gate = runtime
        .submit(move |_| async move {
            let _ = lock_gate_rx.await;
            Ok(())
        })
        .unwrap();
    editor.update(cx, |e, cx| {
        e.paste_image(
            gpui::Image::from_bytes(gpui::ImageFormat::Png, ONE_PX_PNG.to_vec()),
            cx,
        );
        e.lock_read_only(super::EditorReadOnlyReason::WritersPaused, cx);
    });
    assert!(editor.read_with(cx, |e, _| e.is_attachment_importing()));
    lock_gate_tx.send(()).unwrap();
    block_on(lock_gate.receive()).unwrap();
    settle(cx, |cx| {
        editor.read_with(cx, |e, _| !e.is_attachment_importing())
    });
    assert_eq!(
        body(&editor, cx).to_string().matches("\"image\"").count(),
        1,
        "locked document must not be mutated when import finishes"
    );
    assert_eq!(count_attachments(), 2);
    assert_eq!(count_vault_files(&vault_a), 2);
    editor.read_with(cx, |e, _| {
        assert_eq!(
            e.pending_attachment_previews().len(),
            1,
            "committed paste import must be retained across temporary read-only lock"
        );
    });
    let missing_file = fixture.directory.path().join("does-not-exist.pdf");
    editor.update_in(cx, |e, window, cx| {
        e.unlock_read_only(super::EditorReadOnlyReason::WritersPaused, cx);
        let epoch = e.attachment_epoch;
        let doc_id = e.init.document.id.clone();
        e.begin_attachment_import(epoch);
        e.finish_picker_attachment_import(epoch, &doc_id, Ok(None), cx);
        assert!(
            !e.is_attachment_importing() && e.pending_attachment_previews().len() == 1,
            "cancelling a subsequent picker must preserve pending attachments"
        );
        e.drop_files(std::slice::from_ref(&missing_file), window, cx);
    });
    settle(cx, |cx| {
        editor.read_with(cx, |e, _| !e.is_attachment_importing())
    });
    editor.read_with(cx, |e, _| {
        assert_eq!(
            e.pending_attachment_previews().len(),
            1,
            "a failed subsequent drop must preserve existing pending attachments"
        );
    });
    editor.update(cx, |e, cx| {
        e.insert_pending_attachment(cx);
    });
    assert_eq!(
        body(&editor, cx).to_string().matches("\"image\"").count(),
        2
    );
    assert_eq!(count_attachments(), 2);
    assert_eq!(count_vault_files(&vault_a), 2);
    editor.read_with(cx, |e, _| {
        assert!(e.pending_attachment_previews().is_empty());
    });

    editor.update(cx, |e, _| e.message.clear());
    cx.update(|_, cx| {
        crate::product::account::set(
            crate::product::account::Account {
                user: Some(crate::product::account::User {
                    id: "user-1".into(),
                    email: Some("owner@example.com".into()),
                    created_at: None,
                }),
                claims: Some(crate::product::account::Claims {
                    entitlements: vec!["hyprnote_pro".into()],
                    ..Default::default()
                }),
                ..Default::default()
            },
            cx,
        );
        crate::product::cloud::attachments::set_cloud_sync_enabled(true, cx);
    });
    let service_a = editor
        .read_with(cx, |e, _| e.attachment_service())
        .expect("vault-a service");
    let spec_path = fixture.directory.path().join("spec.pdf");
    std::fs::write(&spec_path, b"%PDF-1.7-vault-a").unwrap();
    let imported = block_on(service_a.import(session.clone(), spec_path)).unwrap();
    let doc_id = imported.id.clone();
    let catalog_id = imported.backup.as_ref().unwrap().catalog_id.clone();

    let synced_before = cx.update(|_, cx| {
        cx.try_global::<crate::product::cloud::attachments::AttachmentsSynced>()
            .map_or(0, |synced| synced.0)
    });

    let (vault_gate_tx, vault_gate_rx) = futures::channel::oneshot::channel::<()>();
    let vault_gate = runtime
        .submit(move |_| async move {
            let _ = vault_gate_rx.await;
            Ok(())
        })
        .unwrap();
    editor.update(cx, |e, cx| {
        e.request_attachment_preview(doc_id.clone(), true, cx);
        e.toggle_attachment_cloud_backup(doc_id.clone(), catalog_id.clone(), true, cx);
        e.toggle_attachment_cloud_backup("missing-doc".into(), "missing-catalog".into(), true, cx);
    });
    assert!(editor.read_with(cx, |e, _| e.has_pending_attachment_tasks()));
    editor.update(cx, |e, cx| {
        e.configure_attachments(vault_b.clone(), cx);
    });
    vault_gate_tx.send(()).unwrap();
    block_on(vault_gate.receive()).unwrap();
    settle(cx, |cx| {
        editor.read_with(cx, |e, _| !e.has_pending_attachment_tasks())
    });

    let synced_after = cx.update(|_, cx| {
        cx.try_global::<crate::product::cloud::attachments::AttachmentsSynced>()
            .map_or(0, |synced| synced.0)
    });
    assert!(
        synced_after > synced_before,
        "committed backup toggle must notify attachment sync runner even after vault switch"
    );
    let persisted_sync_enabled: i64 = {
        let cat = catalog_id.clone();
        block_on(
            runtime
                .submit(move |services| async move {
                    Ok(sqlx::query_scalar(
                        "SELECT cloud_sync_enabled FROM session_attachments WHERE id = ?",
                    )
                    .bind(cat)
                    .fetch_one(services.db.pool())
                    .await
                    .unwrap())
                })
                .unwrap()
                .receive(),
        )
        .unwrap()
    };
    assert_eq!(persisted_sync_enabled, 1);

    editor.read_with(cx, |e, _| {
        assert!(
            e.attachment_preview_path(&doc_id).is_none(),
            "stale vault-a preview completion must not poison vault-b cache"
        );
        assert!(
            !e.attachment_backup_pending(&doc_id) && !e.attachment_backup_pending("missing-doc"),
            "vault-b must not retain stale backup-pending state"
        );
        assert!(
            e.attachment_backup_state(&doc_id).is_none(),
            "stale vault-a toggle must not trigger preview population under vault-b"
        );
        assert!(
            e.message.is_empty(),
            "stale vault-a callbacks must not overwrite vault-b status: {}",
            e.message
        );
    });
}

#[gpui::test]
fn multi_owner_read_only_locks_preserve_sibling_and_remotely_deleted_locks(
    cx: &mut TestAppContext,
) {
    let (fixture, cx) = fixture(cx, vec![paragraph("Initial note")]);
    let editor = fixture.editor.clone();
    let runtime = fixture._runtime.clone();
    let doc_id = editor.read_with(cx, |e, _| e.init.document.id.clone());

    let flushed = editor.update(cx, |e, _| e.flush());
    block_on(flushed).unwrap().unwrap();
    settle(cx, |cx| editor.read_with(cx, |e, _| !e.is_dirty()));

    editor.update(cx, |e, cx| {
        e.lock_read_only(super::EditorReadOnlyReason::WritersPaused, cx);
        e.lock_read_only(super::EditorReadOnlyReason::WindowClosing, cx);
        e.lock_read_only(super::EditorReadOnlyReason::BriefGenerating, cx);
    });
    editor.read_with(cx, |e, _| {
        assert!(e.is_read_only());
        assert!(e.has_read_only_reason(super::EditorReadOnlyReason::WritersPaused));
        assert!(e.has_read_only_reason(super::EditorReadOnlyReason::WindowClosing));
        assert!(e.has_read_only_reason(super::EditorReadOnlyReason::BriefGenerating));
    });

    editor.update(cx, |e, cx| {
        e.replace_content(
            r#"{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Blocked write"}]}]}"#,
            cx,
        );
    });
    assert_eq!(texts(&editor, cx), ["Initial note"]);
    assert!(!editor.read_with(cx, |e, _| e.is_dirty()));

    editor.update(cx, |e, cx| {
        e.unlock_read_only(super::EditorReadOnlyReason::BriefGenerating, cx);
    });
    editor.read_with(cx, |e, _| {
        assert!(e.is_read_only());
        assert!(e.has_read_only_reason(super::EditorReadOnlyReason::WritersPaused));
        assert!(e.has_read_only_reason(super::EditorReadOnlyReason::WindowClosing));
    });

    editor.update(cx, |e, cx| {
        e.unlock_read_only(super::EditorReadOnlyReason::WindowClosing, cx);
    });
    assert!(editor.read_with(cx, |e, _| e.is_read_only()));

    editor.update(cx, |e, cx| {
        e.unlock_read_only(super::EditorReadOnlyReason::WritersPaused, cx);
    });
    assert!(!editor.read_with(cx, |e, _| e.is_read_only()));

    editor.update_in(cx, |e, window, cx| {
        let end = e.model.as_ref().unwrap().document.edge_caret(true);
        e.model
            .as_mut()
            .unwrap()
            .select(super::model::Selection::caret(end));
        gpui::EntityInputHandler::replace_and_mark_text_in_range(e, None, " 漢", None, window, cx);
        e.lock_read_only(super::EditorReadOnlyReason::WritersPaused, cx);
        e.lock_read_only(super::EditorReadOnlyReason::BriefGenerating, cx);
        gpui::EntityInputHandler::unmark_text(e, window, cx);
    });
    cx.run_until_parked();
    assert!(editor.read_with(cx, |e, _| e.journal.as_ref().unwrap().is_clean()));
    editor.update(cx, |e, cx| {
        e.unlock_read_only(super::EditorReadOnlyReason::BriefGenerating, cx);
    });
    cx.run_until_parked();
    editor.read_with(cx, |e, _| {
        assert!(e.is_read_only());
        assert!(
            e.journal.as_ref().unwrap().is_clean(),
            "releasing one lock while a sibling lock remains must not publish pending IME edits"
        );
    });
    let before_unlock_seq =
        editor.read_with(cx, |e, _| e.saved_snapshot().map_or(0, |(seq, _)| seq));
    editor.update(cx, |e, cx| {
        e.unlock_read_only(super::EditorReadOnlyReason::WritersPaused, cx);
    });
    settle(cx, |cx| {
        editor.read_with(cx, |e, _| {
            !e.is_dirty()
                && e.saved_snapshot().is_some_and(|(seq, snapshot)| {
                    seq > before_unlock_seq && snapshot.body.contains("Initial note 漢")
                })
        })
    });

    let delete_id = doc_id.clone();
    block_on(
        runtime
            .submit(move |services| async move {
                sqlx::query("DELETE FROM session_documents WHERE id = ?")
                    .bind(delete_id.0.as_ref())
                    .execute(services.db.pool())
                    .await
                    .map_err(|error| {
                        desktop_runtime::ServiceError::Failed(error.to_string().into())
                    })?;
                Ok(())
            })
            .unwrap()
            .receive(),
    )
    .unwrap();
    settle(cx, |cx| {
        editor.read_with(cx, |e, _| {
            e.has_read_only_reason(super::EditorReadOnlyReason::RemotelyDeleted)
        })
    });
    editor.update(cx, |e, cx| {
        e.lock_read_only(super::EditorReadOnlyReason::WritersPaused, cx);
        e.unlock_read_only(super::EditorReadOnlyReason::WritersPaused, cx);
        e.unlock_read_only(super::EditorReadOnlyReason::RemotelyDeleted, cx);
    });
    editor.read_with(cx, |e, _| {
        assert!(e.is_read_only());
        assert!(e.has_read_only_reason(super::EditorReadOnlyReason::RemotelyDeleted));
    });

    let mut restored = editor.read_with(cx, |e, _| e.init.document.clone());
    restored.observed_seq = Some(1_000_000);
    restored.updated_at = "2099-01-01T00:00:00.000Z".into();
    editor.update(cx, |e, cx| {
        e.lock_read_only(super::EditorReadOnlyReason::WritersPaused, cx);
        e.remote_revision(restored, cx);
    });
    editor.read_with(cx, |e, _| {
        assert!(!e.has_read_only_reason(super::EditorReadOnlyReason::RemotelyDeleted));
        assert!(e.has_read_only_reason(super::EditorReadOnlyReason::WritersPaused));
        assert!(e.is_read_only());
    });
    editor.update(cx, |e, cx| {
        e.unlock_read_only(super::EditorReadOnlyReason::WritersPaused, cx);
    });
    editor.read_with(cx, |e, _| {
        assert!(!e.is_read_only());
        assert!(e.read_only_locks().is_empty());
    });
}

#[gpui::test]
fn a_table_keeps_the_next_block_below_it_at_full_width(cx: &mut TestAppContext) {
    let table = json!({"type": "table", "content": [
        {"type": "tableRow", "content": [
            {"type": "tableCell", "content": [paragraph("Import")]},
            {"type": "tableCell", "content": [paragraph("Maya")]}]},
        {"type": "tableRow", "content": [
            {"type": "tableCell", "content": [paragraph("Billing")]},
            {"type": "tableCell", "content": [paragraph("Theo")]}]}]});
    let code = json!({"type": "codeBlock", "content": [{"type": "text", "text": "run"}]});
    let (fixture, cx) = fixture(
        cx,
        vec![
            paragraph("Above"),
            table,
            paragraph("Between"),
            code,
            paragraph("Below"),
        ],
    );
    let editor = fixture.editor.clone();
    settle(cx, |cx| {
        editor.read_with(cx, |editor, _| editor.layouts.len() == 8)
    });
    let mut tops = |full_width| {
        editor.update(cx, |editor, cx| editor.set_full_width(full_width, cx));
        frame(cx);
        editor.read_with(cx, |editor, _| {
            let mut tops: Vec<_> = editor
                .layouts
                .values()
                .map(|layout| {
                    let origin = layout.layout.bounds().origin;
                    (layout.position(origin), origin.y)
                })
                .collect();
            tops.sort_by_key(|(position, _)| *position);
            tops
        })
    };
    let centered = tops(false);
    assert_eq!(tops(true), centered);
}

#[gpui::test]
fn a_note_has_room_above_its_title_only_near_the_top(cx: &mut TestAppContext) {
    let (fixture, cx) = fixture(cx, vec![paragraph("Agenda"); 80]);
    let editor = fixture.editor.clone();
    editor.update(cx, |editor, _| {
        editor.set_first_block(|block, _, _| {
            div()
                .debug_selector(|| "note-top".into())
                .child(block)
                .into_any_element()
        })
    });
    let scrolled = |cx: &mut VisualTestContext, item_ix: usize, y: f32| {
        editor.update(cx, |editor, cx| {
            editor.list.scroll_to(gpui::ListOffset {
                item_ix,
                offset_in_item: px(y),
            });
            cx.notify();
        });
        frame(cx);
        editor.read_with(cx, |editor, _| editor.list.viewport_bounds())
    };
    let far = scrolled(cx, 20, 0.);
    for (y, room) in [(0., 10.), (4., 6.), (12., 0.)] {
        let list = scrolled(cx, 0, y);
        assert_eq!(list.top(), far.top() - px(room));
        assert_eq!(list.bottom(), far.bottom());
        assert_eq!(
            cx.debug_bounds("note-top").unwrap().top(),
            far.top() - px(y)
        );
    }
}

#[gpui::test]
fn section_and_list_spacing_keeps_clicks_on_their_text(cx: &mut TestAppContext) {
    let heading = |level: u8, text: &str| {
        json!({"type": "heading", "attrs": {"level": level},
            "content": [{"type": "text", "text": text}]})
    };
    let item = |content: Vec<Value>| json!({"type": "listItem", "content": content});
    let content = vec![
        paragraph("Intro"),
        heading(1, "Goals"),
        paragraph("Body"),
        json!({"type": "bulletList", "content": [
            item(vec![paragraph("One")]),
            item(vec![paragraph("Two"), json!({"type": "orderedList", "content": [
                item(vec![paragraph("Inner")])]})])]}),
        paragraph("Between"),
        json!({"type": "paragraph"}),
        heading(2, "Scope"),
        json!({"type": "blockquote", "content": [paragraph("Said"), paragraph("Again")]}),
    ];
    let (fixture, cx) = fixture(cx, content);
    let editor = fixture.editor.clone();
    cx.simulate_resize(gpui::size(px(600.), px(900.)));
    frame(cx);
    let saved = body(&editor, cx);
    let rows = |cx: &mut VisualTestContext| {
        editor.read_with(cx, |editor, _| {
            let mut rows: Vec<_> = editor
                .layouts
                .values()
                .map(|layout| {
                    let bounds = layout.layout.bounds();
                    (layout.position(bounds.origin), bounds)
                })
                .collect();
            rows.sort_by_key(|(position, _)| *position);
            rows
        })
    };
    let assert_gaps = |cx: &mut VisualTestContext, expected: &[f32]| {
        let gaps: Vec<f32> = rows(cx)
            .windows(2)
            .map(|pair| f32::from(pair[1].1.top() - pair[0].1.bottom()))
            .collect();
        assert!(
            gaps.len() == expected.len()
                && gaps
                    .iter()
                    .zip(expected)
                    .all(|(gap, expected)| (gap - expected).abs() < 1.),
            "{gaps:?} instead of {expected:?}"
        );
    };
    assert_gaps(cx, &[29., 5., 12., 4., 4., 12., 4., 4.5, 4.5, 8.]);

    let head = |cx: &mut VisualTestContext| {
        editor.read_with(cx, |editor, _| {
            editor.model.as_ref().unwrap().selection.head
        })
    };
    let laid_out = rows(cx);
    for (position, bounds) in &laid_out {
        for y in [bounds.top() + px(1.), bounds.bottom() - px(1.)] {
            cx.simulate_click(point(bounds.left() + px(1.), y), Modifiers::none());
            frame(cx);
            assert_eq!(head(cx), *position);
        }
    }
    let (goals, bounds) = laid_out[1];
    cx.simulate_click(
        point(bounds.left() + px(1.), bounds.top() - px(8.)),
        Modifiers::none(),
    );
    frame(cx);
    assert_eq!(head(cx), goals);
    assert_eq!(body(&editor, cx), saved);

    let (_, blank) = laid_out[7];
    cx.simulate_click(blank.center(), Modifiers::none());
    cx.simulate_input("Filled");
    frame(cx);
    assert_gaps(cx, &[29., 5., 12., 4., 4., 12., 4., 24.5, 4.5, 8.]);
}

#[gpui::test]
fn filling_a_blank_line_updates_the_height_of_a_heading_below_the_viewport(
    cx: &mut TestAppContext,
) {
    let mut content = vec![
        paragraph("One"),
        paragraph("Two"),
        json!({"type": "paragraph"}),
    ];
    content.push(json!({"type": "heading", "attrs": {"level": 2},
        "content": [{"type": "text", "text": "Scope"}]}));
    content.extend((0..30).map(|_| paragraph("After")));
    let (fixture, cx) = fixture(cx, content);
    let editor = fixture.editor.clone();
    cx.simulate_resize(gpui::size(px(600.), px(600.)));
    frame(cx);
    let hidden = editor.read_with(cx, |editor, _| {
        editor.list.viewport_bounds().bottom() - editor.list.bounds_for_item(2).unwrap().bottom()
    });
    cx.simulate_resize(gpui::size(px(600.), px(600.) - hidden));
    frame(cx);
    let extent = |cx: &mut VisualTestContext| {
        editor.read_with(cx, |editor, _| {
            let heading = editor.list.bounds_for_item(3).unwrap();
            assert!(heading.top() >= editor.list.viewport_bounds().bottom());
            f32::from(editor.list.max_offset_for_scrollbar().y)
        })
    };
    let before = extent(cx);
    editor.update(cx, |editor, cx| {
        let model = editor.model.as_mut().unwrap();
        let at = crate::editor::surface::block_layout(&model.document, 2)
            .unwrap()
            .1
            + 1;
        let revision = model.revision;
        let result = model.type_text(at..at, "Filled");
        editor.edited(revision, result, cx);
    });
    frame(cx);
    assert!((extent(cx) - before - 20.).abs() < 1.);
}

#[gpui::test]
fn replacing_many_lines_and_undoing_keeps_the_height_of_headings_below_the_viewport(
    cx: &mut TestAppContext,
) {
    let content = (0..5)
        .flat_map(|_| {
            [
                paragraph("zap"),
                json!({"type": "heading", "attrs": {"level": 2},
                    "content": [{"type": "text", "text": "Scope"}]}),
            ]
        })
        .collect();
    let (fixture, cx) = fixture(cx, content);
    let editor = fixture.editor.clone();
    cx.simulate_resize(gpui::size(px(600.), px(100.)));
    let extent = |cx: &mut VisualTestContext| {
        frame(cx);
        editor.read_with(cx, |editor, _| {
            f32::from(editor.list.max_offset_for_scrollbar().y)
        })
    };
    let step =
        |cx: &mut VisualTestContext,
         action: fn(&mut super::model::EditorModel) -> super::document::EditResult<()>| {
            editor.update(cx, |editor, cx| {
                let model = editor.model.as_mut().unwrap();
                let revision = model.revision;
                let result = action(model);
                editor.edited(revision, result, cx);
            });
        };
    let filled = extent(cx);
    editor.update(cx, |editor, cx| {
        editor.find("zap", FindOptions::default(), cx);
        editor.replace_found("", true, cx);
    });
    let blank = extent(cx);
    assert!((filled - blank - 100.).abs() < 1.);
    step(cx, |model| model.undo());
    assert!((extent(cx) - filled).abs() < 1.);
    step(cx, |model| model.redo());
    assert!((extent(cx) - blank).abs() < 1.);
}

#[gpui::test]
fn a_quote_keeps_its_space_when_the_title_line_becomes_a_list(cx: &mut TestAppContext) {
    let (fixture, cx) = fixture(
        cx,
        vec![
            json!({"type": "heading", "attrs": {"level": 1},
                "content": [{"type": "text", "text": "Title"}]}),
            json!({"type": "blockquote", "content": [paragraph("Said")]}),
        ],
    );
    let editor = fixture.editor.clone();
    let gap = |cx: &mut VisualTestContext| {
        frame(cx);
        editor.read_with(cx, |editor, _| {
            let mut rows: Vec<_> = editor
                .layouts
                .values()
                .map(|layout| layout.layout.bounds())
                .collect();
            rows.sort_by(|a, b| a.top().partial_cmp(&b.top()).unwrap());
            f32::from(rows[1].top() - rows[0].bottom())
        })
    };
    editor.update(cx, |editor, cx| {
        editor.title = Some("Title".into());
        cx.notify();
    });
    assert!((gap(cx) - 5.).abs() < 1.);
    editor.update(cx, |editor, cx| {
        editor
            .model
            .as_mut()
            .unwrap()
            .select(super::model::Selection::caret(1));
        editor.command(super::menu::BlockCommand::Paragraph, cx);
        editor.command(super::menu::BlockCommand::BulletList, cx);
    });
    assert!((gap(cx) - 12.).abs() < 1.);
}

#[gpui::test]
fn typing_projects_edited_and_new_blocks_synchronously_without_stale_frame_or_scroll_jump(
    cx: &mut TestAppContext,
) {
    let (fixture, cx) = fixture(cx, vec![paragraph("First"), paragraph("Hello")]);
    let editor = fixture.editor.clone();
    frame(cx);
    assert_eq!(
        editor.read_with(cx, |e, _| e.list.logical_scroll_top().item_ix),
        0
    );

    editor.update(cx, |editor, cx| {
        let model = editor.model.as_mut().unwrap();
        let end = model.document.units() - 1;
        model.select(super::model::Selection::caret(end));
        let before = model.revision;
        let result = model.type_text(end..end, " world");
        editor.edited(before, result, cx);
    });
    assert_eq!(
        editor.read_with(cx, |e, _| e.list.logical_scroll_top().item_ix),
        0
    );

    frame(cx);
    editor.read_with(cx, |editor, _| {
        assert!(editor.projecting.is_empty());
        let model = editor.model.as_ref().unwrap();
        let node = model.document.root.children.get(1).unwrap();
        let projected = editor
            .projection
            .get(&node.id)
            .expect("edited block projected on first frame");
        assert!(std::sync::Arc::ptr_eq(&projected.source, node));
        let layout = editor
            .layouts
            .get(&node.id)
            .expect("edited block layout recorded on first frame");
        assert_eq!(layout.row.text.as_ref(), "Hello world");
    });

    editor.update(cx, |editor, cx| {
        let model = editor.model.as_mut().unwrap();
        let before = model.revision;
        let result = model.split_block().and_then(|()| {
            let caret = model.selection.head;
            model.type_text(caret..caret, "Next")
        });
        editor.edited(before, result, cx);
    });
    frame(cx);
    editor.read_with(cx, |editor, _| {
        assert!(editor.projecting.is_empty());
        let model = editor.model.as_ref().unwrap();
        let node = model.document.root.children.get(2).unwrap();
        let projected = editor
            .projection
            .get(&node.id)
            .expect("new block projected on first frame");
        assert!(std::sync::Arc::ptr_eq(&projected.source, node));
        let layout = editor
            .layouts
            .get(&node.id)
            .expect("new block layout recorded on first frame");
        assert_eq!(layout.row.text.as_ref(), "Next");
    });

    let many: Vec<Value> = (0..60).map(|i| paragraph(&format!("Line {i}"))).collect();
    let fragment =
        Document::parse(json!({"type": "doc", "content": many}).to_string().into()).expect("doc");
    editor.update(cx, |editor, cx| {
        let model = editor.model.as_mut().unwrap();
        let before = model.revision;
        let result = model.replace_all(fragment);
        editor.edited(before, result, cx);
    });
    editor.update(cx, |editor, cx| {
        let model = editor.model.as_mut().unwrap();
        let end = model.document.units() - 1;
        model.select(super::model::Selection::caret(end));
        editor.reveal_caret();
        cx.notify();
    });
    frame(cx);
    assert!(
        editor.read_with(cx, |e, _| e.list.logical_scroll_top().item_ix > 0),
        "editor should be scrolled down to the tail of the document"
    );
    editor.update(cx, |editor, cx| {
        let model = editor.model.as_mut().unwrap();
        let end = model.document.units() - 1;
        let start = end - "Line 59".len() - 4;
        model.select(super::model::Selection {
            anchor: start,
            head: end,
        });
        let before = model.revision;
        let result = model.replace(start..end, "pasted replacement line longer than both");
        editor.edited(before, result, cx);
    });
    frame(cx);
    editor.read_with(cx, |editor, _| {
        let model = editor.model.as_ref().unwrap();
        let last = model.document.root.children.get(58).unwrap();
        assert!(
            editor.list.logical_scroll_top().item_ix > 0,
            "cross-paragraph replace must keep the viewport scrolled near the caret"
        );
        let layout = editor
            .layouts
            .get(&last.id)
            .expect("merged caret paragraph must remain visible after list reset");
        assert!(
            layout
                .row
                .text
                .contains("pasted replacement line longer than both")
        );
    });

    let table = json!({
        "type": "table",
        "content": (0..25).map(|r| json!({
            "type": "tableRow",
            "content": [{"type": "tableCell", "content": [paragraph(&format!("Cell {r}"))]}]
        })).collect::<Vec<_>>()
    });
    let mut blocks = vec![table];
    blocks.extend((0..140).map(|i| paragraph(&format!("Paragraph {i}"))));
    let table_doc = Document::parse(json!({"type": "doc", "content": blocks}).to_string().into())
        .expect("table doc");
    editor.update(cx, |editor, cx| {
        let model = editor.model.as_mut().unwrap();
        let before = model.revision;
        let result = model.replace_all(table_doc);
        let end = model.document.units() - 1;
        model.select(super::model::Selection::caret(end));
        editor.edited(before, result, cx);
    });
    let table_id = editor.read_with(cx, |e, _| {
        e.model
            .as_ref()
            .unwrap()
            .document
            .root
            .children
            .get(0)
            .unwrap()
            .id
    });
    editor.update(cx, |editor, cx| {
        editor.list.scroll_to(gpui::ListOffset {
            item_ix: 0,
            offset_in_item: px(0.),
        });
        cx.notify();
    });
    settle(cx, |cx| {
        editor.read_with(cx, |e, _| e.projection.contains_key(&table_id))
    });
    editor.update(cx, |editor, cx| {
        editor.list.scroll_to(gpui::ListOffset {
            item_ix: 0,
            offset_in_item: px(120.),
        });
        editor.projection.remove(&table_id);
        cx.notify();
    });
    settle(cx, |cx| {
        editor.read_with(cx, |e, _| e.projection.contains_key(&table_id))
    });
    frame(cx);
    assert_eq!(
        editor.read_with(cx, |e, _| e.list.logical_scroll_top()),
        gpui::ListOffset {
            item_ix: 0,
            offset_in_item: px(120.),
        }
    );
}

#[gpui::test]
fn scrolling_after_a_heading_over_many_rows_moves_the_note_by_the_scrolled_distance(
    cx: &mut TestAppContext,
) {
    let rows = (0..120).map(|i| paragraph(&format!("Line {i}"))).collect();
    let (fixture, cx) = fixture(cx, rows);
    let editor = fixture.editor.clone();
    let scroll = |cx: &mut VisualTestContext, distance: f32| {
        editor.update(cx, |editor, cx| {
            editor.list.scroll_by(px(distance));
            cx.notify();
        });
        frame(cx);
    };
    for _ in 0..40 {
        scroll(cx, 200.);
    }
    let row_top = |cx: &mut VisualTestContext, index: usize| {
        editor.read_with(cx, |editor, _| {
            editor
                .list
                .bounds_for_item(index)
                .expect("the row is visible")
                .top()
        })
    };
    for undo in [false, true] {
        editor.update(cx, |editor, cx| {
            let model = editor.model.as_mut().unwrap();
            let before = model.revision;
            let result = if undo {
                model.undo()
            } else {
                let head = model.document.units() - 1;
                model.select(super::model::Selection { anchor: 1, head });
                model.set_block("heading", Some(1))
            };
            editor.edited(before, result, cx);
        });
        frame(cx);
        let row = editor.read_with(cx, |editor, _| editor.list.logical_scroll_top().item_ix + 1);
        let top = row_top(cx, row);
        scroll(cx, -200.);
        assert_eq!(row_top(cx, row) - top, px(200.), "undo: {undo}");
    }
}

#[gpui::test]
fn pasted_attachment_backs_up_on_its_own_only_with_pro_and_cloud_sync_on(cx: &mut TestAppContext) {
    const ONE_PX_PNG: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0a, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];

    let (fixture, cx) = fixture(cx, vec![paragraph("Synced note")]);
    let editor = fixture.editor.clone();
    let runtime = fixture._runtime.clone();
    let vault = fixture.directory.path().join("vault");
    let session = editor.read_with(cx, |e, _| e.init.session_id.clone());
    editor.update(cx, |e, cx| e.configure_attachments(vault.clone(), cx));

    let account = |pro: bool| crate::product::account::Account {
        user: Some(crate::product::account::User {
            id: "user-1".into(),
            email: Some("owner@example.com".into()),
            created_at: None,
        }),
        claims: pro.then(|| crate::product::account::Claims {
            entitlements: vec!["hyprnote_pro".into()],
            ..Default::default()
        }),
        ..Default::default()
    };
    let backups = || -> Vec<(String, i64, i64)> {
        let session = session.clone();
        block_on(
            runtime
                .submit(move |services| async move {
                    Ok(sqlx::query_as(
                        "SELECT substr(a.relative_path, 13), a.cloud_sync_enabled,
                                (SELECT COUNT(*) FROM attachment_transfer_jobs AS job
                                 WHERE job.attachment_id = a.id AND job.direction = 'upload'
                                   AND job.phase = 'queued')
                         FROM session_attachments AS a
                         WHERE a.session_id = ?
                         ORDER BY a.created_at, a.rowid",
                    )
                    .bind(session.0.as_ref())
                    .fetch_all(services.db.pool())
                    .await
                    .unwrap())
                })
                .unwrap()
                .receive(),
        )
        .unwrap()
    };
    let paste = |cx: &mut VisualTestContext| {
        editor.update(cx, |e, cx| {
            e.paste_image(
                gpui::Image::from_bytes(gpui::ImageFormat::Png, ONE_PX_PNG.to_vec()),
                cx,
            )
        });
        settle(cx, |cx| {
            editor.read_with(cx, |e, _| !e.is_attachment_importing())
        });
    };
    let flags = |rows: Vec<(String, i64, i64)>| -> Vec<(i64, i64)> {
        rows.into_iter()
            .map(|(_, enabled, queued)| (enabled, queued))
            .collect()
    };
    let set_device_home = |here: bool| {
        let session = session.clone();
        block_on(
            runtime
                .submit(move |services| async move {
                    let moved = sqlx::query(
                        "UPDATE app_settings SET value_json = json_quote(CASE WHEN ?1
                           THEN (SELECT workspace_id FROM sessions WHERE id = ?2)
                           ELSE 'another-home' END)
                         WHERE id = 'device_home_workspace_id'",
                    )
                    .bind(here)
                    .bind(session.0.as_ref())
                    .execute(services.db.pool())
                    .await
                    .unwrap();
                    assert_eq!(moved.rows_affected(), 1);
                    Ok(())
                })
                .unwrap()
                .receive(),
        )
        .unwrap()
    };

    cx.update(|_, cx| {
        crate::product::account::set(account(false), cx);
        crate::product::cloud::attachments::set_cloud_sync_enabled(true, cx);
    });
    paste(cx);
    cx.update(|_, cx| {
        crate::product::account::set(account(true), cx);
        crate::product::cloud::attachments::set_cloud_sync_enabled(false, cx);
    });
    paste(cx);
    cx.run_until_parked();
    assert_eq!(flags(backups()), [(0, 0), (0, 0)]);

    cx.update(|_, cx| crate::product::cloud::attachments::set_cloud_sync_enabled(true, cx));
    set_device_home(true);
    paste(cx);
    settle(cx, |cx| {
        editor.read_with(cx, |e, _| !e.has_pending_attachment_tasks())
    });
    set_device_home(false);
    assert_eq!(flags(backups()), [(0, 0), (0, 0), (0, 0)]);

    editor.update(cx, |e, cx| {
        e.paste_image(
            gpui::Image::from_bytes(gpui::ImageFormat::Png, ONE_PX_PNG.to_vec()),
            cx,
        );
        e.model.as_mut().unwrap().read_only = true;
    });
    settle(cx, |cx| {
        editor.read_with(cx, |e, _| e.pending_attachment_preview().is_some())
    });
    cx.run_until_parked();
    assert_eq!(flags(backups()), [(0, 0), (0, 0), (0, 0), (0, 0)]);
    editor.update(cx, |e, cx| {
        e.model.as_mut().unwrap().read_only = false;
        e.insert_pending_attachment(cx);
    });
    settle(cx, |_| {
        backups().last().is_some_and(|row| row.1 == 1 && row.2 == 1)
    });

    paste(cx);
    settle(cx, |_| {
        backups().last().is_some_and(|row| row.1 == 1 && row.2 == 1)
    });
    let local_id = backups().last().unwrap().0.clone();
    settle(cx, |cx| {
        editor.read_with(cx, |e, _| {
            e.attachment_backup_state(&local_id)
                .is_some_and(|backup| backup.status() == super::AttachmentBackupStatus::Syncing)
        })
    });
    assert_eq!(flags(backups()), [(0, 0), (0, 0), (0, 0), (1, 1), (1, 1)]);
}

#[gpui::test]
fn dictation_the_note_rejects_is_not_taken_and_the_note_is_unchanged(cx: &mut TestAppContext) {
    let (fixture, cx) = fixture(
        cx,
        vec![json!({"type": "futureWidget"}), paragraph("Keep me")],
    );
    let editor = fixture.editor.clone();
    editor.update_in(cx, |editor, window, cx| editor.focus.focus(window, cx));
    cx.simulate_keystrokes("secondary-a");
    frame(cx);

    let focus = editor.read_with(cx, |editor, _| editor.focus.clone());
    let eligible =
        cx.update(|window, cx| crate::ui::input::TypeDictation::send(None, &focus, window, cx));
    let taken = cx.update(|window, cx| {
        crate::ui::input::TypeDictation::send(Some("Dictated".into()), &focus, window, cx)
    });

    assert!(eligible);
    assert!(!taken);
    let doc = body(&editor, cx);
    assert_eq!(doc["content"][0]["type"], "futureWidget");
    assert_eq!(doc["content"][1]["content"][0]["text"], "Keep me");
}

#[gpui::test]
fn show_changes_marks_a_removed_block_and_reports_an_edit_with_nothing_to_show(
    cx: &mut TestAppContext,
) {
    let (fixture, cx) = fixture(cx, vec![paragraph("A"), paragraph("C")]);
    let body = |content: Vec<Value>| json!({"type": "doc", "content": content}).to_string();
    let before = body(vec![paragraph("A"), paragraph("B"), paragraph("C")]);
    let after = body(vec![paragraph("A"), paragraph("C")]);
    let json = "prosemirror_json";
    fixture.editor.update(cx, |editor, cx| {
        assert_eq!(
            editor.show_changes("removed".into(), (&before, json), (&after, json), cx),
            Some(true)
        );
        assert_eq!(editor.changes_for_test(), (0, 1));
        assert_eq!(editor.showing_changes().map(|id| &**id), Some("removed"));
        assert_eq!(
            editor.show_changes("same".into(), (&after, json), (&after, json), cx),
            Some(false)
        );
        assert_eq!(editor.showing_changes(), None);
    });
    frame(cx);
}

#[gpui::test]
fn show_changes_matches_an_image_summary_and_clears_for_good_after_an_edit_is_undone(
    cx: &mut TestAppContext,
) {
    let image = json!({"type": "image", "attrs": {"src": "https://example.com/a.png"}});
    let (fixture, cx) = fixture(
        cx,
        vec![paragraph("B"), image.clone(), json!({"type": "paragraph"})],
    );
    let body = |content: Vec<Value>| json!({"type": "doc", "content": content}).to_string();
    let before = body(vec![paragraph("A"), image.clone()]);
    let after = body(vec![paragraph("B"), image]);
    let json = "prosemirror_json";
    fixture.editor.update(cx, |editor, cx| {
        assert_eq!(
            editor.show_changes("image".into(), (&before, json), (&after, json), cx),
            Some(true)
        );
        assert_eq!(editor.changes_for_test(), (1, 0));
        let model = editor.model.as_mut().unwrap();
        model.type_text(1..1, "x").unwrap();
        assert_eq!(editor.showing_changes(), None);
        editor.model.as_mut().unwrap().undo().unwrap();
        assert_eq!(editor.showing_changes(), None);
    });
    frame(cx);
}

fn caret_reports(cx: &mut VisualTestContext) -> usize {
    frame(cx);
    cx.update(|window, cx| window.simulate_next_frame(cx))
}

fn reported_caret(
    editor: &Entity<EditorPane>,
    cx: &mut VisualTestContext,
) -> gpui::Bounds<gpui::Pixels> {
    editor.update_in(cx, |editor, window, cx| {
        let head = editor.model.as_ref().unwrap().selection.head;
        gpui::EntityInputHandler::bounds_for_range(
            editor,
            head..head,
            Default::default(),
            window,
            cx,
        )
        .unwrap()
    })
}

fn caret_to_start(editor: &Entity<EditorPane>, cx: &mut VisualTestContext) {
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    editor.update_in(cx, |editor, window, cx| {
        editor.focus.clone().focus(window, cx);
        editor
            .model
            .as_mut()
            .unwrap()
            .move_document_boundary(false, false);
        cx.notify();
    });
    frame(cx);
    caret_reports(cx);
}

#[gpui::test]
fn moving_the_caret_repositions_the_input_method_once(cx: &mut TestAppContext) {
    let content = vec![
        paragraph("Synthetic first line"),
        json!({"type": "taskList", "content": [{"type": "taskItem",
            "attrs": {"checked": false, "status": "todo", "taskId": "t1", "taskItemId": "i1"},
            "content": [paragraph("합성 할 일")]}]}),
        json!({"type": "table", "content": [{"type": "tableRow", "content": [
            {"type": "tableCell", "content": [paragraph("셀 하나")]},
            {"type": "tableCell", "content": [paragraph("セル")]}]}]}),
        paragraph("last"),
    ];
    let (fixture, cx) = fixture(cx, content);
    let editor = fixture.editor.clone();
    caret_to_start(&editor, cx);
    assert_eq!(caret_reports(cx), 0);
    for key in ["right", "down", "right", "down", "right", "tab", "down"] {
        cx.simulate_keystrokes(key);
        assert_eq!(caret_reports(cx), 1, "{key}");
        assert_eq!(caret_reports(cx), 0, "{key}");
    }
}

#[gpui::test]
fn the_input_method_follows_the_caret_to_the_end_of_a_wrapped_row(cx: &mut TestAppContext) {
    let (fixture, cx) = fixture(cx, vec![paragraph(&"synthetic words ".repeat(20))]);
    let editor = fixture.editor.clone();
    cx.simulate_resize(gpui::size(gpui::px(320.), gpui::px(600.)));
    caret_to_start(&editor, cx);
    let start = reported_caret(&editor, cx);
    cx.simulate_keystrokes("end");
    frame(cx);
    let end = reported_caret(&editor, cx);
    assert_eq!(end.top(), start.top());
    assert!(end.left() > start.left());
}

#[gpui::test]
fn scrolling_the_caret_out_of_view_leaves_the_input_method_in_place(cx: &mut TestAppContext) {
    let (fixture, cx) = fixture(cx, vec![paragraph(&"synthetic words ".repeat(200))]);
    let editor = fixture.editor.clone();
    cx.simulate_resize(gpui::size(gpui::px(320.), gpui::px(400.)));
    let scroll = |cx: &mut VisualTestContext, distance: f32| {
        editor.update(cx, |editor, cx| {
            editor.list.scroll_by(gpui::px(distance));
            cx.notify();
        });
    };
    caret_to_start(&editor, cx);
    assert_eq!(caret_reports(cx), 0);
    scroll(cx, 300.);
    assert_eq!(caret_reports(cx), 0);
    editor.read_with(cx, |editor, _| {
        let head = editor.model.as_ref().unwrap().selection.head;
        let caret = editor
            .layouts
            .values()
            .find_map(|layout| layout.caret_bounds(head, false))
            .unwrap();
        assert!(!editor.viewport.unwrap().intersects(&caret));
    });
    scroll(cx, -300.);
    assert_eq!(caret_reports(cx), 1);
}

#[gpui::test]
fn adding_and_removing_lines_in_a_scrolled_note_keeps_the_text_in_place(cx: &mut TestAppContext) {
    let (fixture, cx) = fixture(cx, vec![paragraph("Agenda item"); 80]);
    let editor = fixture.editor.clone();
    let inset = px(80.);
    cx.simulate_resize(gpui::size(px(700.), px(600.)));
    editor.update(cx, |editor, cx| editor.set_bottom_inset(inset, cx));
    caret_to_start(&editor, cx);
    let caret_in = |index: usize, cx: &mut VisualTestContext| {
        editor.update(cx, |editor, cx| {
            let model = editor.model.as_mut().unwrap();
            let start = model.document.root.children.prefix(index);
            model.select(super::model::Selection::caret(start + 7));
            cx.notify();
        });
        frame(cx);
        reported_caret(&editor, cx)
    };
    let press = |key: &str, cx: &mut VisualTestContext| {
        cx.simulate_keystrokes(key);
        wait_until(cx.executor(), "the caret settle", || caret_reports(cx) == 0);
        let top = editor.read_with(cx, |editor, _| editor.list.logical_scroll_top());
        (top, reported_caret(&editor, cx))
    };
    let top = gpui::ListOffset {
        item_ix: 30,
        offset_in_item: px(10.),
    };
    let scroll = |cx: &mut VisualTestContext| {
        editor.update(cx, |editor, cx| {
            editor.list.scroll_to(top);
            cx.notify();
        });
        frame(cx);
    };
    scroll(cx);
    let line = caret_in(36, cx);
    let row = caret_in(37, cx).top() - line.top();
    caret_in(36, cx);
    for (key, rows) in [
        ("enter", 1.),
        ("secondary-z", 0.),
        ("enter", 1.),
        ("enter", 2.),
        ("backspace", 1.),
    ] {
        let (now, caret) = press(key, cx);
        assert_eq!(now, top, "{key}");
        assert_eq!(caret.top(), line.top() + row * rows, "{key}");
    }

    let viewport = editor.read_with(cx, |editor, _| editor.viewport.unwrap());
    for edge in [viewport.bottom() - inset, viewport.bottom()] {
        scroll(cx);
        caret_in(36 + ((edge - line.bottom()) / row) as usize, cx);
        let (_, caret) = press("enter", cx);
        assert_eq!(caret.bottom(), viewport.bottom() - inset);
    }
}

#[gpui::test]
fn moving_down_a_long_note_keeps_the_caret_above_the_chat_bar(cx: &mut TestAppContext) {
    let code = json!({"type": "codeBlock", "content": [
        {"type": "text", "text": "Agenda\n".repeat(59)}]});
    let inset = px(80.);
    for content in [vec![paragraph("Agenda"); 60], vec![code]] {
        let mut cx = cx.clone();
        let (fixture, cx) = fixture(&mut cx, content);
        let editor = fixture.editor.clone();
        editor.update(cx, |editor, cx| editor.set_bottom_inset(inset, cx));
        caret_to_start(&editor, cx);
        for line in 1..60 {
            cx.simulate_keystrokes("down");
            settle(cx, |cx| caret_reports(cx) == 0);
            let caret = reported_caret(&editor, cx);
            let viewport = editor.read_with(cx, |editor, _| editor.viewport.unwrap());
            assert!(caret.bottom() <= viewport.bottom() - inset, "line {line}");
        }
    }
}

#[gpui::test]
fn a_pane_too_short_for_the_chat_bar_stops_scrolling_to_the_caret(cx: &mut TestAppContext) {
    for (height, inset) in [(100., 80.), (24., 0.)] {
        let mut cx = cx.clone();
        let (fixture, cx) = fixture(&mut cx, vec![paragraph("Agenda"); 60]);
        let editor = fixture.editor.clone();
        editor.update(cx, |editor, cx| editor.set_bottom_inset(px(inset), cx));
        cx.simulate_resize(gpui::size(px(500.), px(height)));
        caret_to_start(&editor, cx);
        for key in ["down", "enter", "a", "secondary-z"] {
            cx.simulate_keystrokes(key);
            settle(cx, |cx| caret_reports(cx) == 0);
            let caret = reported_caret(&editor, cx);
            let viewport = editor.read_with(cx, |editor, _| editor.viewport.unwrap());
            assert!(
                (caret.top() - viewport.top()).abs() < px(1.),
                "{height} {key}"
            );
        }
    }
}

#[gpui::test]
fn an_inactive_window_leaves_the_input_method_to_the_active_one(cx: &mut TestAppContext) {
    let (fixture, cx) = fixture(cx, vec![paragraph("Synthetic line"), paragraph("last")]);
    let editor = fixture.editor.clone();
    caret_to_start(&editor, cx);
    cx.deactivate_window();
    assert_eq!(caret_reports(cx), 0);
    editor.update(cx, |editor, cx| {
        editor
            .model
            .as_mut()
            .unwrap()
            .move_document_boundary(true, false);
        cx.notify();
    });
    assert_eq!(caret_reports(cx), 0);
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    assert_eq!(caret_reports(cx), 1);
}

#[gpui::test]
fn returning_to_the_note_reports_an_unmoved_caret(cx: &mut TestAppContext) {
    let (fixture, cx) = fixture(cx, vec![paragraph("Synthetic line")]);
    let editor = fixture.editor.clone();
    caret_to_start(&editor, cx);
    let show = |away: bool, cx: &mut VisualTestContext| {
        fixture.harness.update(cx, |harness, cx| {
            harness.away = away;
            cx.notify();
        });
    };
    let caret = reported_caret(&editor, cx);
    show(true, cx);
    assert_eq!(caret_reports(cx), 0);
    show(false, cx);
    editor.update_in(cx, |editor, window, cx| {
        editor.focus.clone().focus(window, cx)
    });
    assert_eq!(caret_reports(cx), 1);
    assert_eq!(reported_caret(&editor, cx), caret);
}

#[gpui::test]
fn a_draft_typed_before_its_note_was_stored_saves_only_over_that_note(cx: &mut TestAppContext) {
    const NOT_SAVED: &str = "What you typed isn't saved yet. Copy it before you close Anarlog.";
    let (fixture, cx) = fixture(cx, vec![]);
    let runtime = fixture._runtime.clone();
    let execute = |sql: &'static str, params: Vec<Value>| {
        block_on(
            runtime
                .submit(move |services| async move {
                    services
                        .executor
                        .execute(sql.into(), params)
                        .await
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))
                })
                .unwrap()
                .receive(),
        )
        .unwrap()
    };
    let doc = |text| json!({"type": "doc", "content": [paragraph(text)]}).to_string();
    let other = doc("Written elsewhere");
    for case in [
        "stored",
        "stored behind the save",
        "changed",
        "changed unwatched",
        "deleted",
    ] {
        let session = OpenSession::unstored(case.into(), "".into());
        let id = session.summary.id.clone();
        let base = session.note.clone().unwrap();
        let context = LaneContext {
            runtime: runtime.clone(),
        };
        let editor = cx.update(|window, cx| {
            let init = EditorInit {
                session_id: id.clone(),
                document: base.clone(),
                return_focus: cx.focus_handle(),
            };
            cx.new(|cx| EditorPane::new(context, init, window, cx))
        });
        settle(cx, |cx| {
            editor.read_with(cx, |editor, _| editor.is_loaded())
        });
        let (release, held) = futures::channel::oneshot::channel::<()>();
        let hold = runtime
            .submit(move |_| async move {
                let _ = held.await;
                Ok(())
            })
            .unwrap();
        editor.update(cx, |editor, cx| {
            let model = editor.model.as_mut().unwrap();
            let before = model.revision;
            let result = Document::parse(doc("Typed early").into())
                .and_then(|document| model.replace_all(document));
            editor.edited(before, result, cx);
        });
        let flush = editor.update(cx, |editor, _| editor.flush());
        let behind = case == "stored behind the save";
        if behind {
            settle(cx, |cx| {
                editor.read_with(cx, |editor, _| editor.journal.as_ref().unwrap().is_saving())
            });
        }
        release.send(()).unwrap();
        if behind {
            block_on(runtime.store_note(session.clone()).unwrap().receive()).unwrap();
        }
        block_on(hold.receive()).unwrap();
        let flushed = block_on(flush).unwrap();
        if !behind {
            assert!(matches!(flushed, Err(ServiceError::Conflict)), "{case}");
            settle(cx, |cx| {
                editor.read_with(cx, |editor, _| editor.shows_retry_save())
            });
            editor.read_with(cx, |editor, _| {
                assert!(
                    editor.can_mutate_document() && !editor.save_conflict(),
                    "{case}"
                );
                assert_eq!(editor.message, NOT_SAVED, "{case}");
            });
        }
        match case {
            "stored" => block_on(runtime.store_note(session.clone()).unwrap().receive()).unwrap(),
            "changed" | "changed unwatched" => {
                if case == "changed unwatched" {
                    editor.read_with(cx, |editor, _| editor.watch_cancel.cancel());
                }
                let mut changed = session.clone();
                changed.note.as_mut().unwrap().body = other.as_str().into();
                block_on(runtime.store_note(changed).unwrap().receive()).unwrap();
                if case == "changed unwatched" {
                    editor.update(cx, |editor, cx| editor.retry_save(cx));
                }
            }
            "deleted" => {
                execute(
                    "INSERT INTO sessions (id, title, deleted_at) VALUES (?1, 'Deleted', ?2)",
                    vec![json!(id), json!(base.updated_at)],
                );
                execute(
                    "INSERT INTO session_documents (id, session_id, kind, body_format, body, updated_at, deleted_at)
                     VALUES (?1, ?1, 'note', 'prosemirror_json', ?2, ?3, ?3)",
                    vec![json!(id), json!(base.body), json!(base.updated_at)],
                );
                let retried = editor.update(cx, |editor, _| editor.flush());
                assert!(matches!(
                    block_on(retried).unwrap(),
                    Err(ServiceError::Conflict)
                ));
            }
            _ => {}
        }
        settle(cx, |cx| {
            editor.read_with(cx, |editor, _| match case {
                "changed" | "changed unwatched" => editor.save_conflict(),
                "deleted" => editor.shows_retry_save(),
                _ => !editor.is_dirty(),
            })
        });
        if case.starts_with("changed") {
            editor.read_with(cx, |editor, cx| {
                assert_eq!(editor.message, "", "{case}");
                assert!(
                    matches!(
                        editor.flush_error(ServiceError::Conflict, cx),
                        ServiceError::Conflict
                    ),
                    "{case}"
                );
            });
        }
        let row = execute(
            "SELECT body, deleted_at IS NOT NULL AS deleted FROM session_documents WHERE id = ?",
            vec![json!(id)],
        )
        .remove(0);
        let stored = row["body"].as_str().unwrap();
        match case {
            "changed" | "changed unwatched" => assert_eq!(stored, other),
            "deleted" => assert_eq!(stored, base.body.as_ref()),
            _ => assert!(stored.contains("Typed early"), "{case}: {stored}"),
        }
        assert_eq!(row["deleted"], json!(i32::from(case == "deleted")));
        assert_eq!(texts(&editor, cx), ["Typed early"], "{case}");
    }
}

#[gpui::test]
fn a_draft_refused_before_its_note_was_stored_is_sent_again_once_it_is(cx: &mut TestAppContext) {
    let (fixture, cx) = fixture(cx, vec![]);
    let runtime = fixture._runtime.clone();
    let doc = |text| json!({"type": "doc", "content": [paragraph(text)]}).to_string();
    let hold = || {
        let (release, held) = futures::channel::oneshot::channel::<()>();
        let hold = runtime
            .submit(move |_| async move {
                let _ = held.await;
                Ok(())
            })
            .unwrap();
        move || {
            release.send(()).unwrap();
            block_on(hold.receive()).unwrap();
        }
    };
    for case in [
        "refused",
        "still saving",
        "typed on",
        "seen twice",
        "changed",
        "changed later",
        "deleted",
    ] {
        let mut session = OpenSession::unstored(case.into(), "".into());
        let base = session.note.clone().unwrap();
        let context = LaneContext {
            runtime: runtime.clone(),
        };
        let editor = cx.update(|window, cx| {
            let init = EditorInit {
                session_id: base.session_id.clone(),
                document: base.clone(),
                return_focus: cx.focus_handle(),
            };
            cx.new(|cx| EditorPane::new(context, init, window, cx))
        });
        settle(cx, |cx| {
            editor.read_with(cx, |editor, _| editor.is_loaded())
        });
        editor.read_with(cx, |editor, _| editor.watch_cancel.cancel());
        let refusals = Rc::new(Cell::new(0));
        cx.update(|_, cx| {
            let refusals = refusals.clone();
            cx.subscribe(&editor, move |_, event, _| {
                if matches!(event, EditorEvent::SaveFailed { .. }) {
                    refusals.set(refusals.get() + 1);
                }
            })
            .detach();
        });
        let write = |text, cx: &mut VisualTestContext| {
            editor.update(cx, |editor, cx| {
                let model = editor.model.as_mut().unwrap();
                let before = model.revision;
                let result = Document::parse(doc(text).into())
                    .and_then(|document| model.replace_all(document));
                editor.edited(before, result, cx);
            })
        };
        write("Typed early", cx);
        let first = editor.update(cx, |editor, _| editor.flush());
        assert!(matches!(
            block_on(first).unwrap(),
            Err(ServiceError::Conflict)
        ));
        settle(cx, |cx| {
            editor.read_with(cx, |editor, _| editor.shows_retry_save())
        });
        let release = hold();
        let refused = editor.update(cx, |editor, _| editor.flush());
        settle(cx, |cx| {
            editor.read_with(cx, |editor, _| editor.journal.as_ref().unwrap().is_saving())
        });
        if case == "changed" {
            session.note.as_mut().unwrap().body = doc("Written elsewhere").into();
        }
        let mut note = session.note.clone().unwrap();
        let see = |note: &DocumentSnapshot, observed_seq, cx: &mut VisualTestContext| {
            let mut seen = note.clone();
            seen.observed_seq = Some(observed_seq);
            editor.update_in(cx, |editor, window, cx| {
                editor.handle_watch_result(Ok(DocumentWatchEvent::Present(seen)), window, cx)
            })
        };
        if case == "still saving" {
            see(&note, 1, cx);
            release();
            assert!(matches!(
                block_on(refused).unwrap(),
                Err(ServiceError::Conflict)
            ));
            block_on(runtime.store_note(session.clone()).unwrap().receive()).unwrap();
        } else {
            release();
            assert!(matches!(
                block_on(refused).unwrap(),
                Err(ServiceError::Conflict)
            ));
            block_on(runtime.store_note(session.clone()).unwrap().receive()).unwrap();
            see(&note, 1, cx);
        }
        let change = |body: &str| {
            run_sql(
                &fixture,
                format!(
                    "UPDATE session_documents SET body = '{body}' WHERE id = '{}'",
                    base.id.0
                ),
            )
        };
        if case == "changed later" {
            note.body = doc("Written elsewhere").into();
            change(&note.body);
        }
        if matches!(case, "seen twice" | "changed later") {
            let release = hold();
            settle(cx, |cx| {
                editor.read_with(cx, |editor, _| {
                    matches!(
                        editor.lifecycle,
                        DocumentLifecycle::Loaded(SyncState::SaveConflict {
                            remote: ConflictRemote::Loading,
                            ..
                        })
                    )
                })
            });
            see(&note, 2, cx);
            editor.read_with(cx, |editor, _| {
                assert_eq!(editor.save_conflict(), case == "changed later", "{case}")
            });
            release();
        }
        let mut typed = "Typed early";
        if case == "typed on" {
            typed = "Typed early and later";
            write(typed, cx);
        }
        if case == "deleted" {
            run_sql(
                &fixture,
                format!(
                    "UPDATE session_documents SET deleted_at = updated_at WHERE id = '{}'",
                    base.id.0
                ),
            );
        }
        settle(cx, |cx| {
            editor.read_with(cx, |editor, _| match case {
                "changed" | "changed later" => editor.save_conflict(),
                "deleted" => editor.is_remotely_deleted(),
                _ => !editor.is_dirty(),
            })
        });
        if matches!(case, "changed" | "changed later") {
            note.body = doc("Written again").into();
            change(&note.body);
            editor.update(cx, |editor, cx| editor.keep_draft(cx));
            settle(cx, |cx| {
                editor.read_with(cx, |editor, _| {
                    editor
                        .conflict_external()
                        .is_some_and(|remote| remote.snapshot.body == note.body)
                })
            });
        }
        if case == "deleted" {
            run_sql(
                &fixture,
                format!(
                    "UPDATE session_documents SET deleted_at = NULL WHERE id = '{}'",
                    base.id.0
                ),
            );
        }
        let stored = block_on(
            runtime
                .load_document(base.id, None, CancellationToken::new())
                .unwrap()
                .receive(),
        )
        .unwrap()
        .unwrap();
        match case {
            "changed" | "changed later" | "deleted" => {
                assert_eq!(stored.body, note.body, "{case}")
            }
            _ => assert!(stored.body.contains(typed), "{case}"),
        }
        editor.read_with(cx, |editor, _| {
            let saves = editor.saved_snapshot().map_or(0, |(saves, _)| saves);
            assert_eq!(
                saves,
                u64::from(!matches!(case, "changed" | "changed later" | "deleted")),
                "{case}"
            );
        });
        assert_eq!(
            refusals.get(),
            2 + i32::from(matches!(case, "changed" | "changed later")),
            "{case}"
        );
        assert_eq!(texts(&editor, cx), [typed], "{case}");
    }
}

fn run_sql(fixture: &Fixture, statement: String) {
    let reply = fixture
        ._runtime
        .submit(move |services| async move {
            sqlx::raw_sql(sqlx::AssertSqlSafe(statement))
                .execute(services.db.pool())
                .await
                .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
            Ok(())
        })
        .unwrap();
    block_on(reply.receive()).unwrap();
}

const RESTORE_NOTES: &str =
    "DROP TABLE session_documents; ALTER TABLE interrupted RENAME TO session_documents;";

fn interrupt_reads(fixture: &Fixture) {
    run_sql(
        fixture,
        "ALTER TABLE session_documents RENAME TO interrupted;
         CREATE TABLE session_documents (unreadable);
         INSERT INTO session_documents VALUES (1);"
            .into(),
    );
}

fn rewrite_note(fixture: &Fixture, table: &str, text: &str, year: u32) {
    let body = json!({"type": "doc", "content": [paragraph(text)]});
    run_sql(
        fixture,
        format!(
            "UPDATE {table} SET body = '{body}', updated_at = '{year}-01-01T00:00:00.000Z' WHERE kind = 'note';"
        ),
    );
}

fn settle_as_time_passes(
    cx: &mut VisualTestContext,
    done: impl Fn(&mut VisualTestContext) -> bool,
) {
    settle(cx, |cx| {
        cx.executor().advance_clock(Duration::from_secs(1));
        done(cx)
    });
}

fn followed_note(cx: &mut TestAppContext) -> (Fixture, Entity<EditorPane>, &mut VisualTestContext) {
    let (fixture, cx) = fixture(cx, vec![paragraph("First")]);
    let editor = fixture.editor.clone();
    block_on(editor.update(cx, |editor, _| editor.flush()))
        .unwrap()
        .unwrap();
    cx.update(|window, cx| window.blur(cx));
    (fixture, editor, cx)
}

fn notice(editor: &Entity<EditorPane>, cx: &mut VisualTestContext) -> String {
    editor.read_with(cx, |editor, _| editor.message.clone())
}

fn type_x(editor: &Entity<EditorPane>, cx: &mut VisualTestContext) {
    editor.update_in(cx, |editor, window, cx| {
        gpui::EntityInputHandler::replace_text_in_range(editor, None, "x", window, cx)
    });
}

#[gpui::test]
fn a_note_catches_up_after_its_updates_were_interrupted(cx: &mut TestAppContext) {
    let (fixture, editor, cx) = followed_note(cx);

    interrupt_reads(&fixture);
    rewrite_note(&fixture, "interrupted", "Second", 2098);
    cx.executor().advance_clock(Duration::from_secs(1));
    run_sql(&fixture, RESTORE_NOTES.into());
    settle_as_time_passes(cx, |cx| texts(&editor, cx) == ["Second"]);
    assert_eq!(notice(&editor, cx), "");

    interrupt_reads(&fixture);
    settle_as_time_passes(cx, |cx| !notice(&editor, cx).is_empty());
    run_sql(&fixture, RESTORE_NOTES.into());
    type_x(&editor, cx);
    assert!(!notice(&editor, cx).is_empty());
    settle_as_time_passes(cx, |cx| {
        !editor.read_with(cx, |editor, _| editor.is_dirty()) && notice(&editor, cx).is_empty()
    });
    rewrite_note(&fixture, "session_documents", "Third", 2099);
    settle(cx, |cx| texts(&editor, cx) == ["Third"]);
}

#[gpui::test]
fn saving_alone_does_not_say_updates_are_back(cx: &mut TestAppContext) {
    let (_fixture, editor, cx) = followed_note(cx);
    editor.update_in(cx, |editor, window, cx| {
        editor.handle_watch_result(Err("unreadable".into()), window, cx)
    });
    let stopped = notice(&editor, cx);
    type_x(&editor, cx);
    settle(cx, |cx| {
        !editor.read_with(cx, |editor, _| editor.is_dirty())
    });
    assert_eq!(notice(&editor, cx), stopped);
}

fn move_text_into(fixture: &Fixture, note: &SessionId, cx: &mut VisualTestContext) {
    use crate::meeting::{
        ai::{MeetingTool, ToolContext},
        tools::{Approvals, executor},
    };
    run_sql(
        fixture,
        r#"INSERT INTO sessions (id, title) VALUES ('from', 'From');
        INSERT INTO session_documents (id, session_id, kind, body) VALUES ('from', 'from', 'note',
        '{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Budget"}]}]}');"#
            .into(),
    );
    let approvals = Approvals::default();
    let call = executor(fixture._runtime.clone(), approvals.clone(), None)(
        MeetingTool::MoveMeetingContents {
            source_meeting_id: Some("from".into()),
            target_meeting_id: note.0.to_string(),
        },
        ToolContext {
            call_id: "move".into(),
            review: Some(Arc::new(|_| true)),
            ..Default::default()
        },
        Default::default(),
    );
    let moved = fixture._runtime.service(move |_| call).unwrap();
    wait_until(cx.executor(), "the move wait for review", || {
        approvals.is_pending("move")
    });
    approvals.resolve("move", true);
    assert_eq!(block_on(moved.receive()).unwrap()["status"], "moved");
}

#[gpui::test]
fn text_moved_into_an_open_note_keeps_the_cursor_and_undo(cx: &mut TestAppContext) {
    let (fixture, cx) = fixture(cx, vec![paragraph("Agenda"), paragraph("Owners")]);
    let editor = fixture.editor.clone();
    let runtime = fixture._runtime.clone();
    let shown = |agenda: &str| json!([paragraph(agenda), paragraph("Owners"), paragraph("Budget")]);
    let note = editor.read_with(cx, |editor, _| editor.init.session_id.clone());
    let saved = |cx: &mut VisualTestContext| {
        settle(cx, |cx| {
            editor.read_with(cx, |editor, _| !editor.is_dirty())
        });
        let open = runtime
            .open_session(note.clone(), Default::default())
            .unwrap();
        let document = block_on(open.receive()).unwrap().note.unwrap();
        let body: Value = serde_json::from_str(&document.body).unwrap();
        body["content"].clone()
    };
    editor.update_in(cx, |editor, window, cx| {
        editor.focus.focus(window, cx);
        let model = editor.model.as_mut().unwrap();
        model.select(super::model::Selection::caret(1));
    });
    type_x(&editor, cx);
    saved(cx);
    let selection = editor.read_with(cx, |editor, _| editor.model.as_ref().unwrap().selection);

    move_text_into(&fixture, &note, cx);
    settle(cx, |cx| body(&editor, cx)["content"] == shown("xAgenda"));
    assert_eq!(saved(cx), shown("xAgenda"));
    editor.read_with(cx, |editor, _| {
        assert_eq!(editor.model.as_ref().unwrap().selection, selection);
        assert!(!editor.has_external());
    });
    type_x(&editor, cx);
    assert_eq!(saved(cx), shown("xxAgenda"));
    for text in ["xAgenda", "Agenda"] {
        editor.update(cx, |editor, cx| editor.undo_for_test(cx));
        assert_eq!(saved(cx), shown(text));
    }
}

#[gpui::test]
fn a_move_that_drops_blank_lines_still_asks_and_saves_nothing(cx: &mut TestAppContext) {
    let blank = json!({"type": "paragraph"});
    let (fixture, cx) = fixture(cx, vec![paragraph("Agenda"), blank, paragraph("Owners")]);
    let editor = fixture.editor.clone();
    let note = editor.read_with(cx, |editor, _| editor.init.session_id.clone());
    editor.update_in(cx, |editor, window, cx| editor.focus.focus(window, cx));
    block_on(editor.update(cx, |editor, _| editor.flush()))
        .unwrap()
        .unwrap();
    move_text_into(&fixture, &note, cx);
    settle(cx, |cx| {
        editor.read_with(cx, |editor, _| editor.has_external())
    });
    assert_eq!(texts(&editor, cx), ["Agenda", "", "Owners"]);
    assert!(!editor.read_with(cx, |editor, _| editor.is_dirty()));
}

#[gpui::test]
fn another_change_with_the_time_of_a_move_still_asks(cx: &mut TestAppContext) {
    let (fixture, editor, cx) = followed_note(cx);
    let note = editor.read_with(cx, |editor, _| editor.init.session_id.clone());
    editor.update_in(cx, |editor, window, cx| editor.focus.focus(window, cx));
    move_text_into(&fixture, &note, cx);
    settle(cx, |cx| texts(&editor, cx) == ["First", "Budget"]);

    let other = json!({"type": "doc", "content":
        [paragraph("First"), paragraph("Budget"), paragraph("Other")]});
    run_sql(
        &fixture,
        format!(
            "UPDATE session_documents SET body = '{other}' WHERE id = '{}';",
            note.0
        ),
    );
    settle(cx, |cx| {
        editor.read_with(cx, |editor, _| editor.has_external())
    });
    assert_eq!(texts(&editor, cx), ["First", "Budget"]);
}

#[gpui::test]
fn a_move_does_not_answer_for_an_earlier_outside_change(cx: &mut TestAppContext) {
    let (fixture, editor, cx) = followed_note(cx);
    let note = editor.read_with(cx, |editor, _| editor.init.session_id.clone());
    editor.update_in(cx, |editor, window, cx| editor.focus.focus(window, cx));
    let other = json!({"type": "doc", "content": [paragraph("First"), paragraph("Other")]});
    run_sql(
        &fixture,
        format!(
            "UPDATE session_documents SET body = '{other}' WHERE id = '{}';",
            note.0
        ),
    );
    let waiting = |text: &'static str| {
        let editor = editor.clone();
        move |cx: &mut VisualTestContext| {
            editor.read_with(cx, |editor, _| {
                matches!(&editor.lifecycle,
                    DocumentLifecycle::Loaded(SyncState::ExternalUpdateDeferred(external))
                        if external.snapshot.body.contains(text))
            })
        }
    };
    settle(cx, waiting("Other"));
    move_text_into(&fixture, &note, cx);
    settle(cx, waiting("Budget"));
    assert_eq!(texts(&editor, cx), ["First"]);
}

#[gpui::test]
fn typing_over_a_fully_selected_note_leaves_the_text_moved_after_it(cx: &mut TestAppContext) {
    let (fixture, editor, cx) = followed_note(cx);
    let note = editor.read_with(cx, |editor, _| editor.init.session_id.clone());
    editor.update_in(cx, |editor, window, cx| {
        editor.focus.focus(window, cx);
        let model = editor.model.as_mut().unwrap();
        model.select(super::model::Selection {
            anchor: 0,
            head: model.document.units(),
        });
    });
    move_text_into(&fixture, &note, cx);
    settle(cx, |cx| texts(&editor, cx) == ["First", "Budget"]);
    for _ in 0..2 {
        type_x(&editor, cx);
        assert_eq!(texts(&editor, cx), ["x", "Budget"]);
        editor.update(cx, |editor, cx| editor.undo_for_test(cx));
        assert_eq!(texts(&editor, cx), ["First", "Budget"]);
    }
}

#[gpui::test]
fn undoing_a_replaced_composition_keeps_the_text_moved_after_it_was_erased(
    cx: &mut TestAppContext,
) {
    let (fixture, editor, cx) = followed_note(cx);
    let note = editor.read_with(cx, |editor, _| editor.init.session_id.clone());
    let compose = |text: &str, cx: &mut VisualTestContext| {
        editor.update_in(cx, |editor, window, cx| {
            gpui::EntityInputHandler::replace_and_mark_text_in_range(
                editor, None, text, None, window, cx,
            )
        });
    };
    editor.update_in(cx, |editor, window, cx| {
        editor.focus.focus(window, cx);
        let model = editor.model.as_mut().unwrap();
        model.select(super::model::Selection::caret(1));
    });
    compose("ㅎ", cx);
    compose("", cx);
    settle(cx, |cx| {
        editor.read_with(cx, |editor, _| !editor.is_dirty())
    });
    move_text_into(&fixture, &note, cx);
    settle(cx, |cx| texts(&editor, cx) == ["First", "Budget"]);

    compose("ㅎ", cx);
    editor.update(cx, |editor, cx| editor.undo_for_test(cx));
    assert_eq!(texts(&editor, cx), ["First", "Budget"]);
}

#[gpui::test]
fn a_move_that_matches_a_brief_preview_still_asks(cx: &mut TestAppContext) {
    let (fixture, cx) = fixture(cx, vec![]);
    let editor = fixture.editor.clone();
    let note = editor.read_with(cx, |editor, _| editor.init.session_id.clone());
    let preview = json!({"type": "doc", "content": [paragraph("Budget")]}).to_string();
    editor.update_in(cx, |editor, window, cx| {
        editor.focus.focus(window, cx);
        editor.set_brief_preview(None, &preview, cx).unwrap();
    });
    move_text_into(&fixture, &note, cx);
    settle(cx, |cx| {
        editor.read_with(cx, |editor, _| editor.has_external())
    });
}

#[gpui::test]
fn a_move_that_lands_while_a_link_is_entered_keeps_the_address(cx: &mut TestAppContext) {
    let (fixture, editor, cx) = followed_note(cx);
    cx.update(|window, _| window.activate_window());
    let note = editor.read_with(cx, |editor, _| editor.init.session_id.clone());
    editor.update_in(cx, |editor, window, cx| {
        editor.focus.focus(window, cx);
        let model = editor.model.as_mut().unwrap();
        let start = model.document.edge_caret(false);
        model.select(super::model::Selection {
            anchor: start,
            head: start + 5,
        });
        editor.open_link_editor(window, cx);
    });
    frame(cx);
    let input = editor.read_with(cx, |editor, _| {
        editor.link_input.as_ref().unwrap().input.clone()
    });
    input.update(cx, |input, cx| {
        input.set_text("https://example.com".into(), cx)
    });
    move_text_into(&fixture, &note, cx);
    settle(cx, |cx| {
        editor.read_with(cx, |editor, _| editor.has_external())
            || texts(&editor, cx) == ["First", "Budget"]
    });
    cx.simulate_keystrokes("enter");
    assert!(body(&editor, cx).to_string().contains("example.com"));
}

#[gpui::test]
fn a_right_click_menu_still_cuts_when_text_is_moved_in_while_it_is_open(cx: &mut TestAppContext) {
    use crate::platform::context_menu::NativeMenu;
    for native in [false, true] {
        let (fixture, cx) = fixture(&mut *cx, vec![paragraph("alpha beta")]);
        let editor = fixture.editor.clone();
        block_on(editor.update(cx, |editor, _| editor.flush()))
            .unwrap()
            .unwrap();
        let note = editor.read_with(cx, |editor, _| editor.init.session_id.clone());
        select_text(&editor, "alpha", cx);
        right_click(&editor, "alpha", cx);
        let target = editor.read_with(cx, |editor, _| {
            editor.text_menu.as_ref().unwrap().target.clone()
        });
        let open = native.then(|| {
            editor.update(cx, |editor, _| editor.close_text_menu());
            cx.update(|_, cx| NativeMenu::begin(cx))
        });
        move_text_into(&fixture, &note, cx);
        settle(cx, |cx| {
            editor.read_with(cx, |editor, _| editor.has_external())
                || texts(&editor, cx) == ["alpha beta", "Budget"]
        });
        drop(open);
        editor.update_in(cx, |editor, window, cx| {
            editor.choose_from_text_menu(&target, 0, window, cx)
        });
        cx.run_until_parked();
        assert_eq!(texts(&editor, cx)[0], " beta", "native {native}");
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("alpha".into())
        );
    }
}

#[gpui::test]
fn a_cut_or_paste_over_the_whole_note_finishes_when_text_is_moved_in(cx: &mut TestAppContext) {
    for cut in [true, false] {
        let (fixture, cx) = fixture(&mut *cx, vec![paragraph("First")]);
        let editor = fixture.editor.clone();
        block_on(editor.update(cx, |editor, _| editor.flush()))
            .unwrap()
            .unwrap();
        settle(cx, |cx| {
            editor.read_with(cx, |editor, _| !editor.is_dirty())
        });
        let runtime = &fixture._runtime;
        let note = editor.read_with(cx, |editor, _| editor.init.session_id.clone());
        let open = runtime.open_session(note.clone(), Default::default());
        let before = block_on(open.unwrap().receive()).unwrap().note.unwrap();
        let mut moved = before.clone();
        moved.observed_seq = None;
        moved.updated_at = "2099-01-01T00:00:00.000Z".into();
        moved.body = json!({"type": "doc", "content": [paragraph("First"), paragraph("Budget")]})
            .to_string()
            .into();
        let after = moved.clone();
        let expected = runtime.submit(move |services| async move {
            services.expect_move(
                &note.0,
                (&before.updated_at, &before.body),
                Some((&after.updated_at, &after.body)),
            );
            Ok(())
        });
        block_on(expected.unwrap().receive()).unwrap();
        select_text(&editor, "First", cx);
        frame(cx);
        editor.update(cx, |editor, cx| {
            let model = editor.model.as_mut().unwrap();
            model.select(super::model::Selection {
                anchor: 0,
                head: model.document.units(),
            });
            if cut {
                editor.copy(true, cx);
            } else {
                editor.paste("pasted".into(), None, false, cx);
            }
            editor.remote_revision(moved, cx);
            assert!(editor.has_external(), "cut {cut}");
        });
        cx.run_until_parked();
        assert_eq!(texts(&editor, cx), [if cut { "" } else { "pasted" }]);
    }
}

type WatchResults =
    futures::channel::mpsc::Receiver<Result<desktop_runtime::DocumentWatchEvent, String>>;

fn unreadable_watch(
    fixture: &Fixture,
    editor: &Entity<EditorPane>,
    resume: &Arc<tokio::sync::Notify>,
    cx: &mut VisualTestContext,
) -> WatchResults {
    interrupt_reads(fixture);
    let (sender, results) = futures::channel::mpsc::channel(1);
    cx.background_executor
        .spawn(super::services::watch(
            fixture._runtime.clone(),
            editor.read_with(cx, |editor, _| editor.init.document.id.clone()),
            Default::default(),
            resume.clone(),
            cx.background_executor.clone(),
            sender,
        ))
        .detach();
    finish_reads(fixture, cx);
    results
}

fn finish_reads(fixture: &Fixture, cx: &mut VisualTestContext) {
    cx.run_until_parked();
    run_sql(fixture, "SELECT 1;".into());
    cx.run_until_parked();
}

fn hold_reads(fixture: &Fixture) -> impl FnOnce() + use<> {
    let (release, held) = futures::channel::oneshot::channel::<()>();
    let hold = fixture
        ._runtime
        .submit(move |_| async move {
            let _ = held.await;
            Ok(())
        })
        .unwrap();
    move || {
        release.send(()).unwrap();
        block_on(hold.receive()).unwrap();
    }
}

fn pass_seconds(cx: &mut VisualTestContext, seconds: u64) {
    cx.executor().advance_clock(Duration::from_secs(seconds));
    cx.run_until_parked();
}

#[gpui::test]
fn updates_are_said_to_stop_after_retries_at_one_two_and_four_seconds(cx: &mut TestAppContext) {
    let (fixture, editor, cx) = followed_note(cx);
    let saved_before = Arc::new(tokio::sync::Notify::new());
    saved_before.notify_one();
    let mut results = unreadable_watch(&fixture, &editor, &saved_before, cx);
    saved_before.notify_one();
    for delay in [1, 2, 4] {
        assert!(results.try_recv().is_err());
        pass_seconds(cx, delay);
        finish_reads(&fixture, cx);
    }
    assert!(results.try_recv().unwrap().is_err());

    pass_seconds(cx, 3600);
    finish_reads(&fixture, cx);
    assert!(results.try_recv().is_err());
}

#[gpui::test]
fn a_note_saved_during_the_last_retry_is_read_once_more(cx: &mut TestAppContext) {
    let (fixture, editor, cx) = followed_note(cx);
    let saved = Arc::default();
    let mut results = unreadable_watch(&fixture, &editor, &saved, cx);
    for delay in [1, 2] {
        pass_seconds(cx, delay);
        finish_reads(&fixture, cx);
    }
    let release = hold_reads(&fixture);
    pass_seconds(cx, 4);
    saved.notify_one();
    release();
    finish_reads(&fixture, cx);
    assert!(results.try_recv().unwrap().is_err());
    finish_reads(&fixture, cx);
    assert!(results.try_recv().unwrap().is_err());

    pass_seconds(cx, 3600);
    finish_reads(&fixture, cx);
    assert!(results.try_recv().is_err());
}

#[gpui::test]
fn updates_are_said_to_stop_after_eight_seconds_when_a_retry_hangs(cx: &mut TestAppContext) {
    for hangs_until in [7, 9] {
        let (fixture, editor, cx) = followed_note(cx);
        let mut results = unreadable_watch(&fixture, &editor, &Arc::default(), cx);
        pass_seconds(cx, 1);
        finish_reads(&fixture, cx);
        let mut release = Some(hold_reads(&fixture));
        for second in 2..=9 {
            pass_seconds(cx, 1);
            if second == hangs_until {
                release.take().unwrap()();
                finish_reads(&fixture, cx);
            }
            let said = results.try_recv();
            assert_eq!(said.is_ok(), second == 8, "{hangs_until} {second}");
            assert!(said.is_err() || said.unwrap().is_err());
        }

        run_sql(&fixture, RESTORE_NOTES.into());
        pass_seconds(cx, 4);
        finish_reads(&fixture, cx);
        assert!(results.try_recv().unwrap().is_ok(), "{hangs_until}");
    }
}

#[gpui::test]
fn unsaved_text_stays_the_warning_when_updates_also_stop(cx: &mut TestAppContext) {
    let (fixture, editor, cx) = followed_note(cx);
    interrupt_reads(&fixture);
    type_x(&editor, cx);
    settle(cx, |cx| {
        editor.read_with(cx, |editor, _| {
            matches!(
                editor.lifecycle,
                DocumentLifecycle::Loaded(SyncState::SaveError { .. })
            )
        })
    });
    let unsaved = notice(&editor, cx);
    editor.update_in(cx, |editor, window, cx| {
        editor.handle_watch_result(Err("unreadable".into()), window, cx)
    });
    assert_eq!(notice(&editor, cx), unsaved);
}

#[gpui::test]
fn a_conflict_that_cannot_be_loaded_stays_the_warning_when_updates_stop(cx: &mut TestAppContext) {
    let (_fixture, editor, cx) = followed_note(cx);
    editor.update_in(cx, |editor, window, cx| {
        editor.lifecycle = DocumentLifecycle::Loaded(SyncState::SaveConflict {
            generation: 1,
            remote: ConflictRemote::LoadFailed,
        });
        editor.message = "Draft retained.".into();
        editor.handle_watch_result(Err("unreadable".into()), window, cx);
        assert_eq!(editor.message, "Draft retained.");
    });
}

#[gpui::test]
fn a_conflicting_version_that_cannot_be_read_hides_the_storage_error(cx: &mut TestAppContext) {
    let (fixture, editor, cx) = followed_note(cx);
    editor.read_with(cx, |editor, _| editor.watch_cancel.cancel());
    settle(cx, |cx| {
        editor.read_with(cx, |editor, _| {
            matches!(
                editor.lifecycle,
                DocumentLifecycle::Loaded(SyncState::Clean)
            )
        })
    });
    interrupt_reads(&fixture);
    editor.update(cx, |editor, cx| {
        editor.lifecycle = DocumentLifecycle::Loaded(SyncState::SaveConflict {
            generation: 1,
            remote: ConflictRemote::LoadFailed,
        });
        editor.retry_save(cx);
    });
    settle(cx, |cx| !notice(&editor, cx).is_empty());
    assert_eq!(
        notice(&editor, cx),
        "Draft retained. Cannot load the conflicting revision."
    );
}

#[gpui::test]
fn a_note_too_large_to_follow_says_its_updates_stopped(cx: &mut TestAppContext) {
    let (fixture, cx) = fixture(cx, vec![paragraph("First")]);
    let editor = fixture.editor.clone();
    block_on(editor.update(cx, |editor, _| editor.flush()))
        .unwrap()
        .unwrap();
    run_sql(
        &fixture,
        format!(
            "UPDATE session_documents SET body = printf('%.*c', {}, 'x');",
            desktop_runtime::MAX_DOCUMENT_BYTES
        ),
    );
    settle(cx, |cx| {
        editor.read_with(cx, |editor, _| !editor.message.is_empty())
    });
    assert_eq!(texts(&editor, cx), ["First"]);
}

#[gpui::test]
fn a_view_still_reaches_its_target_after_an_added_title_goes(cx: &mut TestAppContext) {
    let heading = |text: &str| json!({"type": "heading", "attrs": {"level": 1}, "content": [{"type": "text", "text": text}]});
    for (finds, edits) in [(false, false), (false, true), (true, false), (true, true)] {
        let lines = (0..80).map(|line| paragraph(&format!("line {line}.")));
        let (fixture, cx) = fixture(cx, std::iter::once(heading("New")).chain(lines).collect());
        let editor = &fixture.editor;
        block_on(editor.update(cx, |editor, _| editor.flush()))
            .unwrap()
            .unwrap();
        settle(cx, |cx| {
            !editor.read_with(cx, |editor, _| editor.is_dirty())
        });
        editor.update(cx, |editor, cx| {
            editor.set_title("Old");
            editor.model.as_mut().unwrap().document =
                Document::parse_titled(editor.init.document.body.clone(), Some("Old")).unwrap();
            cx.notify();
        });
        frame(cx);
        editor.update(cx, |editor, cx| {
            if edits {
                let end = editor.model.as_ref().unwrap().document.units() - 1;
                editor.replace_text(Some(end..end), "!", cx);
            }
            if finds {
                editor.find("line 60.", FindOptions::default(), cx);
            } else {
                let model = editor.model.as_mut().unwrap();
                let position = model.document.position_at_path(&[62]).unwrap() + 1;
                model.select(super::model::Selection::caret(position));
                editor.reveal_caret();
            }
            assert!(editor.follow_title("New", cx));
        });
        for _ in 0..20 {
            frame(cx);
            cx.run_until_parked();
        }
        editor.read_with(cx, |editor, _| {
            let position = editor
                .model
                .as_ref()
                .unwrap()
                .document
                .position_at_path(&[61])
                .unwrap()
                + 1;
            let bounds = editor
                .layouts
                .values()
                .find_map(|layout| layout.bounds_for(position..position));
            let viewport = editor.viewport.unwrap();
            assert!(
                bounds.is_some_and(|bounds| viewport.contains(&bounds.center())),
                "finds {finds}, edits {edits}: {bounds:?} in {viewport:?}"
            );
        });
    }
}

#[gpui::test]
fn a_title_change_does_not_read_the_stored_summary_again(cx: &mut TestAppContext) {
    let heading = |text: &str| json!({"type": "heading", "attrs": {"level": 1}, "content": [{"type": "text", "text": text}]});
    let (fixture, cx) = fixture(cx, vec![heading("Old"), heading("New"), paragraph("Body")]);
    let editor = &fixture.editor;
    settle(cx, |cx| {
        editor.read_with(cx, |editor, _| editor.is_loaded() && !editor.is_dirty())
    });
    editor.update(cx, |editor, _| {
        editor.set_title("Old");
        editor.init.document.body = "unreadable".into();
        editor.init.document.body_format = "markdown".into();
        assert!(!editor.keep_first_line("Old", "Other"));
        assert!(editor.keep_first_line("Old", "New"));
    });
}

#[gpui::test]
fn the_view_and_an_open_link_stay_after_an_added_title_goes(cx: &mut TestAppContext) {
    let heading = json!({"type": "heading", "attrs": {"level": 1}, "content": [{"type": "text", "text": "New"}]});
    for (edits, finds) in [(false, false), (true, false), (true, true)] {
        let lines = (0..80).map(|line| paragraph(&format!("line {line}.")));
        let (fixture, cx) = fixture(cx, std::iter::once(heading.clone()).chain(lines).collect());
        let editor = &fixture.editor;
        block_on(editor.update(cx, |editor, _| editor.flush()))
            .unwrap()
            .unwrap();
        settle(cx, |cx| {
            !editor.read_with(cx, |editor, _| editor.is_dirty())
        });
        let line = |number: usize, cx: &mut VisualTestContext| {
            editor.read_with(cx, |editor, _| {
                let document = &editor.model.as_ref().unwrap().document;
                document.position_at_path(&[number]).unwrap() + 1
            })
        };
        editor.update(cx, |editor, cx| {
            editor.set_title("Old");
            editor.model.as_mut().unwrap().document =
                Document::parse_titled(editor.init.document.body.clone(), Some("Old")).unwrap();
            cx.notify();
        });
        frame(cx);
        let start = line(2, cx);
        editor.update_in(cx, |editor, window, cx| {
            editor.focus.focus(window, cx);
            let model = editor.model.as_mut().unwrap();
            model.select(super::model::Selection {
                anchor: start,
                head: start + 4,
            });
            if edits {
                editor.replace_text(Some(start + 6..start + 6), "!", cx);
                let model = editor.model.as_mut().unwrap();
                model.select(super::model::Selection {
                    anchor: start,
                    head: start + 4,
                });
            }
        });
        frame(cx);
        editor.update_in(cx, |editor, window, cx| {
            editor.open_link_editor(window, cx);
            editor.list.scroll_to(gpui::ListOffset {
                item_ix: 40,
                offset_in_item: px(3.),
            });
            cx.notify();
        });
        frame(cx);
        editor.update(cx, |editor, cx| {
            if finds {
                editor.find("line 60.", FindOptions::default(), cx);
            }
            assert!(editor.follow_title("New", cx));
        });
        if finds {
            let target = line(61, cx);
            settle(cx, |cx| {
                editor.read_with(cx, |editor, _| {
                    let viewport = editor.viewport.unwrap();
                    editor
                        .layouts
                        .values()
                        .find_map(|layout| layout.bounds_for(target..target))
                        .is_some_and(|bounds| viewport.contains(&bounds.center()))
                })
            });
        } else {
            for _ in 0..3 {
                frame(cx);
                cx.run_until_parked();
            }
            let top = editor.read_with(cx, |editor, _| editor.list.logical_scroll_top());
            assert_eq!((top.item_ix, top.offset_in_item), (39, px(3.)));
            editor.update_in(cx, |editor, window, cx| {
                let input = editor.link_input.as_ref().unwrap().input.clone();
                input.update(cx, |input, cx| {
                    input.set_text("https://example.com".into(), cx)
                });
                editor.commit_link(window, cx);
            });
            assert!(
                body(editor, cx)["content"][1]
                    .to_string()
                    .contains("https://example.com")
            );
        }
    }
}

#[gpui::test]
fn a_drag_and_an_image_resize_continue_after_an_added_title_goes(cx: &mut TestAppContext) {
    let heading = |text: &str| json!({"type": "heading", "attrs": {"level": 1}, "content": [{"type": "text", "text": text}]});
    let image = json!({"type": "image", "attrs": {"src": "https://example.com/a.png"}});
    let text = paragraph("alpha beta gamma");
    for clicks in [2, 3] {
        let (fixture, cx) = fixture(
            cx,
            vec![
                heading("New"),
                text.clone(),
                image.clone(),
                paragraph("End"),
            ],
        );
        let editor = &fixture.editor;
        let node = |index: usize, cx: &mut VisualTestContext| {
            editor.read_with(cx, |editor, _| {
                let document = &editor.model.as_ref().unwrap().document;
                (
                    document.position_at_path(&[index]).unwrap(),
                    document.root.children.get(index).unwrap().id,
                )
            })
        };
        block_on(editor.update(cx, |editor, _| editor.flush()))
            .unwrap()
            .unwrap();
        settle(cx, |cx| {
            !editor.read_with(cx, |editor, _| editor.is_dirty())
        });
        editor.update(cx, |editor, _| {
            editor.set_title("Old");
            editor.model.as_mut().unwrap().document =
                Document::parse_titled(editor.init.document.body.clone(), Some("Old")).unwrap();
        });
        let (_, line) = node(2, cx);
        let word = |bytes: std::ops::Range<usize>, cx: &mut VisualTestContext| {
            settle(cx, |cx| {
                editor.read_with(cx, |editor, _| editor.layouts.contains_key(&line))
            });
            editor.read_with(cx, |editor, _| {
                editor.layouts[&line].byte_rects(bytes)[0].center()
            })
        };
        let from = word(6..10, cx);
        cx.simulate_event(gpui::MouseDownEvent {
            position: from,
            modifiers: Modifiers::none(),
            button: MouseButton::Left,
            click_count: clicks,
            first_mouse: false,
        });
        let (start, id) = node(3, cx);
        editor.update(cx, |editor, cx| {
            editor.image_container_widths.insert(id, px(800.));
            editor.resize = Some(super::pane::ImageResize {
                id,
                start,
                left: false,
                origin: px(0.),
                initial: px(400.),
                max: px(800.),
                width: px(400.),
            });
            assert!(editor.follow_title("New", cx));
            editor.resize_move(px(100.), cx);
            editor.resize_commit(cx);
        });
        assert_eq!(body(editor, cx)["content"][2]["attrs"]["editorWidth"], 63.);
        frame(cx);
        let to = word(11..16, cx);
        cx.simulate_mouse_move(to, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_up(to, MouseButton::Left, Modifiers::none());
        let (start, _) = node(1, cx);
        let selected = editor.read_with(cx, |editor, _| {
            editor.model.as_ref().unwrap().selection.range()
        });
        let begin = if clicks == 2 { 7 } else { 1 };
        assert_eq!(selected, start + begin..start + 17);
    }
}

#[gpui::test]
fn a_merge_is_not_applied_after_an_added_title_goes(cx: &mut TestAppContext) {
    let heading = json!({"type": "heading", "attrs": {"level": 1}, "content": [{"type": "text", "text": "New"}]});
    let (fixture, cx) = fixture(cx, vec![heading.clone(), paragraph("Body")]);
    let editor = &fixture.editor;
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    editor.update_in(cx, |editor, window, cx| editor.focus.focus(window, cx));
    frame(cx);
    block_on(editor.update(cx, |editor, _| editor.flush()))
        .unwrap()
        .unwrap();
    settle(cx, |cx| {
        !editor.read_with(cx, |editor, _| editor.is_dirty())
    });
    editor.update_in(cx, |editor, window, cx| {
        let mut remote = editor.init.document.clone();
        editor.set_title("Old");
        let model = editor.model.as_mut().unwrap();
        model.document = Document::parse_titled(remote.body.clone(), Some("Old")).unwrap();
        remote.body = json!({"type": "doc", "content": [heading, paragraph("Body elsewhere")]})
            .to_string()
            .into();
        remote.updated_at = "2099-01-01T00:00:00.000Z".into();
        remote.observed_seq = None;
        editor.apply_external_revision(remote, window, cx);
    });
    settle(cx, |cx| {
        editor.read_with(cx, |editor, _| editor.shows_merge_external())
    });
    assert_eq!(texts(editor, cx), ["Old", "New", "Body"]);
    editor.update(cx, |editor, cx| {
        editor.merge_external(cx);
        assert!(editor.follow_title("New", cx));
    });
    settle(cx, |cx| {
        editor.read_with(cx, |editor, _| {
            editor.message.contains("changed during merge")
        })
    });
    assert_eq!(texts(editor, cx), ["New", "Body"]);
}

#[gpui::test]
fn an_open_menu_still_replaces_its_own_text_after_an_added_title_goes(cx: &mut TestAppContext) {
    use super::menu::{MentionCandidate, MentionTarget};

    let heading = |text: &str| json!({"type": "heading", "attrs": {"level": 1}, "content": [{"type": "text", "text": text}]});
    let (fixture, cx) = fixture(cx, vec![heading("Old"), heading("New"), paragraph("Ask ")]);
    let editor = &fixture.editor;
    editor.update(cx, |editor, cx| {
        editor.set_title("Old");
        let document = &mut editor.model.as_mut().unwrap().document;
        document.added_title = document.root.children.get(0).cloned();
        editor.init.document.body =
            json!({"type": "doc", "content": [heading("New"), paragraph("Ask ")]})
                .to_string()
                .into();
        editor.use_external_mention_provider(true);
        let end = editor.model.as_ref().unwrap().document.units() - 1;
        editor.replace_text(Some(end..end), "/heading", cx);
        assert!(editor.follow_title("New", cx));
        editor.slash_commit(cx);
    });
    assert_eq!(texts(editor, cx), ["New", "Ask "]);

    editor.update(cx, |editor, cx| {
        let model = editor.model.as_mut().unwrap();
        model.replace_all(
            Document::parse(
                json!({"type": "doc", "content": [heading("New"), heading("Next"), paragraph("Ask ")]})
                    .to_string()
                    .into(),
            )
            .unwrap(),
        )
        .unwrap();
        model.document.added_title = model.document.root.children.get(0).cloned();
        let end = model.document.units() - 1;
        editor.init.document.body =
            json!({"type": "doc", "content": [heading("Next"), paragraph("Ask ")]})
                .to_string()
                .into();
        editor.replace_text(Some(end..end), "@gre", cx);
        editor.mention.as_mut().unwrap().results.candidates = vec![MentionCandidate {
            label: "Gregory".into(),
            target: MentionTarget::Human("gregory".into()),
        }];
        assert!(editor.follow_title("Next", cx));
        editor.commit_mention(cx);
    });
    let blocks = body(editor, cx)["content"].clone();
    assert_eq!(blocks[0], heading("Next"));
    assert_eq!(blocks[1]["content"][0]["text"], "Ask ");
    assert_eq!(blocks[1]["content"][1]["type"], "mention-@");
}

#[gpui::test]
fn comments_stay_in_place_when_a_block_changes_after_an_added_title_goes(cx: &mut TestAppContext) {
    use super::comment_anchors::ResolvedCommentAnchor;

    let heading = |text: &str| json!({"type": "heading", "attrs": {"level": 1}, "content": [{"type": "text", "text": text}]});
    let (fixture, cx) = fixture(cx, vec![heading("Old"), heading("New"), paragraph("Body")]);
    let anchor = |from, to| ResolvedCommentAnchor {
        comment_id: "comment".into(),
        from,
        to,
    };
    fixture.editor.update(cx, |editor, cx| {
        editor.set_title("Old");
        editor.init.document.body =
            json!({"type": "doc", "content": [heading("New"), paragraph("Body")]})
                .to_string()
                .into();
        let document = &mut editor.model.as_mut().unwrap().document;
        document.added_title = document.root.children.get(0).cloned();
        editor.set_comment_anchors(vec![anchor(11, 15)], cx);
        editor.replace_text(Some(15..15), "!", cx);
        assert!(editor.follow_title("New", cx));
        assert_eq!(editor.comment_anchors(), [anchor(6, 10)]);
        let model = editor.model.as_mut().unwrap();
        model.select(super::model::Selection::caret(6));
        let before = model.revision;
        let result = model.set_block("heading", Some(2));
        editor.edited(before, result, cx);
        assert_eq!(editor.comment_anchors(), [anchor(6, 10)]);
    });
}

#[gpui::test]
fn text_that_never_loads_keeps_its_stored_values_out_of_the_log(cx: &mut TestAppContext) {
    let (fixture, cx) = fixture(cx, vec![]);
    let log = fixture.directory.path().join("app.log");
    let _subscriber = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(Arc::new(std::fs::File::create(&log).unwrap()))
            .finish(),
    );
    let mut document = fixture
        .editor
        .read_with(cx, |editor, _| editor.init.document.clone());
    document.body_format = "synthetic stored value".into();
    let context = LaneContext {
        runtime: fixture._runtime.clone(),
    };
    let editor = cx.update(|window, cx| {
        let init = EditorInit {
            session_id: document.session_id.clone(),
            document,
            return_focus: cx.focus_handle(),
        };
        cx.new(|cx| EditorPane::new(context, init, window, cx))
    });
    settle(cx, |cx| {
        editor.read_with(cx, |editor, _| editor.load_failed())
    });
    let log = std::fs::read_to_string(log).unwrap();
    assert!(log.contains("note text could not be loaded"), "{log}");
    assert!(!log.contains("synthetic stored value"), "{log}");
}

#[gpui::test]
fn a_move_refuses_a_note_whose_text_is_not_saved_yet(cx: &mut TestAppContext) {
    use crate::meeting::{
        ai::{MeetingTool, ToolContext},
        tools::Approvals,
    };
    use gpui::EntityInputHandler;
    let (fixture, cx) = fixture(cx, vec![paragraph("Agenda")]);
    let editor = fixture.editor.clone();
    let runtime = fixture._runtime.clone();
    let target = editor.read_with(cx, |e, _| e.init.session_id.0.to_string());
    let sql = |sql: &'static str| {
        block_on(
            runtime
                .submit(move |services| async move {
                    services
                        .executor
                        .execute(sql.into(), vec![])
                        .await
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))
                })
                .unwrap()
                .receive(),
        )
        .unwrap()
    };
    let stored = || {
        sql(
            "SELECT id, session_id, body, updated_at FROM session_documents
            UNION ALL SELECT id, session_id, '', updated_at FROM transcripts ORDER BY id",
        )
    };
    let approve_move = |cx: &mut VisualTestContext| {
        let approvals = Approvals::default();
        let execute = crate::meeting::tools::executor(runtime.clone(), approvals.clone(), None);
        let call = execute(
            MeetingTool::MoveMeetingContents {
                source_meeting_id: Some("from".into()),
                target_meeting_id: target.clone(),
            },
            ToolContext {
                call_id: "move".into(),
                review: Some(Arc::new(|_| true)),
                ..Default::default()
            },
            desktop_runtime::CancellationToken::new(),
        );
        let moved = runtime.service(move |_| call).unwrap();
        wait_until(cx.executor(), "the move wait for review", || {
            approvals.is_pending("move")
        });
        approvals.resolve("move", true);
        block_on(moved.receive()).unwrap()["status"].clone()
    };
    sql("INSERT INTO sessions (id, title) VALUES ('from', 'From')");
    sql(
        r#"INSERT INTO session_documents (id, session_id, kind, body) VALUES ('from', 'from', 'note',
        '{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Budget"}]}]}')"#,
    );
    sql("INSERT INTO transcripts (id, session_id) VALUES ('transcript', 'from')");
    settle(cx, |cx| editor.read_with(cx, |e, _| !e.is_dirty()));
    sql(
        "CREATE TRIGGER refuse BEFORE UPDATE ON session_documents WHEN instr(NEW.body, '漢')
        BEGIN SELECT RAISE(ABORT, 'synthetic'); END",
    );
    let before = stored();

    editor.update_in(cx, |e, window, cx| {
        EntityInputHandler::replace_and_mark_text_in_range(e, None, "漢", None, window, cx);
    });
    assert_eq!(approve_move(cx), "error", "composing");
    assert_eq!(stored(), before);

    editor.update_in(cx, |e, window, cx| {
        EntityInputHandler::unmark_text(e, window, cx);
    });
    settle(cx, |cx| editor.read_with(cx, |e, _| e.has_failed_save()));
    assert_eq!(approve_move(cx), "error", "failed save");
    assert_eq!(stored(), before);

    sql("DROP TRIGGER refuse");
    editor.update(cx, |e, cx| e.retry_save(cx));
    settle(cx, |cx| editor.read_with(cx, |e, _| !e.is_dirty()));
    assert_eq!(approve_move(cx), "moved", "saved");
}

#[gpui::test]
fn slash_lists_convert_the_current_row_instead_of_failing_or_nesting(cx: &mut TestAppContext) {
    let heading =
        json!({"type":"heading","attrs":{"level":2},"content":[{"type":"text","text":"Plan "}]});
    let list = |kind: &str, content: Vec<Value>| json!({"type":kind,"content":[{"type":"listItem","content":content}]});
    let nested = list("bulletList", vec![paragraph("nested")]);
    let (fixture, cx) = fixture(
        cx,
        vec![
            paragraph("above"),
            heading,
            list("bulletList", vec![paragraph("Row "), nested.clone()]),
        ],
    );
    let editor = fixture.editor.clone();
    let slash = |text: &str, path: &[usize], cx: &mut VisualTestContext| {
        editor.update(cx, |editor, cx| {
            let model = editor.model.as_mut().unwrap();
            let end = model.document.position_at_path(path).unwrap()
                + 1
                + model.document.node(path).unwrap().children.units();
            model.select(super::model::Selection::caret(end));
            editor.replace_text(None, text, cx);
            editor.slash_commit(cx);
        });
        body(&editor, cx)["content"].clone()
    };
    let converted = list("bulletList", vec![paragraph("Plan ")]);
    assert_eq!(
        slash("/bullet", &[1], cx),
        json!([
            paragraph("above"),
            converted,
            list("bulletList", vec![paragraph("Row "), nested.clone()])
        ])
    );
    let after = json!([
        paragraph("above"),
        converted,
        list("orderedList", vec![paragraph("Row "), nested])
    ]);
    assert_eq!(slash("/numbered", &[2, 0, 0], cx), after);
    assert_eq!(slash("/numbered", &[2, 0, 0], cx), after);
    block_on(editor.update(cx, |editor, _| editor.flush()))
        .unwrap()
        .unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn note_menu_labels_are_not_cut_off_above_or_below() {
    use super::menu::{MentionCandidate, MentionTarget};
    use desktop_runtime::RuntimeState;

    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("library.sqlite"),
    })
    .unwrap();
    block_on(ready.receive()).unwrap();
    let note = block_on(runtime.create_note("Menus".into()).unwrap().receive()).unwrap();
    let mut glyphs = crate::test_support::glyphs::GlyphWindow::new();
    let (window, editor) = glyphs.open(|window, cx| {
        let context = LaneContext {
            runtime: runtime.clone(),
        };
        let init = EditorInit {
            session_id: note.summary.id,
            document: note.note.unwrap(),
            return_focus: cx.focus_handle(),
        };
        cx.new(|cx| EditorPane::new(context, init, window, cx))
    });
    let executor = glyphs.cx.background_executor().clone();
    wait_until(executor, "the editor load", || {
        glyphs.draw(window);
        glyphs.cx.update(|cx| editor.read(cx).model.is_some())
    });
    glyphs
        .cx
        .update(|cx| editor.update(cx, |editor, cx| editor.replace_text(None, "Agenda ", cx)));
    let closed = glyphs.draw(window).len();
    let mut cut_off = |open: &dyn Fn(&mut EditorPane, &mut Context<EditorPane>)| {
        glyphs
            .cx
            .update(|cx| editor.update(cx, |editor, cx| open(editor, cx)));
        let drawn = glyphs.draw(window);
        assert!(drawn.len() > closed + 20, "the menu was not drawn");
        drawn.iter().filter(|glyph| glyph.is_cut_off()).count()
    };
    let commands = cut_off(&|editor, cx| {
        editor.replace_text(None, "/heading", cx);
        assert_eq!(editor.slash.as_ref().unwrap().items("en").len(), 3);
    });
    let mentions = cut_off(&|editor, cx| {
        editor.use_external_mention_provider(true);
        let start = editor.slash.as_ref().unwrap().start;
        let end = editor.model.as_ref().unwrap().selection.head;
        editor.replace_text(Some(start..end), "@", cx);
        assert!(editor.slash.is_none());
        editor.mention.as_mut().unwrap().results.candidates = ["Gregory Quigley", "སྤྱི་ཚོགས་ཀྱི་གྲོས་ཚོགས"]
            .map(|label| MentionCandidate {
                label: label.into(),
                target: MentionTarget::Human(label.into()),
            })
            .into();
        cx.notify();
    });
    assert_eq!((commands, mentions), (0, 0), "cut off (commands, mentions)");
    let state = runtime.state();
    drop((editor, runtime));
    glyphs
        .cx
        .update_window(window, |_, window, _| window.remove_window())
        .unwrap();
    let executor = glyphs.cx.background_executor().clone();
    wait_until(executor, "the runtime close", || {
        matches!(*state.borrow(), RuntimeState::Closed(_))
    });
}

fn grip(
    editor: &Entity<EditorPane>,
    text: &str,
    cx: &mut VisualTestContext,
) -> gpui::Point<gpui::Pixels> {
    editor.read_with(cx, |editor, _| {
        let row = editor
            .layouts
            .values()
            .find(|layout| layout.row.text.as_ref() == text)
            .expect("visible row");
        let bounds = row.layout.bounds();
        point(
            bounds.left() - px(11.),
            bounds.top() + row.layout.line_height() / 2.,
        )
    })
}

fn drag_grip(
    editor: &Entity<EditorPane>,
    text: &str,
    to: gpui::Point<gpui::Pixels>,
    cx: &mut VisualTestContext,
) {
    let from = grip(editor, text, cx);
    cx.simulate_mouse_move(from, None, Modifiers::none());
    frame(cx);
    cx.simulate_mouse_down(from, MouseButton::Left, Modifiers::none());
    frame(cx);
    for position in [from + point(px(4.), px(0.)), to] {
        cx.simulate_mouse_move(position, MouseButton::Left, Modifiers::none());
        frame(cx);
    }
}

#[gpui::test]
fn a_dragged_text_block_lands_where_the_line_is_shown_without_splitting_a_list(
    cx: &mut TestAppContext,
) {
    let item = |text| json!({"type": "listItem", "content": [paragraph(text)]});
    let list = json!({"type": "bulletList", "content": [item("a"), item("b"), item("c")]});
    let content = vec![
        paragraph("One"),
        paragraph("Two"),
        list.clone(),
        paragraph("Three"),
    ];
    let (fixture, cx) = fixture(cx, content.clone());
    let editor = fixture.editor.clone();
    let original = body(&editor, cx);
    editor.update(cx, |editor, _| {
        let model = editor.model.as_mut().unwrap();
        model.select(super::model::Selection::caret(3));
    });

    let over = grip(&editor, "b", cx) + point(px(40.), px(6.));
    drag_grip(&editor, "One", over, cx);
    let (_, line) = editor
        .read_with(cx, |editor, _| editor.block_drop())
        .expect("insertion line");
    assert!(line > grip(&editor, "c", cx).y);
    assert!(line < grip(&editor, "Three", cx).y);
    cx.simulate_mouse_up(over, MouseButton::Left, Modifiers::none());
    frame(cx);
    assert_eq!(
        body(&editor, cx)["content"],
        json!([content[1], list, content[0], content[3]])
    );
    editor.read_with(cx, |editor, _| {
        let model = editor.model.as_ref().unwrap();
        let caret = model.document.resolve(model.selection.head).unwrap();
        assert_eq!(
            (inline_text(&caret.node.children).as_str(), caret.offset),
            ("One", 2)
        );
    });

    cx.simulate_keystrokes("secondary-z");
    assert_eq!(body(&editor, cx), original);

    let beside = grip(&editor, "Two", cx) + point(px(40.), px(2.));
    drag_grip(&editor, "Two", beside, cx);
    assert!(editor.read_with(cx, |editor, _| editor.block_drop().is_none()));
    cx.simulate_mouse_up(beside, MouseButton::Left, Modifiers::none());
    assert_eq!(body(&editor, cx), original);
}

#[gpui::test]
fn a_block_drag_moves_nothing_once_cancelled_locked_or_out_of_date(cx: &mut TestAppContext) {
    let (fixture, cx) = fixture(
        cx,
        vec![paragraph("One"), paragraph("Two"), paragraph("Three")],
    );
    let editor = fixture.editor.clone();
    for interruption in ["escape", "lock", "edit"] {
        let end = grip(&editor, "Three", cx) + point(px(40.), px(20.));
        drag_grip(&editor, "One", end, cx);
        assert!(editor.read_with(cx, |editor, _| editor.block_drop().is_some()));
        match interruption {
            "escape" => cx.simulate_keystrokes("escape"),
            "lock" => editor.update(cx, |editor, cx| {
                editor.lock_read_only(super::EditorReadOnlyReason::WritersPaused, cx)
            }),
            _ => type_x(&editor, cx),
        }
        let expected = body(&editor, cx);
        assert!(editor.read_with(cx, |editor, _| editor.block_drop().is_none()));
        cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::none());
        frame(cx);
        assert_eq!(body(&editor, cx), expected, "{interruption}");
        editor.update(cx, |editor, cx| {
            editor.unlock_read_only(super::EditorReadOnlyReason::WritersPaused, cx)
        });
        frame(cx);
    }
}

#[gpui::test]
fn pressing_a_grip_leaves_unfinished_text_in_its_line(cx: &mut TestAppContext) {
    let (fixture, cx) = fixture(
        cx,
        vec![paragraph("One"), paragraph("Two"), paragraph("Three")],
    );
    let editor = fixture.editor.clone();
    let compose = |cx: &mut VisualTestContext| {
        editor.update_in(cx, |editor, window, cx| {
            let model = editor.model.as_mut().unwrap();
            model.select(super::model::Selection::caret(9));
            gpui::EntityInputHandler::replace_and_mark_text_in_range(
                editor, None, "한", None, window, cx,
            );
        });
        frame(cx);
    };
    for (text, finished, expected) in [
        ("One", false, ["One", "Twox", "Three"]),
        ("Two한", false, ["One", "Twox", "Three"]),
        ("One", true, ["Two한x", "Three", "One"]),
        ("Two한", true, ["One", "Three", "Two한x"]),
    ] {
        compose(cx);
        let from = grip(&editor, text, cx);
        let to = grip(&editor, "Three", cx) + point(px(40.), px(20.));
        cx.simulate_mouse_move(from, None, Modifiers::none());
        frame(cx);
        if finished {
            editor.update_in(cx, |editor, window, cx| {
                gpui::EntityInputHandler::unmark_text(editor, window, cx)
            });
        }
        cx.simulate_mouse_down(from, MouseButton::Left, Modifiers::none());
        frame(cx);
        for position in [from + point(px(4.), px(0.)), to] {
            cx.simulate_mouse_move(position, MouseButton::Left, Modifiers::none());
            frame(cx);
        }
        cx.simulate_mouse_up(to, MouseButton::Left, Modifiers::none());
        type_x(&editor, cx);
        assert_eq!(texts(&editor, cx), expected, "{text} {finished}");
        for _ in 0..3 {
            if texts(&editor, cx) != ["One", "Two", "Three"] {
                cx.simulate_keystrokes("secondary-z");
            }
        }
        assert_eq!(texts(&editor, cx), ["One", "Two", "Three"]);
        frame(cx);
    }
}

#[gpui::test]
fn a_heading_moves_when_dragged_beside_its_text(cx: &mut TestAppContext) {
    let heading = |level: u8| {
        json!({
            "type": "heading",
            "attrs": {"level": level},
            "content": [{"type": "text", "text": format!("Heading {level}")}],
        })
    };
    let (fixture, cx) = fixture(
        cx,
        vec![paragraph("One"), heading(1), heading(2), heading(3)],
    );
    let editor = fixture.editor.clone();
    let start = ["One", "Heading 1", "Heading 2", "Heading 3"];
    for text in &start[1..] {
        let to = grip(&editor, "One", cx) + point(px(40.), px(-10.));
        drag_grip(&editor, text, to, cx);
        cx.simulate_mouse_up(to, MouseButton::Left, Modifiers::none());
        assert_eq!(texts(&editor, cx)[..2], [*text, "One"]);
        cx.simulate_keystrokes("secondary-z");
        assert_eq!(texts(&editor, cx), start);
        frame(cx);
    }
}

#[gpui::test]
fn a_selected_image_can_be_deleted_after_its_move_is_undone(cx: &mut TestAppContext) {
    let image = json!({"type": "image", "attrs": {"src": "https://example.com/a.png"}});
    let (fixture, cx) = fixture(cx, vec![image, paragraph("One"), paragraph("Two")]);
    let editor = fixture.editor.clone();
    editor.update_in(cx, |editor, window, cx| {
        let blocks = &editor.model.as_ref().unwrap().document.root.children;
        let (id, end) = (blocks.get(0).unwrap().id, blocks.units());
        editor.selected_image = Some((0, id));
        editor.reorder(Some(id), |model| model.move_block(0, id, end), cx);
        assert!(editor.undo_for_test(cx));
        editor.focus.focus(window, cx);
    });
    frame(cx);
    cx.simulate_keystrokes("delete");
    assert_eq!(texts(&editor, cx), ["One", "Two"]);
}

#[gpui::test]
fn a_summary_title_stays_first_when_blocks_move(cx: &mut TestAppContext) {
    let title = json!({
        "type": "heading",
        "attrs": {"level": 1},
        "content": [{"type": "text", "text": "Title"}],
    });
    let (fixture, cx) = fixture(cx, vec![title.clone(), paragraph("One"), paragraph("Two")]);
    let editor = fixture.editor.clone();
    editor.update(cx, |editor, cx| {
        editor.title = Some("Title".into());
        cx.notify();
    });
    frame(cx);
    let top = grip(&editor, "Title", cx) + point(px(40.), px(-8.));

    drag_grip(&editor, "Title", grip(&editor, "Two", cx), cx);
    assert!(!cx.update(|_, cx| cx.has_active_drag()));
    cx.simulate_mouse_up(top, MouseButton::Left, Modifiers::none());
    frame(cx);

    drag_grip(&editor, "Two", top, cx);
    cx.simulate_mouse_up(top, MouseButton::Left, Modifiers::none());
    frame(cx);
    assert_eq!(texts(&editor, cx), ["Title", "Two", "One"]);
    cx.simulate_keystrokes("alt-up");
    assert_eq!(texts(&editor, cx), ["Title", "Two", "One"]);
    cx.simulate_keystrokes("alt-down");
    assert_eq!(texts(&editor, cx), ["Title", "One", "Two"]);
}

#[gpui::test]
fn a_comment_stays_on_its_block_through_a_move_undo_and_redo(cx: &mut TestAppContext) {
    let (fixture, cx) = fixture(cx, ["ab", "cd", "ab", "cd"].map(paragraph).to_vec());
    let editor = fixture.editor.clone();
    let still = ("still", 1, 3);
    let across = ("across", 1, 7);
    editor.update(cx, |editor, cx| {
        let anchors = [still, across, ("moved", 5, 7)].map(|(id, from, to)| {
            super::comment_anchors::ResolvedCommentAnchor {
                comment_id: id.into(),
                from,
                to,
                added: None,
            }
        });
        editor.set_comments(anchors.iter().map(|anchor| anchor.comment_id.clone()));
        editor.set_comment_anchors(anchors.into(), cx);
        let model = editor.model.as_mut().unwrap();
        model.select(super::model::Selection::caret(5));
    });
    frame(cx);
    let start = (
        ["ab", "cd", "ab", "cd"],
        vec![still, across, ("moved", 5, 7)],
    );
    let moved = (["ab", "ab", "cd", "cd"], vec![still, ("moved", 9, 11)]);
    for (keys, (order, expected)) in [
        ("alt-down", &moved),
        ("secondary-z", &start),
        ("secondary-shift-z", &moved),
    ] {
        cx.simulate_keystrokes(keys);
        assert_eq!(texts(&editor, cx), order);
        editor.read_with(cx, |editor, _| {
            let shown: Vec<_> = editor
                .comment_anchors()
                .iter()
                .map(|anchor| (anchor.comment_id.as_ref(), anchor.from, anchor.to))
                .collect();
            assert_eq!(&shown, expected, "{keys}");
        });
    }
}

#[gpui::test]
fn a_comment_that_cannot_follow_its_text_is_hidden_instead_of_marking_other_text(
    cx: &mut TestAppContext,
) {
    let (fixture, cx) = fixture(cx, vec![paragraph("Alpha beta"), paragraph("Bravo")]);
    let editor = fixture.editor.clone();
    let comment_on = |from, to, cx: &mut VisualTestContext| {
        editor.update(cx, |editor, cx| {
            let anchor = super::comment_anchors::ResolvedCommentAnchor {
                comment_id: "comment".into(),
                from,
                to,
                added: None,
            };
            editor.set_comment_anchors(vec![anchor], cx);
            let model = editor.model.as_mut().unwrap();
            model.select(super::model::Selection::caret(1));
        });
        frame(cx);
    };

    comment_on(7, 15, cx);
    cx.simulate_keystrokes("alt-down");
    assert_eq!(texts(&editor, cx), ["Bravo", "Alpha beta"]);
    assert!(editor.read_with(cx, |editor, _| editor.comment_anchors().is_empty()));
}

#[gpui::test]
fn a_comment_across_blocks_never_marks_a_block_moved_into_it(cx: &mut TestAppContext) {
    let content = ["Alpha beta", "Bravo", "Charlie", "Delta"].map(paragraph);
    let (fixture, cx) = fixture(cx, content.to_vec());
    let editor = fixture.editor.clone();
    let mut highlights_after = |from: usize, to: usize| {
        editor.update(cx, |editor, cx| {
            let anchor = super::comment_anchors::ResolvedCommentAnchor {
                comment_id: "comment".into(),
                from: 7,
                to: 18,
                added: None,
            };
            editor.set_comment_anchors(vec![anchor], cx);
            let blocks = &editor.model.as_ref().unwrap().document.root.children;
            let (start, id, target) = (
                blocks.prefix(from),
                blocks.get(from).unwrap().id,
                blocks.prefix(to),
            );
            editor.reorder(Some(id), |model| model.move_block(start, id, target), cx);
            let kept = editor.comment_anchors().len();
            assert!(editor.undo_for_test(cx));
            kept
        })
    };
    assert_eq!(highlights_after(2, 1), 0);
    assert_eq!(highlights_after(3, 2), 1);
    assert_eq!(highlights_after(3, 0), 1);
}

#[gpui::test]
fn moving_a_visible_block_by_keyboard_keeps_the_scroll_position(cx: &mut TestAppContext) {
    let blocks = (0..80).map(|n| paragraph(&format!("Block {n}"))).collect();
    let (fixture, cx) = fixture(cx, blocks);
    let editor = fixture.editor.clone();
    editor.update(cx, |editor, cx| {
        let start = editor
            .model
            .as_ref()
            .unwrap()
            .document
            .root
            .children
            .prefix(3);
        editor
            .model
            .as_mut()
            .unwrap()
            .select(super::model::Selection::caret(start + 1));
        editor.list.scroll_to(gpui::ListOffset::default());
        cx.notify();
    });
    frame(cx);
    cx.simulate_keystrokes("alt-down");
    frame(cx);
    assert_eq!(texts(&editor, cx)[4], "Block 3");
    let top = editor.read_with(cx, |editor, _| editor.list.logical_scroll_top());
    assert_eq!((top.item_ix, top.offset_in_item), (0, px(0.)));
}

#[gpui::test]
fn dragging_a_block_to_the_edge_scrolls_to_a_further_drop(cx: &mut TestAppContext) {
    let blocks = (0..80).map(|n| paragraph(&format!("Block {n}"))).collect();
    let (fixture, cx) = fixture(cx, blocks);
    let editor = fixture.editor.clone();
    editor.update(cx, |editor, cx| {
        editor
            .model
            .as_mut()
            .unwrap()
            .select(super::model::Selection::caret(1));
        editor.list.scroll_to(gpui::ListOffset::default());
        cx.notify();
    });
    frame(cx);
    let viewport = editor.read_with(cx, |editor, _| editor.viewport.unwrap());
    let edge = point(viewport.center().x, viewport.bottom() - px(4.));
    drag_grip(&editor, "Block 1", edge, cx);
    settle(cx, |cx| {
        cx.executor().advance_clock(Duration::from_millis(30));
        editor.read_with(cx, |editor, _| {
            editor.list.logical_scroll_top().item_ix > 20
        })
    });
    frame(cx);
    let (_, line) = editor
        .read_with(cx, |editor, _| editor.block_drop())
        .expect("insertion line");
    assert!(viewport.contains(&point(edge.x, line)));
    cx.simulate_mouse_up(edge, MouseButton::Left, Modifiers::none());
    frame(cx);
    let at = texts(&editor, cx)
        .iter()
        .position(|text| text == "Block 1")
        .unwrap();
    assert!(at > 20);
    let landed = grip(&editor, "Block 1", cx);
    assert!((landed.y - line).abs() < px(30.));
}

#[gpui::test]
fn a_refusal_outlives_an_earlier_save_and_a_language_change(cx: &mut TestAppContext) {
    let nested = (0..62).fold(
        json!({"type": "paragraph"}),
        |block, _| json!({"type": "blockquote", "content": [block]}),
    );
    let (fixture, cx) = fixture(cx, vec![nested]);
    fixture.editor.update_in(cx, |editor, window, cx| {
        editor
            .model
            .as_mut()
            .unwrap()
            .move_document_boundary(true, false);
        assert!(!editor.replace_text(None, "a", cx));
        let refusal = editor.message.clone();
        assert!(!refusal.is_empty());
        gpui::EntityInputHandler::replace_and_mark_text_in_range(
            editor, None, "", None, window, cx,
        );
        assert_eq!(editor.message, refusal);
        cx.set_global(crate::i18n::LocaleState::new("ko"));
        editor.handle_save_event(
            super::persistence::SaveEvent::Saved {
                revision: editor.model.as_ref().unwrap().revision,
                snapshot: editor.init.document.clone(),
            },
            cx,
        );
        assert_eq!(editor.message, refusal);
    });
}

#[gpui::test]
fn a_locked_note_offers_no_slash_commands(cx: &mut TestAppContext) {
    let (fixture, cx) = fixture(cx, vec![paragraph("Plan /list")]);
    let editor = fixture.editor.clone();
    let mut open = |locked| {
        editor.update(cx, |editor, cx| {
            editor.set_read_only_reason(EditorReadOnlyReason::WritersPaused, locked, cx)
        });
        caret_to_start(&editor, cx);
        cx.simulate_keystrokes("end");
        editor.read_with(cx, |editor, _| editor.slash.is_some())
    };
    assert_eq!((open(false), open(true)), (true, false));
}

#[gpui::test]
fn a_refused_slash_command_still_saves_the_composed_text(cx: &mut TestAppContext) {
    use gpui::EntityInputHandler;

    let list = |text| {
        json!({"type": "bulletList", "content": [
            {"type": "listItem", "content": [paragraph(text)]}
        ]})
    };
    let (fixture, cx) = fixture(cx, vec![list("Plan /")]);
    let editor = fixture.editor.clone();
    block_on(editor.update(cx, |editor, _| editor.flush()))
        .unwrap()
        .unwrap();
    settle(cx, |cx| {
        editor.read_with(cx, |editor, _| editor.journal.as_ref().unwrap().is_clean())
    });
    caret_to_start(&editor, cx);
    cx.simulate_keystrokes("end");
    editor.update_in(cx, |editor, window, cx| {
        editor.replace_and_mark_text_in_range(None, "head", None, window, cx)
    });
    frame(cx);
    editor.update(cx, |editor, cx| {
        assert!(editor.journal.as_ref().unwrap().is_clean());
        editor.slash_commit(cx);
        assert!(!editor.journal.as_ref().unwrap().is_clean());
    });
    assert_eq!(body(&editor, cx)["content"], json!([list("Plan /head")]));
}

#[gpui::test]
fn markdown_shortcuts_are_not_offered_inside_inline_code(cx: &mut TestAppContext) {
    let slash = |marks: Value| json!({"type": "paragraph", "content": [{"type": "text", "text": "/", "marks": marks}]});
    let (fixture, cx) = fixture(cx, vec![slash(json!([])), slash(json!([{"type": "code"}]))]);
    let shortcuts = fixture.editor.read_with(cx, |editor, _| {
        [1, 4].map(|start| editor.slash_shortcut(start, BlockCommand::Heading(1)))
    });
    assert_eq!(shortcuts, [Some("#"), None]);
}

#[gpui::test]
fn composing_after_returning_to_a_slash_shows_its_menu(cx: &mut TestAppContext) {
    use gpui::EntityInputHandler;

    let (fixture, cx) = fixture(cx, vec![paragraph("Plan /")]);
    let editor = fixture.editor.clone();
    for (dismissed, shown) in [(false, true), (true, false)] {
        caret_to_start(&editor, cx);
        cx.simulate_keystrokes("end");
        if dismissed {
            cx.simulate_keystrokes("escape");
        } else {
            cx.update(|window, cx| window.blur(cx));
            frame(cx);
            cx.update(|window, cx| editor.focus_handle(cx).focus(window, cx));
        }
        frame(cx);
        assert!(editor.read_with(cx, |editor, _| editor.slash.is_none()));
        for selected in [Some(0..3), None] {
            editor.update_in(cx, |editor, window, cx| {
                editor.replace_and_mark_text_in_range(None, "bul", selected, window, cx)
            });
            frame(cx);
        }
        assert_eq!(
            editor.read_with(cx, |editor, _| editor.slash.is_some()),
            shown,
            "dismissed: {dismissed}"
        );
        editor.update_in(cx, |editor, window, cx| {
            editor.replace_and_mark_text_in_range(None, "", None, window, cx);
            editor.unmark_text(window, cx);
        });
    }
}

fn slash_wrapped_out_of_view(cx: &mut TestAppContext) -> (Fixture, &mut VisualTestContext) {
    let (prefix, query) = ("ok ".repeat(12), "/head");
    let mut content = vec![paragraph(&format!("{prefix}{query}"))];
    content.extend((0..40).map(|_| paragraph("After")));
    let (fixture, cx) = fixture(cx, content);
    let editor = fixture.editor.clone();
    let slash = 1 + prefix.len();
    let tops = |cx: &mut VisualTestContext| {
        frame(cx);
        editor.read_with(cx, |editor, _| {
            let viewport = editor.viewport.unwrap();
            [slash, slash + query.len()].map(|position| {
                editor
                    .layouts
                    .values()
                    .find_map(|layout| layout.caret_bounds(position, false))
                    .map(|caret| caret.top() - viewport.top())
            })
        })
    };
    caret_to_start(&editor, cx);
    cx.simulate_keystrokes("end");
    let caret_row = (30..300)
        .rev()
        .find_map(|width| {
            cx.simulate_resize(gpui::size(px(width as f32 * 2.), px(400.)));
            match tops(cx) {
                [Some(slash), Some(caret)] if slash < caret => Some(caret),
                _ => None,
            }
        })
        .expect("a width that splits the query");
    editor.update(cx, |editor, cx| {
        editor
            .model
            .as_mut()
            .unwrap()
            .select(super::model::Selection::caret(slash + query.len()));
        editor.list.scroll_by(caret_row);
        cx.notify();
    });
    let _ = tops(cx);
    (fixture, cx)
}

#[gpui::test]
fn enter_leaves_a_slash_that_scrolled_out_of_view_alone(cx: &mut TestAppContext) {
    let (fixture, cx) = slash_wrapped_out_of_view(cx);
    cx.simulate_keystrokes("left enter");
    assert!(
        texts(&fixture.editor, cx)
            .iter()
            .any(|text| text.contains("/hea")),
        "Enter ran a command whose menu was not shown"
    );
}

#[gpui::test]
fn enter_runs_no_command_before_its_menu_is_drawn(cx: &mut TestAppContext) {
    let (fixture, cx) = slash_wrapped_out_of_view(cx);
    cx.update(|window, cx| {
        for key in ["left", "enter"] {
            window.dispatch_keystroke(gpui::Keystroke::parse(key).unwrap(), cx);
        }
    });
    assert!(texts(&fixture.editor, cx)[0].ends_with("/hea"));
}

#[gpui::test]
fn composing_a_slash_does_not_open_a_second_menu(cx: &mut TestAppContext) {
    let (fixture, cx) = fixture(cx, vec![paragraph("Ask ")]);
    let editor = fixture.editor.clone();
    editor.update(cx, |editor, _| {
        editor.enable_mentions(true);
        editor.use_external_mention_provider(true);
    });
    caret_to_start(&editor, cx);
    cx.simulate_keystrokes("end");
    cx.simulate_input("@a");
    editor.update_in(cx, |editor, window, cx| {
        gpui::EntityInputHandler::replace_and_mark_text_in_range(
            editor, None, " /h", None, window, cx,
        );
        assert!(editor.mention.is_some() && editor.slash.is_none());
    });
}

#[gpui::test]
fn a_divider_at_the_start_of_a_numbered_item_opens(cx: &mut TestAppContext) {
    let list = json!({"type": "orderedList", "attrs": {"start": 10}, "content": [
        {"type": "listItem", "content": [{"type": "horizontalRule"}, paragraph("Below")]}
    ]});
    let (fixture, cx) = fixture(cx, vec![list]);
    let editor = fixture.editor.clone();
    settle(cx, |cx| {
        editor.read_with(cx, |editor, _| editor.layouts.len() == 2)
    });
}

#[gpui::test]
fn clicking_after_another_slash_leaves_its_text_alone(cx: &mut TestAppContext) {
    let content = ["See /code", "Next", "Last "].map(paragraph).to_vec();
    let (fixture, cx) = fixture(cx, content);
    let editor = fixture.editor.clone();
    let slash = |cx: &mut VisualTestContext| {
        editor.read_with(cx, |editor, _| editor.slash.as_ref().map(|menu| menu.start))
    };
    caret_to_start(&editor, cx);
    editor.update(cx, |editor, _| {
        let model = editor.model.as_mut().unwrap();
        model.move_document_boundary(true, false);
    });
    cx.simulate_input("/");
    assert!(slash(cx).is_some());
    let after_code = editor.read_with(cx, |editor, _| {
        let mut layouts = editor.layouts.values();
        layouts.find_map(|layout| layout.caret_bounds(10, false))
    });
    cx.simulate_click(after_code.unwrap().center(), Modifiers::none());
    assert_eq!(slash(cx), None);
    cx.simulate_keystrokes("enter");
    assert_eq!(texts(&editor, cx), ["See /code", "", "Next", "Last /"]);
    cx.simulate_keystrokes("left");
    assert_eq!(slash(cx), Some(5));
}

#[gpui::test]
fn selecting_part_of_a_composed_query_keeps_its_matches(cx: &mut TestAppContext) {
    use gpui::EntityInputHandler;

    let (fixture, cx) = fixture(cx, vec![paragraph("Plan  tail")]);
    let editor = fixture.editor.clone();
    caret_to_start(&editor, cx);
    editor.update(cx, |editor, _| {
        let model = editor.model.as_mut().unwrap();
        model.select(super::model::Selection::caret(6));
    });
    cx.simulate_input("/");
    editor.update_in(cx, |editor, window, cx| {
        editor.replace_and_mark_text_in_range(None, "head", Some(0..2), window, cx)
    });
    let matches = |cx: &mut VisualTestContext| {
        frame(cx);
        editor.read_with(cx, |editor, _| {
            editor.slash.as_ref().map(|menu| menu.items("en").len())
        })
    };
    assert_eq!(matches(cx), Some(3));
    cx.simulate_event(gpui::KeyDownEvent {
        keystroke: gpui::Keystroke::parse("enter").unwrap(),
        is_held: false,
        prefer_character_input: false,
    });
    assert_eq!(matches(cx), Some(3));
    assert_eq!(texts(&editor, cx), ["Plan /head tail"]);
    editor.update(cx, |editor, cx| editor.slash_commit(cx));
    assert_eq!(texts(&editor, cx), ["Plan  tail"]);
    assert_eq!(body(&editor, cx)["content"][0]["type"], "heading");
}

fn slash_menu_scrolled_away(cx: &mut TestAppContext) -> (Fixture, &mut VisualTestContext) {
    let mut content = vec![paragraph("/head")];
    content.extend((0..60).map(|_| paragraph("After")));
    let (fixture, cx) = fixture(cx, content);
    let editor = fixture.editor.clone();
    caret_to_start(&editor, cx);
    cx.simulate_keystrokes("end left right");
    assert!(editor.read_with(cx, |editor, _| editor.slash.as_ref().unwrap().drawn()));
    let position = editor.read_with(cx, |editor, _| editor.viewport.unwrap().center());
    cx.update(|window, cx| {
        let wheel = gpui::ScrollEvent {
            position,
            delta: gpui::ScrollDelta::Pixels(point(px(0.), px(-900.))),
            ..Default::default()
        };
        window.dispatch_event(gpui::PlatformInput::Scroll(wheel), cx);
        editor.update(cx, |editor, cx| {
            editor.reveal_caret();
            cx.notify();
        });
    });
    (fixture, cx)
}

#[gpui::test]
fn enter_runs_no_command_after_its_menu_scrolled_away(cx: &mut TestAppContext) {
    let (fixture, cx) = slash_menu_scrolled_away(cx);
    cx.simulate_keystrokes("enter");
    assert_eq!(texts(&fixture.editor, cx)[..2], ["/head", ""]);
}

#[gpui::test]
fn down_moves_the_caret_after_the_slash_menu_scrolled_away(cx: &mut TestAppContext) {
    let (fixture, cx) = slash_menu_scrolled_away(cx);
    cx.simulate_keystrokes("down");
    cx.simulate_input("x");
    assert_eq!(texts(&fixture.editor, cx)[..2], ["/head", "Afterx"]);
}

#[gpui::test]
fn redoing_a_composed_query_leaves_none_of_it_selected(cx: &mut TestAppContext) {
    use gpui::EntityInputHandler;

    let (fixture, cx) = fixture(cx, vec![paragraph("Plan ")]);
    let editor = fixture.editor.clone();
    caret_to_start(&editor, cx);
    cx.simulate_keystrokes("end");
    cx.simulate_input("/");
    editor.update_in(cx, |editor, window, cx| {
        editor.replace_and_mark_text_in_range(None, "bul", Some(0..2), window, cx);
        editor.slash_commit(cx);
    });
    cx.simulate_keystrokes("secondary-z secondary-z secondary-shift-z");
    cx.simulate_input("x");
    assert_eq!(texts(&editor, cx), ["Plan /bulx"]);
}
