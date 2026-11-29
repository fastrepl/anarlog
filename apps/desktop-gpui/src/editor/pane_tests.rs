//! The note editor driven through GPUI test input: find & replace, drops and image resizing.

use std::{cell::RefCell, path::PathBuf, rc::Rc, time::Duration};

use desktop_runtime::{DocumentSnapshot, Profile, RuntimeHandle, SessionId};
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
    menu::EditorRequest,
};
use crate::contracts::{EditorInit, LaneContext};

/// The editor beside a draggable timeline note, inside a parent that records the drops the
/// editor leaves to it (as the note does for a recording).
struct Harness {
    editor: Entity<EditorPane>,
    passed: Rc<RefCell<Vec<PathBuf>>>,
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
            .child(div().flex_1().h_full().child(self.editor.clone()))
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
        Harness { editor, passed }
    });
    let editor = harness.read_with(cx, |harness, _| harness.editor.clone());
    settle(cx, |cx| {
        editor.read_with(cx, |editor, _| editor.model.is_some())
    });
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

/// Draws, then runs foreground work until `done`, letting the runtime's replies land.
fn settle(cx: &mut VisualTestContext, done: impl Fn(&mut VisualTestContext) -> bool) {
    for _ in 0..400 {
        frame(cx);
        cx.run_until_parked();
        if done(cx) {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("editor did not settle");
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
    // The replaced match is gone and the next one ("Fish") is current.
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

    // With other files, the recording still goes to the note's upload while they attach.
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

/// A rich paste into a code block once kept only the first copied block.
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

/// Code paste once normalized its text on the foreground thread, stalling the app on a large
/// clipboard. Prepared off it, the paste lands only where the selection still is, in the same
/// document.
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
    // A remote revision loaded meanwhile is a new model that can match the revision and caret.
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

    // Escape during active resize drag cancels without altering stored editorWidth.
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

    // Narrow container width clamps resize_move even when resize.max started wider.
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

    // Right-click on "speling" opens the spellcheck menu with suggestion "spelling".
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

    // Accepting the first suggestion replaces "speling" with "spelling".
    editor.update_in(cx, |editor, window, cx| {
        editor.activate_spell_menu_selection(window, cx)
    });
    assert_eq!(texts(&editor, cx)[0], "Fix spelling and wrogn");

    // Learning "wrogn" notifies the backend and clears remaining misspellings.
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

    // Tab from breadcrumb title moves focus to editor start.
    title.update_in(cx, |title, window, cx| {
        title.focus_handle(cx).focus(window, cx);
        title.buffer.move_to(0, false);
    });
    cx.simulate_keystrokes("tab");
    frame(cx);
    assert!(cx.update(|window, cx| editor.read(cx).focus.is_focused(window)));

    // Tab in plain paragraph is absorbed cleanly without emitting an error banner.
    cx.simulate_keystrokes("tab");
    frame(cx);
    assert!(cx.update(|window, cx| editor.read(cx).focus.is_focused(window)));
    assert!(editor.read_with(cx, |e, _| e.message.is_empty()));

    // Shift+Tab on first block returns focus to the breadcrumb title.
    cx.simulate_keystrokes("shift-tab");
    frame(cx);
    assert!(cx.update(|window, cx| title.focus_handle(cx).is_focused(window)));

    // Enter mid-title splits "Hello world" -> "Hello" in title and " world" prepended to editor.
    title.update_in(cx, |title, window, cx| {
        title.focus_handle(cx).focus(window, cx);
        title.buffer.move_to(5, false);
    });
    cx.simulate_keystrokes("enter");
    frame(cx);
    assert_eq!(title.read_with(cx, |t, _| t.buffer.text.clone()), "Hello");
    assert_eq!(texts(&editor, cx)[0], " worldBody text");
    assert!(cx.update(|window, cx| editor.read(cx).focus.is_focused(window)));

    // ArrowUp on first row returns focus back to title.
    cx.simulate_keystrokes("up");
    frame(cx);
    assert!(cx.update(|window, cx| title.focus_handle(cx).is_focused(window)));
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

    // Reopening pre-populates existing href and Escape dismisses back to editor.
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
fn drag_scroll_sign_word_block_drag_and_cmd_a_shift_click(cx: &mut TestAppContext) {
    let viewport = gpui::Bounds::new(point(px(0.), px(100.)), gpui::size(px(400.), px(200.)));
    // Above viewport top scrolls UP (negative delta); below bottom scrolls DOWN (positive delta).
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

    // Double-click "alpha" then drag into "gamma" extends by whole words ("alpha beta gamma").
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

    // Triple-click paragraph 1 then drag into paragraph 2 extends across whole blocks.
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

    // Cmd+A followed by Shift-click in paragraph 2 extends cleanly without structural error.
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
    assert_eq!(sel.anchor, 1);
    assert!(sel.head > 17);
    assert!(editor.read_with(cx, |e, _| e.message.is_empty()));
}

#[gpui::test]
fn accesskit_editor_actions_update_selection_and_plain_text(cx: &mut TestAppContext) {
    let (fixture, cx) = fixture(cx, vec![paragraph("first line"), paragraph("second line")]);
    let editor = fixture.editor.clone();
    editor.update(cx, |editor, cx| {
        let model = editor.model.as_mut().unwrap();
        let before = model.revision;
        let res = model.replace_all_plain_text("one\ntwo");
        editor.edited(before, res, cx);
    });
    assert_eq!(texts(&editor, cx), ["one", "two"]);

    // Verify plain_text and selection normalization on structural Select All edges.
    editor.read_with(cx, |editor, _| {
        let model = editor.model.as_ref().unwrap();
        let (text, range) = super::accessibility::plain_text(
            &model.document,
            super::model::Selection { anchor: 1, head: 4 },
        );
        assert_eq!(text, "one\ntwo");
        assert_eq!(range, Some((0, 3)));
    });
}
