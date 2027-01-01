use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use desktop_runtime::{CancellationToken, Profile, RuntimeHandle, SaveDocument, ServiceError};
use futures::{StreamExt, executor::block_on};
use serde_json::{Value, json};

use super::{
    clipboard,
    document::{Document, MAX_BYTES, Refusal, Text, refusal, utf8},
    menu::{MentionCandidate, MentionResults, MentionTarget},
    model::{EditorModel, Mapping, Selection},
    persistence::{SaveEvent, SaveJournal},
    surface::ProjectedBlock,
};

#[test]
fn document_boundary_navigation_reaches_nested_unicode_text_and_extends_selection() {
    let mut editor = fixture(json!({"type":"doc","content":[
        {"type":"horizontalRule"},
        {"type":"paragraph","content":[{"type":"text","text":"first"}]},
        {"type":"bulletList","content":[{"type":"listItem","content":[
            {"type":"paragraph","content":[{"type":"text","text":"last 😀"}]}
        ]}]},
        {"type":"horizontalRule"}
    ]}));
    let start = caret_at(&editor, &[1], 0);
    let end = caret_at(&editor, &[2, 0, 0], 7);
    editor.select(Selection::caret(start + 2));
    editor.move_document_boundary(true, true);
    assert_eq!(
        editor.selection,
        Selection {
            anchor: start + 2,
            head: end
        }
    );
    assert_eq!(
        editor.document.resolve(end).unwrap().node.kind(),
        "paragraph"
    );
    editor.move_document_boundary(false, false);
    assert_eq!(editor.selection, Selection::caret(start));
    editor.move_document_boundary(true, false);
    editor.replace(editor.selection.range(), "!").unwrap();
    assert!(editor.document.serialize().unwrap().contains("last 😀!"));
    editor.undo().unwrap();
    assert_eq!(editor.selection, Selection::caret(end));
}

#[test]
fn virtual_projection_indexes_nested_lists_without_projecting_siblings() {
    let raw = json!({"type":"doc","content":[{"type":"orderedList","attrs":{"start":3},"content":
        (0..10_000).map(|index| json!({"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":format!("row {index} 😀")}]}]})).collect::<Vec<_>>()
    }]}).to_string();
    let mut model = EditorModel::new(Document::parse(raw.into()).unwrap());
    assert_eq!(model.document.root.children.render_blocks(), 10_000);
    let (first, _, _, _) = super::surface::block_target(&model.document, 0).unwrap();
    let (node, start, depth, marker) =
        super::surface::block_target(&model.document, 9_999).unwrap();
    assert_eq!(depth, 1);
    assert_eq!(marker, "10002.");
    let projected = ProjectedBlock::with_context(node.clone(), depth, marker);
    assert_eq!(projected.rows.len(), 1);
    assert_eq!(projected.rows[0].text.as_ref(), "row 9999 😀");
    assert_eq!(
        super::surface::block_index(&model.document, start + 1),
        Some(9_999)
    );
    model.select(Selection::caret(start + 1));
    model.replace(model.selection.range(), "Edited ").unwrap();
    assert!(Arc::ptr_eq(
        &first,
        &super::surface::block_target(&model.document, 0).unwrap().0
    ));
    assert!(!Arc::ptr_eq(
        &node,
        &super::surface::block_target(&model.document, 9_999)
            .unwrap()
            .0
    ));
    assert_eq!(model.document.root.children.render_blocks(), 10_000);
    model.undo().unwrap();
    assert!(Arc::ptr_eq(
        &node,
        &super::surface::block_target(&model.document, 9_999)
            .unwrap()
            .0
    ));
}

#[test]
fn vertical_navigation_crosses_virtual_blocks_at_safe_utf16_columns() {
    let mut editor = fixture(json!({"type":"doc","content":[
        {"type":"paragraph","content":[{"type":"text","text":"abc"}]},
        {"type":"bulletList","content":[{"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":"😀xy"}]}]}]},
        {"type":"paragraph","content":[{"type":"text","text":"last"}]}
    ]}));
    let first = caret_at(&editor, &[0], 1);
    editor.select(Selection::caret(first));
    editor.move_vertical_blocks(true, 1, true).unwrap();
    assert_eq!(editor.selection.anchor, first);
    assert_eq!(editor.selection.head, caret_at(&editor, &[1, 0, 0], 0));
    editor.move_vertical_blocks(true, 20, false).unwrap();
    assert_eq!(
        editor.selection,
        Selection::caret(caret_at(&editor, &[2], 0))
    );
    editor.move_vertical_blocks(false, 20, false).unwrap();
    assert_eq!(
        editor.selection,
        Selection::caret(caret_at(&editor, &[0], 0))
    );
}

#[test]
fn hard_break_replaces_cross_container_selection_in_one_undo_step() {
    let mut editor = fixture(json!({"type":"doc","content":[
        {"type":"paragraph","content":[{"type":"text","text":"ab"}]},
        {"type":"blockquote","attrs":{"future":"preserved"},"content":[{"type":"paragraph","content":[{"type":"text","text":"cdef"}]}]}
    ]}));
    let original = editor.document.root.value();
    editor.select(Selection {
        anchor: caret_at(&editor, &[0], 1),
        head: caret_at(&editor, &[1, 0], 2),
    });
    editor
        .insert_inline_atom("hardBreak", Default::default())
        .unwrap();
    assert!(editor.document.serialize().unwrap().contains("hardBreak"));
    editor.undo().unwrap();
    assert_eq!(editor.document.root.value(), original);
    editor.redo().unwrap();
    assert!(editor.document.serialize().unwrap().contains("hardBreak"));
}

#[test]
fn attachment_removal_checks_identity_and_preserves_undo_and_valid_cells() {
    let mut editor = fixture(json!({"type":"doc","content":[
        {"type":"table","content":[{"type":"tableRow","content":[{"type":"tableCell","content":[
            {"type":"image","attrs":{"attachmentId":"image.png","future":"retained"}}
        ]}]}]}
    ]}));
    let path = [0, 0, 0, 0];
    let position = editor.document.position_at_path(&path).unwrap();
    let id = editor.document.node(&path).unwrap().id;
    let original = editor.document.root.value();
    assert!(editor.remove_block_atom(position, id + 1).is_err());
    assert_eq!(editor.document.root.value(), original);
    editor.remove_block_atom(position, id).unwrap();
    assert_eq!(editor.document.node(&path).unwrap().kind(), "paragraph");
    editor.document.resolve(editor.selection.head).unwrap();
    editor.undo().unwrap();
    assert_eq!(editor.document.root.value(), original);
}

#[test]
fn code_conversion_removes_known_marks_and_preserves_future_marks_on_failure() {
    let mut editor = fixture(
        json!({"type":"doc","content":[{"type":"paragraph","content":[
            {"type":"text","text":"bold","marks":[{"type":"bold"}]},
            {"type":"hardBreak"},{"type":"text","text":"line"}
        ]}]}),
    );
    let original = editor.document.root.value();
    editor.set_block("codeBlock", None).unwrap();
    Document::parse(editor.document.serialize().unwrap()).unwrap();
    assert_eq!(
        super::document::inline_text(&editor.document.node(&[0]).unwrap().children),
        "bold\nline"
    );
    editor.undo().unwrap();
    assert_eq!(editor.document.root.value(), original);
    let mut editor = fixture(
        json!({"type":"doc","content":[{"type":"paragraph","content":[
            {"type":"text","text":"future","marks":[{"type":"future","attrs":{"keep":true}}]}
        ]}]}),
    );
    let original = editor.document.root.value();
    assert!(editor.set_block("codeBlock", None).is_err());
    assert_eq!(editor.document.root.value(), original);
}

#[test]
fn future_inline_nodes_block_destructive_replacement_without_blocking_adjacent_edits() {
    let mut editor = fixture(
        json!({"type":"doc","content":[{"type":"paragraph","content":[
        {"type":"text","text":"a"},{"type":"future-inline","attrs":{"secret":"preserve"}},
        {"type":"text","text":"b"}
    ]},{"type":"paragraph","content":[{"type":"text","text":"next"}]}]}),
    );
    let original = editor.document.root.value();
    let start = caret_at(&editor, &[0], 1);
    let end = caret_at(&editor, &[0], 2);
    assert!(editor.replace(start..end, "").is_err());
    let across = caret_at(&editor, &[1], 1);
    assert!(editor.replace(start..across, "").is_err());
    editor.select(Selection {
        anchor: start,
        head: end,
    });
    assert!(
        editor
            .insert_inline_atom("hardBreak", Default::default())
            .is_err()
    );
    let fragment = Document::parse(Arc::from(r#"{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"paste"}]}]}"#)).unwrap();
    assert!(editor.insert_slice(fragment, true).is_err());
    assert_eq!(editor.document.root.value(), original);
    editor.replace(start..start, "safe").unwrap();
    editor.undo().unwrap();
    assert_eq!(editor.document.root.value(), original);
}

#[test]
fn rich_paste_into_code_uses_plain_lines_in_one_undo_step() {
    let mut editor = fixture(
        json!({"type":"doc","content":[{"type":"codeBlock","content":[{"type":"text","text":"code"}]}]}),
    );
    let original = editor.document.root.value();
    let (fragment, _) = super::html::parse("<p><strong>one</strong></p><p>two</p>").unwrap();
    editor.insert_slice(fragment, false).unwrap();
    assert_eq!(
        super::document::inline_text(&editor.document.node(&[0]).unwrap().children),
        "one\ntwocode"
    );
    Document::parse(editor.document.serialize().unwrap()).unwrap();
    editor.undo().unwrap();
    assert_eq!(editor.document.root.value(), original);
}

#[test]
fn journal_flush_roundtrips_rich_document_and_retains_conflicting_draft() {
    let directory = tempfile::tempdir().unwrap();
    let profile = Profile {
        database: directory.path().join("library.sqlite"),
    };
    let (runtime, ready) = RuntimeHandle::start(profile.clone()).unwrap();
    block_on(ready.receive()).unwrap();
    let session = block_on(
        runtime
            .create_note("Rich fixture".into())
            .unwrap()
            .receive(),
    )
    .unwrap();
    let base = session.note.unwrap();
    let rich = json!({
        "type": "doc", "attrs": {"future": 42}, "content": [
            {"type": "paragraph", "content": [{"type":"text","text":"日本語 😀", "marks":[{"type":"bold"}]}]},
            {"type": "future-widget", "attrs": {"attachmentId":"opaque-id", "payload":[1,2,3]}},
            {"type": "table", "content": [{"type":"tableRow", "content":[{"type":"tableCell", "attrs":{"colspan":1,"rowspan":1}, "content":[{"type":"paragraph","content":[{"type":"text","text":"Cell"}]}]}]}]},
            {"type":"taskList","content":[{"type":"taskItem","attrs":{"checked":true},"content":[{"type":"paragraph","content":[{"type":"text","text":"Done"}]}]}]}
        ]
    });
    let mut editor = EditorModel::new(Document::parse(rich.to_string().into()).unwrap());
    editor.replace(1..1, "Edited ").unwrap();
    let expected = editor.document.serialize_for_save().unwrap();
    let (journal, mut events) = block_on(SaveJournal::start(runtime.clone(), base)).unwrap();
    journal.publish(editor.revision, editor.document.clone());
    block_on(journal.flush(editor.revision)).unwrap().unwrap();
    let saved = match block_on(events.next()).unwrap() {
        SaveEvent::Saved { snapshot, .. } => snapshot,
        SaveEvent::Failed(error) => panic!("{error}"),
    };
    assert_eq!(saved.body, expected);
    let remote: Arc<str> = r#"{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Remote"}]}]}"#.into();
    block_on(
        runtime
            .save_document(SaveDocument {
                base: saved,
                body: remote.clone(),
            })
            .unwrap()
            .receive(),
    )
    .unwrap();
    editor.replace(1..1, "Local ").unwrap();
    journal.publish(editor.revision, editor.document.clone());
    assert!(matches!(
        block_on(journal.flush(editor.revision)).unwrap(),
        Err(ServiceError::Conflict)
    ));
    assert!(matches!(
        block_on(events.next()).unwrap(),
        SaveEvent::Failed(ServiceError::Conflict)
    ));
    assert!(
        editor
            .document
            .serialize()
            .unwrap()
            .contains("Local Edited")
    );
    let current = block_on(
        runtime
            .open_session(session.summary.id.clone(), CancellationToken::new())
            .unwrap()
            .receive(),
    )
    .unwrap()
    .note
    .unwrap();
    assert_eq!(current.body, remote);
    journal
        .resolve_conflict(current, editor.revision, editor.document.clone())
        .unwrap();
    block_on(journal.flush(editor.revision)).unwrap().unwrap();
    assert!(matches!(
        block_on(events.next()).unwrap(),
        SaveEvent::Saved { .. }
    ));
    let expected = editor.document.serialize_for_save().unwrap();
    drop(journal);
    drop(events);
    block_on(runtime.shutdown()).unwrap();
    let (runtime, ready) = RuntimeHandle::start(profile).unwrap();
    block_on(ready.receive()).unwrap();
    let restored = block_on(
        runtime
            .open_session(session.summary.id, CancellationToken::new())
            .unwrap()
            .receive(),
    )
    .unwrap()
    .note
    .unwrap();
    assert_eq!(restored.body, expected);
    let restored: Value = serde_json::from_str(&restored.body).unwrap();
    assert_eq!(restored["content"][1], rich["content"][1]);
    assert_eq!(restored["content"][2], rich["content"][2]);
    assert_eq!(restored["content"][3], rich["content"][3]);
    block_on(runtime.shutdown()).unwrap();
}

#[test]
fn a_template_replaces_a_pristine_memo_in_one_undo_step() {
    let mut editor = fixture(json!({"type":"doc","content":[{"type":"paragraph"}]}));
    let body = super::title::template_body(&["Goals", "Risks"]).unwrap();
    editor
        .replace_all(Document::parse(body.to_string().into()).unwrap())
        .unwrap();
    assert_eq!(editor.document.root.value()["content"], body["content"]);
    editor.undo().unwrap();
    assert!(super::title::is_pristine(&editor.document.root.children));
}

#[test]
fn whole_document_restore_replaces_atoms_and_wrappers() {
    let paragraph = |text| json!({"type":"paragraph","content":[{"type":"text","text":text}]});
    let mut editor = fixture(json!({"type":"doc","content":[
        {"type":"image","attrs":{"attachmentId":"a"}},
        {"type":"bulletList","content":[{"type":"listItem","content":[paragraph("current")]}]},
        {"type":"horizontalRule"}
    ]}));
    let original = editor.document.root.value();
    let version = json!({"type":"doc","content":[paragraph("restored")]});
    editor
        .replace_all(Document::parse(version.to_string().into()).unwrap())
        .unwrap();
    assert_eq!(editor.document.root.value(), version);
    editor.undo().unwrap();
    assert_eq!(editor.document.root.value(), original);
}

#[test]
fn deleting_into_a_code_block_keeps_the_saved_document_valid() {
    let mut editor = fixture(json!({"type":"doc","content":[
        {"type":"codeBlock","content":[{"type":"text","text":"code"}]},
        {"type":"paragraph","content":[
            {"type":"text","text":"bold","marks":[{"type":"bold"}]},
            {"type":"hardBreak"},{"type":"text","text":"line"}
        ]}
    ]}));
    editor.select(Selection::caret(caret_at(&editor, &[0], 4)));
    editor.delete(true).unwrap();
    Document::parse(editor.document.serialize().unwrap()).unwrap();
    assert_eq!(editor.document.root.children.len(), 1);
    assert_eq!(
        super::document::inline_text(&editor.document.node(&[0]).unwrap().children),
        "codebold\nline"
    );
}

#[test]
fn formatting_applies_to_a_select_all_selection() {
    let mut editor = fixture(json!({"type":"doc","content":[
        {"type":"paragraph","content":[{"type":"text","text":"one"}]},
        {"type":"blockquote","content":[{"type":"paragraph","content":[{"type":"text","text":"two"}]}]}
    ]}));
    editor.select(Selection {
        anchor: 0,
        head: editor.document.units(),
    });
    editor.toggle_mark("bold").unwrap();
    editor.set_link("https://example.com").unwrap();
    for path in [&[0][..], &[1, 0][..]] {
        let marks = editor
            .document
            .node(path)
            .unwrap()
            .children
            .get(0)
            .unwrap()
            .marks()
            .to_vec();
        assert!(marks.iter().any(|mark| mark["type"] == "bold"), "{marks:?}");
        assert!(marks.iter().any(|mark| mark["type"] == "link"), "{marks:?}");
    }
    assert!(editor.mark_active("bold"));
}

fn model(text: &str) -> EditorModel {
    EditorModel::new(Document::parse(serde_json::json!({
        "type": "doc", "content": [{"type": "paragraph", "content": [{"type": "text", "text": text}]}]
    }).to_string().into()).unwrap())
}

fn fixture(value: Value) -> EditorModel {
    EditorModel::new(Document::parse(value.to_string().into()).unwrap())
}

fn caret_at(editor: &EditorModel, path: &[usize], offset: usize) -> usize {
    editor.document.position_at_path(path).unwrap() + 1 + offset
}

#[test]
fn replacement_across_quote_and_nested_list_preserves_siblings_and_history() {
    let paragraph = |text| json!({"type":"paragraph","content":[{"type":"text","text":text}]});
    let original = json!({"type":"doc","attrs":{"future":true},"content":[
        {"type":"blockquote","attrs":{"future":"quote"},"content":[paragraph("alpha"),paragraph("remove")]},
        {"type":"bulletList","content":[
            {"type":"listItem","content":[paragraph("beta")]},
            {"type":"listItem","content":[paragraph("keep")]}
        ]}, paragraph("outside")
    ]});
    let mut editor = fixture(original.clone());
    let shared = editor.document.root.children.get(2).unwrap().clone();
    let from = caret_at(&editor, &[0, 0], 2);
    let to = caret_at(&editor, &[1, 0, 0], 2);
    editor.replace(from..to, "😀").unwrap();
    let changed = editor.document.root.value();
    assert_eq!(
        changed["content"][0]["content"][0]["content"][0]["text"],
        "al😀ta"
    );
    assert_eq!(
        changed["content"][1]["content"][0]["content"][0],
        paragraph("keep")
    );
    assert!(Arc::ptr_eq(
        &shared,
        editor.document.root.children.get(2).unwrap()
    ));
    editor.replace(editor.selection.range(), "!").unwrap();
    editor.undo().unwrap();
    assert_eq!(editor.document.root.value(), changed);
    editor.undo().unwrap();
    assert_eq!(editor.document.root.value(), original);
    editor.redo().unwrap();
    assert_eq!(editor.document.root.value(), changed);
}

#[test]
fn opaque_intersection_rolls_back_selected_split_and_history() {
    let mut editor = fixture(json!({"type":"doc","content":[
        {"type":"paragraph","content":[{"type":"text","text":"before"}]},
        {"type":"future-widget","attrs":{"payload":{"must":"survive"}}},
        {"type":"blockquote","content":[{"type":"paragraph","content":[{"type":"text","text":"after"}]}]}
    ]}));
    let original = editor.document.root.clone();
    editor.select(Selection {
        anchor: 3,
        head: caret_at(&editor, &[2, 0], 2),
    });
    let selection = editor.selection;
    assert!(editor.split_block().is_err());
    assert!(Arc::ptr_eq(&original, &editor.document.root));
    assert_eq!(editor.selection, selection);
    assert_eq!(editor.revision, 0);
    editor.undo().unwrap();
    assert!(Arc::ptr_eq(&original, &editor.document.root));
}

#[test]
fn whole_document_rich_paste_retains_unknown_nodes_on_failure() {
    let mut editor = fixture(json!({"type":"doc","content":[
        {"type":"paragraph","content":[{"type":"text","text":"known"}]},
        {"type":"future-widget","attrs":{"payload":42}}
    ]}));
    let original = editor.document.root.clone();
    editor.select(Selection {
        anchor: 0,
        head: editor.document.units(),
    });
    let selection = editor.selection;
    let (fragment, open) = super::html::parse("<p>replacement</p>").unwrap();
    assert!(editor.insert_slice(fragment, open).is_err());
    assert!(Arc::ptr_eq(&original, &editor.document.root));
    assert_eq!(editor.selection, selection);
    assert_eq!(editor.revision, 0);
}

#[test]
fn selected_attachment_insertion_in_list_and_cell_is_one_undo_step() {
    let paragraph =
        json!({"type":"paragraph","content":[{"type":"text","text":"before selected after"}]});
    for container in [
        json!({"type":"bulletList","content":[{"type":"listItem","content":[paragraph.clone()]}]}),
        json!({"type":"table","content":[{"type":"tableRow","content":[{"type":"tableCell","content":[paragraph]}]}]}),
    ] {
        let mut editor = fixture(json!({"type":"doc","content":[container]}));
        let original = editor.document.root.clone();
        let start = editor.document.first_caret() + 7;
        editor.select(Selection {
            anchor: start,
            head: start + 8,
        });
        editor
            .insert_block_atom(
                "fileAttachment",
                json!({"attachmentId":"catalogued-id","name":"report.pdf"})
                    .as_object()
                    .unwrap()
                    .clone(),
            )
            .unwrap();
        Document::parse(editor.document.root.value().to_string().into()).unwrap();
        assert!(
            editor
                .document
                .root
                .value()
                .to_string()
                .contains("catalogued-id")
        );
        editor.undo().unwrap();
        assert!(Arc::ptr_eq(&original, &editor.document.root));
    }
}

#[test]
fn block_atom_inserted_on_an_empty_line_leaves_no_empty_line_above_it() {
    let paragraph = |text| json!({"type":"paragraph","content":[{"type":"text","text":text}]});
    let mut editor = fixture(json!({"type":"doc","content":[
        paragraph("above"),
        {"type":"paragraph"},
        paragraph("below")
    ]}));
    editor.select(Selection::caret(caret_at(&editor, &[1], 0)));
    editor
        .insert_block_atom(
            "image",
            serde_json::Map::from_iter([("attachmentId".into(), json!("attachment"))]),
        )
        .unwrap();
    let content = editor.document.root.value()["content"].clone();
    let kinds: Vec<_> = content
        .as_array()
        .unwrap()
        .iter()
        .map(|node| node["type"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(kinds, ["paragraph", "image", "paragraph", "paragraph"]);
    assert_eq!(content[2].get("content"), None);
    assert_eq!(
        editor.selection,
        Selection::caret(caret_at(&editor, &[2], 0))
    );

    for (container, inner) in [
        (
            json!({"type":"bulletList","content":[{"type":"listItem","content":[paragraph("first")]}]}),
            vec![0, 0],
        ),
        (
            json!({"type":"table","content":[{"type":"tableRow","content":[{"type":"tableCell","content":[paragraph("first")]}]}]}),
            vec![0, 0, 0],
        ),
    ] {
        let mut editor = fixture(json!({"type":"doc","content":[container]}));
        let first = [inner.as_slice(), &[0]].concat();
        editor.select(Selection::caret(caret_at(&editor, &first, 0)));
        editor
            .insert_block_atom(
                "image",
                serde_json::Map::from_iter([("attachmentId".into(), json!("attachment"))]),
            )
            .unwrap();
        let mut node = editor.document.root.value();
        for index in &inner {
            node = node["content"][*index].clone();
        }
        let kinds: Vec<_> = node["content"]
            .as_array()
            .unwrap()
            .iter()
            .map(|node| node["type"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(kinds, ["paragraph", "image", "paragraph"]);
        assert_eq!(node["content"][2]["content"][0]["text"], "first");
    }
}

#[test]
fn table_tab_skips_rows_covered_by_vertical_spans() {
    let cell = |text, rowspan| json!({"type":"tableCell","attrs":{"rowspan":rowspan},"content":[{"type":"paragraph","content":[{"type":"text","text":text}]}]});
    let mut editor = fixture(json!({"type":"doc","content":[{"type":"table","content":[
        {"type":"tableRow","content":[cell("top",2)]},
        {"type":"tableRow","content":[]},
        {"type":"tableRow","content":[cell("bottom",1)]}
    ]}]}));
    let first = caret_at(&editor, &[0, 0, 0, 0], 0);
    let last = caret_at(&editor, &[0, 2, 0, 0], 0);
    editor.select(Selection::caret(first));
    editor.table_move(true).unwrap();
    assert_eq!(editor.selection.head, last);
    editor.table_move(false).unwrap();
    assert_eq!(editor.selection.head, first);
    editor.select(Selection::caret(last));
    let original = editor.document.root.clone();
    editor.table_move(true).unwrap();
    assert_eq!(
        editor.document.root.value()["content"][0]["content"]
            .as_array()
            .unwrap()
            .len(),
        4
    );
    editor.undo().unwrap();
    assert!(Arc::ptr_eq(&original, &editor.document.root));
}

#[test]
fn selected_split_and_nested_rich_paste_are_single_undo_steps() {
    let mut editor = fixture(
        json!({"type":"doc","content":[{"type":"bulletList","content":[
            {"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":"abcdef"}]}]}
        ]}]}),
    );
    let original = editor.document.root.value();
    let start = caret_at(&editor, &[0, 0, 0], 2);
    editor.select(Selection {
        anchor: start,
        head: start + 2,
    });
    editor.split_block().unwrap();
    assert_eq!(
        editor.document.root.value()["content"][0]["content"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    editor.undo().unwrap();
    assert_eq!(editor.document.root.value(), original);
    editor.select(Selection::caret(start));
    let (slice, open) =
        super::html::parse("<p><b>X</b></p><ul><li><p>nested</p></li></ul>").unwrap();
    editor.insert_slice(slice, open).unwrap();
    assert_eq!(
        editor.document.root.value()["content"][0]["content"][0]["content"][2]["type"],
        "bulletList"
    );
    editor.undo().unwrap();
    assert_eq!(editor.document.root.value(), original);
}

#[test]
fn nonterminal_list_exit_retains_trailing_items_and_task_split_allocates_identity() {
    let empty = json!({"type":"paragraph","content":[]});
    let list_item = |paragraph| json!({"type":"listItem","content":[paragraph]});
    let mut editor = fixture(
        json!({"type":"doc","content":[{"type":"bulletList","content":[
            list_item(empty.clone()), list_item(json!({"type":"paragraph","content":[{"type":"text","text":"later"}]}))
        ]}]}),
    );
    editor.split_block().unwrap();
    assert_eq!(
        editor.document.root.value()["content"][0]["type"],
        "paragraph"
    );
    assert_eq!(
        editor.document.root.value()["content"][1]["type"],
        "bulletList"
    );
    assert!(editor.document.resolve(editor.selection.head).is_ok());
    let mut task = fixture(
        json!({"type":"doc","content":[{"type":"taskList","content":[
            {"type":"taskItem","attrs":{"taskId":"task","taskItemId":"item","status":"done","checked":true},
             "content":[{"type":"paragraph","content":[{"type":"text","text":"task"}]}]}
        ]}]}),
    );
    task.select(Selection::caret(caret_at(&task, &[0, 0, 0], 2)));
    task.split_block().unwrap();
    let value = task.document.root.value();
    assert_eq!(value["content"][0]["content"][0]["attrs"]["taskId"], "task");
    let attrs = &value["content"][0]["content"][1]["attrs"];
    assert_ne!(attrs["taskId"], "task");
    assert_ne!(attrs["taskItemId"], "item");
    assert_eq!(attrs["checked"], false);
    assert_eq!(attrs["status"], "todo");
}

#[test]
fn html_clipboard_entities_nested_lists_grid_and_unsafe_schemes() {
    let (document, _) = super::html::parse(
        "<h2>A &amp; B</h2><ul><li><p><strong>one</strong></p><ol start='4'><li>two</li></ol></li></ul>\
         <table><tr><th colspan='2'>head</th></tr><tr><td>a<br>b</td><td><a href='https://example.com'>link</a></td></tr></table>"
    ).unwrap();
    let value = document.root.value();
    assert_eq!(value["content"][0]["content"][0]["text"], "A & B");
    assert_eq!(
        value["content"][1]["content"][0]["content"][1]["attrs"]["start"],
        4
    );
    let grid = ProjectedBlock::build(document.root.children.get(2).unwrap().clone())
        .grid
        .unwrap();
    assert_eq!(grid.columns, 2);
    assert_eq!(grid.cells.len(), 3);
    assert_eq!(grid.cells[0].colspan, 2);
    assert!(grid.cells[0].header);
    assert!(super::html::parse("<p><a href='javascript:alert(1)'>x</a></p>").is_err());
}

#[test]
fn pasted_icons_and_mail_links_leave_the_text_around_them() {
    let runs = |html: &str| {
        super::html::parse(html).map(|(document, _)| marked_runs(&document.root.value()))
    };
    let mut editor = model("one two");
    let original = editor.document.root.value();
    editor.select(Selection { anchor: 5, head: 8 });
    let (fragment, open) = super::html::parse(
        "<p>안녕 <svg viewBox='0 0 9 9'><path d='M1 1h7' fill='url(#b)'/></svg><a href='https://example.com'>site \
         <svg aria-hidden='true' role='img'><title>opens</title><use href='#icon'/></svg></a>, \
         <a href='mailto:avery@example.com' style='text-decoration:underline'>Avery <b>🎉</b></a></p>",
    )
    .unwrap();
    editor.insert_slice(fragment, open).unwrap();
    let pasted = editor.document.root.value();
    assert_eq!(
        marked_runs(&pasted),
        ["one ", "안녕 ", "site <link>", ", Avery ", "🎉<bold>"]
    );
    editor.undo().unwrap();
    assert_eq!(editor.document.root.value(), original);
    editor.redo().unwrap();
    assert_eq!(editor.document.root.value(), pasted);
    assert_eq!(
        runs("<div><svg aria-hidden='true'><path/></svg></div><p>card</p>").unwrap(),
        ["card"]
    );

    for refused in [
        "<svg aria-hidden='true'><path/></svg>",
        "<a href='mailto:avery@example.com'></a>",
        "<p>a</p><svg><path/></svg><p>b</p>",
        "<p>a<br><svg><path/></svg></p>",
        "<table><tr><td>a</td><td><svg aria-hidden='true'><path/></svg></td></tr></table>",
        "<p>a <svg aria-label='Verified'><path/></svg></p>",
        "<p>a <svg><title>Verified</title><path/></svg></p>",
        "<p>a <svg aria-hidden='true'><text>42</text></svg></p>",
        "<p>a <svg aria-hidden='true'><script>1</script></svg></p>",
        "<p>a <svg aria-hidden='true'><title><iframe></iframe></title></svg></p>",
        "<p>a <svg aria-hidden='true' onload='1'><path/></svg></p>",
        "<p>a <svg aria-hidden='true'><use xlink:href='https://example.com/i.svg#a'/></svg></p>",
        "<p>a <svg aria-hidden='true'><image href='https://example.com/a.png'/></svg></p>",
        "<p>a <svg><path fill='url(https://example.com/a.svg#b)'/></svg></p>",
        "<p>a <svg><path style='fill:URL( \"/a.svg#b\")'/></svg></p>",
        "<p>a <svg aria-hidden='true'><title onload='1'>b</title><path/></svg></p>",
        "<p>a <svg><path>never closed",
        "<p>a <video></video></p>",
        "<p><a href='mailto:'>a</a></p>",
        "<p><a href=''>a</a></p>",
        "<p><a href='tel:+15550100'>a</a></p>",
        "<p><a href='JavaScript:alert(1)'>a</a></p>",
    ] {
        assert!(runs(refused).is_err(), "{refused}");
    }
    let nested = format!("<p>a <svg>{}</svg></p>", "<g>".repeat(5_000));
    assert!(runs(&nested).is_err());
}

#[test]
fn a_drawing_alone_on_a_line_of_pasted_code_is_refused() {
    let svg = "<svg><path/></svg>";
    let hidden = "<svg aria-hidden='true'><path/></svg>";
    for refused in [
        format!("<pre>a\n{svg}\nb</pre>"),
        format!("<pre>a\n \t{svg}  \nb</pre>"),
        format!("<pre>{svg}\na</pre>"),
        format!("<pre>a\n{svg}</pre>"),
        format!("<pre>a<br>{svg}\nb</pre>"),
        format!("<pre><code><i>a\n</i><b> {svg}</b><i>\n<b>b</b></i></code></pre>"),
    ] {
        assert!(super::html::parse(&refused).is_err(), "{refused}");
    }
    for (kept, text) in [
        (format!("<pre>a {svg}\nb</pre>"), "a \nb"),
        (
            format!("<pre>a\n<span>{svg}</span> <b>b</b>\nc</pre>"),
            "a\n b\nc",
        ),
        (format!("<pre>a\n{hidden}\nb</pre>"), "a\n\nb"),
        (
            format!("<p>\n  {svg}\n  <b>a</b>\n</p>"),
            "\n  \n  a<bold>\n",
        ),
    ] {
        let (document, _) = super::html::parse(&kept).unwrap();
        assert_eq!(marked_runs(&document.root.value()).concat(), text, "{kept}");
    }
}

#[test]
fn a_drawing_alone_on_a_line_kept_by_white_space_is_refused() {
    let svg = "<svg><path/></svg>";
    let hidden = "<svg aria-hidden='true'><path/></svg>";
    for style in [
        "white-space:pre",
        "white-space:PRE-WRAP !important;white-space:normal",
        "white-space:pre-line",
        "white-space:break-spaces",
        "white-space:preserve nowrap",
        "white-space-collapse:preserve-breaks",
    ] {
        for refused in [
            format!("<div style='{style}'>a\n {svg} \nb</div>"),
            format!("<p>a <span style='{style}'>b\n<i>{svg}</i>\n</span>c</p>"),
            format!("<ul style='{style}'><li>a\n<b>{svg}</b></li></ul>"),
        ] {
            assert!(super::html::parse(&refused).is_err(), "{refused}");
        }
        for (kept, expected) in [
            (format!("<div style='{style}'>a {svg}b\nc</div>"), "a b\nc"),
            (
                format!("<div style='{style}'>a\n{hidden}\nb</div>"),
                "a\n\nb",
            ),
            (
                format!(
                    "<div style='{style}'>a <i style='white-space:normal'>\n{svg}\nb</i></div>"
                ),
                "a \n\nb<italic>",
            ),
            (
                format!("<p style='{style}'>a</p><p>\n{svg}\nb</p>"),
                "a\n\nb",
            ),
        ] {
            let (document, _) = super::html::parse(&kept).unwrap();
            assert_eq!(
                marked_runs(&document.root.value()).concat(),
                expected,
                "{kept}"
            );
        }
    }
    let nowrap = format!("<p style='white-space:nowrap'>a\n{svg}\nb</p>");
    assert!(super::html::parse(&nowrap).is_ok());
}

#[test]
fn a_mail_link_showing_a_web_address_is_not_a_web_link() {
    let address = "https://example.com/a";
    for (html, mail) in [
        (
            "<a href='mailto:avery@example.com'>https://example.com/a</a>",
            true,
        ),
        (
            "<a href='https://example.com/a'><svg aria-hidden='true'><path/></svg>https://example.com/a</a>",
            false,
        ),
    ] {
        let (document, mail_links) = super::html::parse_with_mail_links(html).unwrap();
        assert_eq!(marked_runs(&document.root.value()).len(), 1);
        assert!(super::clipboard::shows_only_address(&document, address));
        assert_eq!(mail_links, mail, "{html}");
    }
}

#[test]
fn pasted_styles_set_and_reset_marks() {
    for (html, expected) in [
        (
            "<b style='font-weight:normal'><p><span style='font-weight:400'>a</span>\
             <span style='font-weight:700'>b</span><b>c</b>d</p></b>",
            vec!["a", "bc<bold>", "d"],
        ),
        (
            "<strong>a<span style='FONT-WEIGHT: 400 !important'>b</span>\
             <span style='font-weight:bold'>c</span></strong>",
            vec!["a<bold>", "b", "c<bold>"],
        ),
        (
            "<b style='mso-bidi-font-weight:normal;font-weight:huge'>a</b>",
            vec!["a<bold>"],
        ),
        (
            "<b style='font-weight:700!important;font-weight:400'>a</b>",
            vec!["a<bold>"],
        ),
        (
            "<span style='font-style:italic'>a<i style='font-style:normal'>b</i></span>",
            vec!["a<italic>", "b"],
        ),
        (
            "<b>a<span style='font-weight:initial'>b</span></b><i>c<span style='font-style:initial'>d</span></i>",
            vec!["a<bold>", "b", "c<italic>", "d"],
        ),
        (
            "<span style='font-weight:100'>a<i style='font-weight:bolder'>b</i></span>\
             <span style='font-weight:bolder'>c</span>",
            vec!["a", "b<italic>", "c<bold>"],
        ),
        (
            "<b style='font-weight:900'>a<i style='font-weight:lighter'>b\
             <u style='font-weight:lighter'>c</u></i></b>",
            vec!["a<bold>", "b<bold,italic>", "c<italic,underline>"],
        ),
        (
            "<b>a<span style='font-weight:lighter'>b<span style='font-weight:bolder'>c</span></span></b>",
            vec!["a<bold>", "b", "c<bold>"],
        ),
        (
            "<h2 style='font-weight:900'>a<i style='font-weight:lighter'>b</i>\
             <span style='font-weight:bolder'>c</span></h2>",
            vec!["a", "b<italic>", "c<bold>"],
        ),
        (
            "<span style='text-decoration:underline line-through'>a\
             <span style='text-decoration:none'>b</span></span><u style='text-decoration:none'>c</u>",
            vec!["abc"],
        ),
        (
            "<p style='font-weight:700'>a <i>b </i><span>c</span><span>d</span></p>",
            vec!["a<bold>", " ", "b<bold,italic>", " ", "cd<bold>"],
        ),
        (
            "<s>a<span style='text-decoration:none'>b</span></s><s style='text-decoration:none'>c</s>",
            vec!["ab<strike>", "c"],
        ),
        (
            "<u style='text-decoration:none;text-decoration:underline'>a</u>",
            vec!["a<underline>"],
        ),
        (
            "<u style='--underline-color:red;text-decoration:none solid var(--underline-color)'>a</u>",
            vec!["a"],
        ),
        (
            "<h2 style='font-weight:600'>a <i>b</i></h2>",
            vec!["a ", "b<italic>"],
        ),
    ] {
        let (document, _) = super::html::parse(html).unwrap();
        assert_eq!(marked_runs(&document.root.value()), expected, "{html}");
    }
}

fn marked_runs(node: &Value) -> Vec<String> {
    if let Some(text) = node["text"].as_str() {
        let marks: Vec<_> = node["marks"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|mark| mark["type"].as_str())
            .collect();
        return vec![if marks.is_empty() {
            text.to_owned()
        } else {
            format!("{text}<{}>", marks.join(","))
        }];
    }
    node["content"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(marked_runs)
        .collect()
}

#[test]
fn grid_edit_preserves_structure_and_tab_adds_undoable_row() {
    let p = |text| json!({"type":"paragraph","content":[{"type":"text","text":text}]});
    let cell = |text| json!({"type":"tableCell","attrs":{"future":true},"content":[p(text)]});
    let mut editor = fixture(json!({"type":"doc","content":[{"type":"table","content":[
        {"type":"tableRow","content":[cell("abc"), cell("def")]}
    ]}]}));
    let original = editor.document.root.value();
    let start = caret_at(&editor, &[0, 0, 0, 0], 1);
    let end = caret_at(&editor, &[0, 0, 1, 0], 2);
    editor.replace(start..end, "X").unwrap();
    let value = editor.document.root.value();
    assert_eq!(
        value["content"][0]["content"][0]["content"][0]["content"][0],
        p("aX")
    );
    assert_eq!(
        value["content"][0]["content"][0]["content"][1]["content"][0],
        p("f")
    );
    assert_eq!(
        value["content"][0]["content"][0]["content"][1]["attrs"]["future"],
        true
    );
    editor.undo().unwrap();
    assert_eq!(editor.document.root.value(), original);
    editor.select(Selection::caret(caret_at(&editor, &[0, 0, 1, 0], 1)));
    editor.table_move(true).unwrap();
    assert_eq!(
        editor.document.root.value()["content"][0]["content"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert!(editor.document.resolve(editor.selection.head).is_ok());
    editor.undo().unwrap();
    assert_eq!(editor.document.root.value(), original);
}

#[test]
fn multiline_composition_across_containers_can_cancel_and_commit() {
    let mut editor = fixture(json!({"type":"doc","content":[
        {"type":"paragraph","content":[{"type":"text","text":"before"}]},
        {"type":"blockquote","content":[{"type":"paragraph","content":[{"type":"text","text":"after"}]}]}
    ]}));
    let original = editor.document.root.value();
    let range = 3..caret_at(&editor, &[1, 0], 2);
    editor.compose(Some(range.clone()), "日\n😀", 4..4).unwrap();
    editor.compose(None, "日本\n😀", 5..5).unwrap();
    editor.cancel_composition();
    assert_eq!(editor.document.root.value(), original);
    editor.compose(Some(range), "日\n😀", 4..4).unwrap();
    editor.commit_composition();
    editor.undo().unwrap();
    assert_eq!(editor.document.root.value(), original);
}

#[test]
fn an_erased_composition_does_not_bring_a_removed_title_back() {
    let heading = |text: &str| json!({"type":"heading","attrs":{"level":1},"content":[{"type":"text","text":text}]});
    let shown = json!({"type":"doc","content":[heading("Old"), heading("New"),
        {"type":"paragraph","content":[{"type":"text","text":"Body with more words"}]}]});
    for replaced in [0, 2] {
        let mut editor = fixture(shown.clone());
        editor.document.added_title = editor.document.root.children.get(0).cloned();
        let end = caret_at(&editor, &[2], 4);
        let start = end - replaced;
        editor.select(Selection {
            anchor: start,
            head: end,
        });
        editor.compose(None, "ㅎ", 1..1).unwrap();
        editor.compose(None, "", 0..0).unwrap();
        assert_eq!(editor.remove_added_title("New"), Some(5));
        editor.compose(Some(start..start), "한", 1..1).unwrap();
        editor.commit_composition();
        for _ in 0..3 {
            editor.undo().unwrap();
            assert!(!editor.document.root.value().to_string().contains("Old"));
        }
    }
}

#[test]
fn a_replaced_title_is_known_only_while_history_brings_it_back() {
    let heading = |text: &str| json!({"type":"heading","attrs":{"level":1},"content":[{"type":"text","text":text}]});
    let mut editor = fixture(
        json!({"type":"doc","content":[heading("Old"), heading("New"),
        {"type":"paragraph","content":[{"type":"text","text":"Body"}]}]}),
    );
    editor.document.added_title = editor.document.root.children.get(0).cloned();
    editor.replace(1..4, "Old").unwrap();
    let pasted = Arc::downgrade(editor.document.root.children.get(0).unwrap());
    editor.undo().unwrap();
    assert_eq!(editor.remove_added_title("New"), Some(5));
    assert!(editor.replaced_title().is_none());
    editor.redo().unwrap();
    assert!(editor.replaced_title().is_some());
    let end = editor.document.units() - 1;
    editor.replace(end..end, "!").unwrap();
    assert!(editor.replaced_title().is_some());
    editor.replace(4..4, "er").unwrap();
    assert!(editor.replaced_title().is_none());
    for _ in 0..3 {
        editor.undo().unwrap();
    }
    editor.replace(1..1, "Very ").unwrap();
    assert!(editor.replaced_title().is_none());
    assert!(pasted.upgrade().is_none());
}

#[test]
fn a_title_below_the_first_line_counts_only_when_the_first_line_is_saved() {
    let heading = |text: &str| json!({"type":"heading","attrs":{"level":1},"content":[{"type":"text","text":text}]});
    let body = json!({"type":"paragraph","content":[{"type":"text","text":"Body"}]});
    let blank = json!({"type":"heading","attrs":{"level":1}});
    for (saved, below) in [
        (vec![heading("Old"), heading("New"), body.clone()], true),
        (vec![heading("New"), body.clone()], false),
        (vec![blank, heading("New"), body.clone()], false),
        (vec![heading("Old"), body.clone(), heading("New")], false),
    ] {
        let saved = json!({"type":"doc","content":saved}).to_string();
        let document = Document::parse_titled(saved.into(), Some("Old")).unwrap();
        let mut editor = EditorModel::new(document);
        assert_eq!(
            super::title::line_text(editor.document.root.children.get(0).unwrap()),
            "Old"
        );
        assert_eq!(editor.has_saved_title_below("Old", "New"), below);
        editor.compose(Some(1..1), "x", 1..1).unwrap();
        assert_eq!(editor.has_saved_title_below("Old", "New"), below);
    }
}

#[test]
fn cancelled_input_does_not_bring_a_forgotten_title_back() {
    let heading = |text: &str| json!({"type":"heading","attrs":{"level":1},"content":[{"type":"text","text":text}]});
    for erased in [false, true] {
        let mut editor = fixture(
            json!({"type":"doc","content":[heading("Old"), heading("New"),
            {"type":"paragraph","content":[{"type":"text","text":"Body"}]}]}),
        );
        editor.document.added_title = editor.document.root.children.get(0).cloned();
        editor.replace(1..4, "Old").unwrap();
        editor.undo().unwrap();
        assert_eq!(editor.remove_added_title("New"), Some(5));
        editor.redo().unwrap();
        assert!(editor.replaced_title().is_some());
        let end = editor.document.units() - 1;
        editor.compose(Some(end - 1..end), "x", 1..1).unwrap();
        if erased {
            editor.compose(None, "", 0..0).unwrap();
        }
        editor.forget_replaced_titles();
        if erased {
            editor.compose(Some(end - 1..end - 1), "x", 1..1).unwrap();
        }
        editor.undo().unwrap();
        assert!(editor.replaced_title().is_none());
    }
}

#[test]
fn removing_an_added_title_keeps_the_edit_cursor_composition_and_undo() {
    let heading = |text: &str| json!({"type":"heading","attrs":{"level":1},"content":[{"type":"text","text":text}]});
    let body = |text: &str| json!({"type":"paragraph","content":[{"type":"text","text":text}]});
    let shown = json!({"type":"doc","content":[heading("Old"), heading("New"), body("Body")]});
    let end = |editor: &EditorModel, block: usize| caret_at(editor, &[block], 4);

    let titled = || {
        let mut editor = fixture(shown.clone());
        editor.document.added_title = editor.document.root.children.get(0).cloned();
        editor
    };

    let mut editor = titled();
    let at = end(&editor, 2);
    editor.select(Selection {
        anchor: at,
        head: at,
    });
    editor.replace(at..at, " edit").unwrap();
    editor.compose(None, "日本", 2..2).unwrap();
    assert_eq!(editor.remove_added_title("Newer"), None);
    assert_eq!(editor.remove_added_title("New"), Some(5));
    assert!(editor.composing());
    editor.compose(None, "日本語", 3..3).unwrap();
    editor.commit_composition();
    editor.replace(editor.selection.range(), "!").unwrap();
    assert_eq!(
        editor.document.root.value(),
        json!({"type":"doc","content":[heading("New"), body("Body edit日本語!")]})
    );
    for _ in 0..3 {
        editor.undo().unwrap();
    }
    assert_eq!(
        editor.document.root.value(),
        json!({"type":"doc","content":[heading("New"), body("Body")]})
    );
    assert_eq!(editor.selection.head, end(&editor, 1));

    let mut lengthened = titled();
    lengthened.replace(4..4, " longer").unwrap();
    let longer = lengthened.document.root.value();
    lengthened.undo().unwrap();
    assert_eq!(lengthened.remove_added_title("New"), Some(5));
    lengthened.redo().unwrap();
    assert_eq!(lengthened.document.root.value(), longer);

    let mut joined = titled();
    joined.replace(4..end(&joined, 2) - 2, "").unwrap();
    let deleted = joined.document.root.value();
    assert!(deleted.to_string().contains("dy"), "{deleted}");
    joined.undo().unwrap();
    assert_eq!(joined.remove_added_title("New"), Some(5));
    joined.redo().unwrap();
    assert_eq!(joined.document.root.value(), deleted);

    let mut retyped = titled();
    retyped.replace(1..4, "").unwrap();
    retyped.replace(1..1, "Old").unwrap();
    assert_eq!(retyped.document.root.value(), shown);
    assert_eq!(retyped.remove_added_title("New"), None);
    retyped.undo().unwrap();
    retyped.undo().unwrap();
    assert_eq!(retyped.remove_added_title("New"), Some(5));
    retyped.redo().unwrap();
    retyped.redo().unwrap();
    assert_eq!(retyped.document.root.value(), shown);
    assert_eq!(retyped.remove_added_title("New"), None);

    let rule = json!({"type":"doc","content":[{"type":"horizontalRule"}]});
    let rule = Document::parse_titled(rule.to_string().into(), Some("Old")).unwrap();
    let mut emptied = EditorModel::new(rule);
    let remove_rule = |editor: &mut EditorModel| {
        let rule = editor.document.root.children.get(1).unwrap().id;
        editor.remove_block_atom(5, rule).unwrap();
    };
    remove_rule(&mut emptied);
    emptied
        .insert_block_atom_at_boundary(5, "horizontalRule", Default::default())
        .unwrap();
    remove_rule(&mut emptied);
    emptied.select(Selection::caret(6));
    emptied.replace(6..6, "New").unwrap();
    emptied.set_block("heading", Some(1)).unwrap();
    assert_eq!(emptied.remove_added_title("New"), Some(5));
    for _ in 0..4 {
        emptied.undo().unwrap();
    }
    assert_eq!(
        emptied.document.root.value(),
        json!({"type":"doc","content":[{"type":"paragraph","content":[]}]})
    );
}

#[test]
fn runtime_mentions_read_all_three_domains_and_cancel() {
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("library.sqlite"),
    })
    .unwrap();
    block_on(ready.receive()).unwrap();
    block_on(runtime.create_note("Zed Session".into()).unwrap().receive()).unwrap();
    block_on(
        runtime
            .read(CancellationToken::new(), |services| async move {
                services
                    .executor
                    .execute(
                        "INSERT INTO humans (id,name) VALUES ('human','Zed Human')".into(),
                        vec![],
                    )
                    .await
                    .unwrap();
                services
                    .executor
                    .execute(
                        "INSERT INTO organizations (id,name) VALUES ('org','Zed Org')".into(),
                        vec![],
                    )
                    .await
                    .unwrap();
                Ok(())
            })
            .unwrap()
            .receive(),
    )
    .unwrap();
    let results = block_on(super::services::mentions(
        runtime.clone(),
        "Zed".into(),
        CancellationToken::new(),
    ))
    .unwrap();
    assert_eq!(results.len(), 3);
    assert!(
        results
            .iter()
            .any(|r| matches!(r.target, MentionTarget::Human(_)))
    );
    assert!(
        results
            .iter()
            .any(|r| matches!(r.target, MentionTarget::Session(_)))
    );
    assert!(
        results
            .iter()
            .any(|r| matches!(r.target, MentionTarget::Organization(_)))
    );
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert!(
        block_on(super::services::mentions(
            runtime.clone(),
            "Zed".into(),
            cancel
        ))
        .is_err()
    );
    block_on(runtime.shutdown()).unwrap();
}

#[test]
fn unreadable_names_leave_only_their_own_entries_out_of_mentions() {
    let directory = tempfile::tempdir().unwrap();
    let start = || {
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        runtime
    };
    let labels = |runtime: &RuntimeHandle, query: &str| {
        block_on(runtime.sync_search().unwrap().receive()).unwrap();
        let note = block_on(super::services::mentions(
            runtime.clone(),
            query.into(),
            CancellationToken::new(),
        ))
        .unwrap();
        let chat = block_on(crate::chat::search::mentions(
            runtime,
            query.into(),
            CancellationToken::new(),
        ))
        .unwrap();
        (
            note.into_iter().map(|item| item.label).collect::<Vec<_>>(),
            chat.into_iter().map(|item| item.label).collect::<Vec<_>>(),
        )
    };
    let stored = |runtime: &RuntimeHandle| {
        let reply = runtime
            .submit(|services| async move {
                Ok(sqlx::query_scalar::<_, Vec<u8>>(
                    "SELECT CAST(title || folder_path AS BLOB) FROM sessions
                     UNION ALL SELECT CAST(name AS BLOB) FROM humans",
                )
                .fetch_all(services.db.pool())
                .await
                .unwrap())
            })
            .unwrap();
        block_on(reply.receive()).unwrap()
    };

    let runtime = start();
    let reply = runtime
        .submit(|services| async move {
            sqlx::raw_sql(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 150)
                 INSERT INTO sessions(id,title,created_at)
                 SELECT printf('a%03d',i),CAST(CAST('Budget 0 budget ' AS BLOB) || x'ff' AS TEXT),'2026-01-01T00:00:00Z' FROM n;
                 INSERT INTO sessions(id,title,folder_path,created_at) VALUES
                 ('b1','Budget 1','','2026-01-02T00:00:00Z'),
                 ('b2','Budget \u{fffd}','','2026-01-03T00:00:00Z'),
                 ('b3','Budget 3','Budget/2026','2026-01-04T00:00:00Z'),
                 ('b4','Budget 4',CAST(CAST('Budget/Old ' AS BLOB) || x'ff' AS TEXT),'2026-01-05T00:00:00Z');
                 INSERT INTO humans(id,name) VALUES
                 ('h0',CAST(CAST('Budget 0 budget ' AS BLOB) || x'ff' AS TEXT)),('h1','Budget owner')",
            )
            .execute(services.db.pool())
            .await
            .unwrap();
            Ok(())
        })
        .unwrap();
    block_on(reply.receive()).unwrap();
    let before = stored(&runtime);
    let check = |runtime: &RuntimeHandle| {
        for (query, chat) in [
            (
                "",
                [
                    "Budget 1",
                    "Budget owner",
                    "Budget",
                    "Budget \u{fffd}",
                    "Budget/2026",
                ],
            ),
            (
                "budget",
                [
                    "Budget",
                    "Budget 1",
                    "Budget owner",
                    "Budget/2026",
                    "Budget \u{fffd}",
                ],
            ),
        ] {
            let note = [
                "Budget 1",
                "Budget 3",
                "Budget 4",
                "Budget owner",
                "Budget \u{fffd}",
            ];
            let found = labels(runtime, query);
            assert_eq!(
                found,
                (note.map(String::from).into(), chat.map(String::from).into())
            );
        }
    };
    check(&runtime);
    block_on(runtime.shutdown()).unwrap();

    let runtime = start();
    check(&runtime);
    assert_eq!(stored(&runtime), before);

    let reply = runtime
        .submit(|services| async move {
            sqlx::raw_sql("ALTER TABLE organizations RENAME TO unavailable")
                .execute(services.db.pool())
                .await
                .unwrap();
            Ok(())
        })
        .unwrap();
    block_on(reply.receive()).unwrap();
    let unchecked = block_on(crate::chat::search::mentions(
        &runtime,
        "budget".into(),
        CancellationToken::new(),
    ))
    .unwrap();
    assert!(
        unchecked.iter().map(|item| item.label.as_str()).eq([
            "Budget",
            "Budget 1",
            "Budget owner",
            "Budget/2026",
            "Budget 3",
        ]),
        "{unchecked:?}"
    );
    block_on(runtime.shutdown()).unwrap();
}

#[test]
fn blank_titles_and_names_never_crowd_named_entries_out_of_note_mentions() {
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("library.sqlite"),
    })
    .unwrap();
    block_on(ready.receive()).unwrap();
    let reply = runtime
        .submit(|services| async move {
            sqlx::raw_sql(
                "INSERT INTO sessions(id,title) VALUES
                 ('s1',''),('s2',' '),('s3','\u{a0}\u{3000}'),('s4','Weekly'),('s5',' Agenda'),('s6','Zeta');
                 INSERT INTO humans(id,name,email) VALUES
                 ('h1','',''),('h2','','kim@example.com'),('h3','Ana Lima',''),('h4','Weekly host','');
                 INSERT INTO organizations(id,name) VALUES ('o1',''),('o2','Acme')",
            )
            .execute(services.db.pool())
            .await
            .unwrap();
            Ok(())
        })
        .unwrap();
    block_on(reply.receive()).unwrap();
    let labels = |query: &str| {
        block_on(super::services::mentions(
            runtime.clone(),
            query.into(),
            CancellationToken::new(),
        ))
        .unwrap()
        .into_iter()
        .map(|item| item.label)
        .collect::<Vec<_>>()
    };
    assert_eq!(
        labels(""),
        [" Agenda", "Acme", "Ana Lima", "Weekly", "Weekly host"]
    );
    assert_eq!(labels("week"), ["Weekly", "Weekly host"]);
    block_on(runtime.shutdown()).unwrap();
}

#[test]
fn document_watch_delivers_revisions_and_unsubscribes_under_backpressure() {
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("library.sqlite"),
    })
    .unwrap();
    block_on(ready.receive()).unwrap();
    let session = block_on(runtime.create_note("Watch".into()).unwrap().receive()).unwrap();
    let cancel = CancellationToken::new();
    let worker_cancel = cancel.clone();
    let worker_runtime = runtime.clone();
    let executor = gpui::TestAppContext::single().executor();
    let (sender, mut receiver) = futures::channel::mpsc::channel(0);
    let document = session.note.as_ref().unwrap().id.clone();
    let watcher = std::thread::spawn(move || {
        block_on(super::services::watch(
            worker_runtime,
            document,
            worker_cancel,
            Default::default(),
            executor,
            sender,
        ));
    });
    let initial = block_on(receiver.next())
        .unwrap()
        .unwrap()
        .into_snapshot()
        .unwrap();
    assert_eq!(initial.body, session.note.unwrap().body);
    let body = model("remote update").document.serialize().unwrap();
    let saved = block_on(
        runtime
            .save_document(desktop_runtime::SaveDocument {
                base: initial,
                body: body.clone(),
            })
            .unwrap()
            .receive(),
    )
    .unwrap();
    let changed = block_on(receiver.next())
        .unwrap()
        .unwrap()
        .into_snapshot()
        .unwrap();
    assert_eq!(changed.body, saved.body);
    assert_eq!(changed.updated_at, saved.updated_at);
    assert_eq!(changed.id, saved.id);
    block_on(
        runtime
            .save_document(desktop_runtime::SaveDocument {
                base: saved,
                body: model("pending delivery").document.serialize().unwrap(),
            })
            .unwrap()
            .receive(),
    )
    .unwrap();
    cancel.cancel();
    watcher.join().unwrap();
    drop(receiver);
    block_on(runtime.shutdown()).unwrap();
}

#[test]
fn attachment_import_catalogues_local_state_and_rolls_back_deleted_session() {
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("library.sqlite"),
    })
    .unwrap();
    block_on(ready.receive()).unwrap();
    let session = block_on(runtime.create_note("Attachments".into()).unwrap().receive()).unwrap();
    let source = directory.path().join("source.txt");
    std::fs::write(&source, "attachment bytes").unwrap();
    let vault = directory.path().join("vault");
    let service = super::AttachmentService::new(runtime.clone(), vault.clone());
    let imported = block_on(service.import(session.summary.id.clone(), source.clone())).unwrap();
    assert_eq!(
        std::fs::read_to_string(imported.path.as_ref()).unwrap(),
        "attachment bytes"
    );
    assert_eq!(imported.mime, "text/plain");
    let resolved = block_on(service.resolve(
        session.summary.id.clone(),
        imported.id.clone(),
        CancellationToken::new(),
    ))
    .unwrap();
    assert_eq!(resolved.size, 16);
    let session_id = session.summary.id.clone();
    let rows = block_on(runtime.read(CancellationToken::new(), move |services| async move {
        Ok(services.executor.execute("SELECT a.id,a.storage_kind,l.availability,a.sha256,a.cloud_sync_enabled FROM session_attachments a JOIN attachment_local_state l ON l.attachment_id=a.id WHERE a.session_id=?".into(), vec![json!(session_id)]).await.unwrap())
    }).unwrap().receive()).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["availability"], "present");
    assert_eq!(rows[0]["storage_kind"], "local_file");
    assert_eq!(rows[0]["sha256"].as_str().unwrap().len(), 64);
    let shared = block_on(service.resolve(
        session.summary.id.clone(),
        rows[0]["id"].as_str().unwrap().into(),
        CancellationToken::new(),
    ))
    .unwrap();
    assert_eq!(shared.path, resolved.path);
    assert!(
        block_on(service.resolve(
            session.summary.id.clone(),
            "../source.txt".into(),
            CancellationToken::new()
        ))
        .is_err()
    );
    let other = block_on(runtime.create_note("Other".into()).unwrap().receive()).unwrap();
    assert!(
        block_on(service.resolve(other.summary.id, imported.id, CancellationToken::new())).is_err()
    );
    let session_id = session.summary.id.clone();
    block_on(
        runtime
            .submit(move |services| async move {
                services
                    .executor
                    .execute(
                        "UPDATE sessions SET deleted_at='2026-01-01' WHERE id=?".into(),
                        vec![json!(session_id)],
                    )
                    .await
                    .unwrap();
                Ok(())
            })
            .unwrap()
            .receive(),
    )
    .unwrap();
    assert!(block_on(service.import(session.summary.id.clone(), source)).is_err());
    assert_eq!(
        anlg_fs_sync_core::FsSyncCore::new(vault)
            .attachment_list(&session.summary.id.0)
            .unwrap()
            .len(),
        1
    );
    block_on(runtime.shutdown()).unwrap();
}

#[test]
fn marks_apply_uniformly_across_containers_without_discarding_future_marks() {
    let mut editor = fixture(json!({"type":"doc","content":[
        {"type":"paragraph","content":[{"type":"text","text":"marked","marks":[{"type":"bold"},{"type":"future","attrs":{"id":3}}]}]},
        {"type":"blockquote","content":[{"type":"paragraph","content":[{"type":"text","text":"plain"}]}]}
    ]}));
    let original = editor.document.root.value();
    editor.select(Selection {
        anchor: 1,
        head: caret_at(&editor, &[1, 0], 5),
    });
    editor.toggle_mark("bold").unwrap();
    for path in [&[0][..], &[1, 0][..]] {
        assert!(
            editor
                .document
                .node(path)
                .unwrap()
                .children
                .get(0)
                .unwrap()
                .marks()
                .iter()
                .any(|m| m["type"] == "bold")
        );
    }
    editor.set_link("https://example.com").unwrap();
    editor.undo().unwrap();
    editor.undo().unwrap();
    assert_eq!(editor.document.root.value(), original);
    assert!(editor.toggle_mark("code").is_err());
    assert_eq!(editor.document.root.value(), original);
}

#[test]
fn arrows_cross_nested_container_boundaries_in_both_directions() {
    let mut editor = fixture(json!({"type":"doc","content":[
        {"type":"paragraph","content":[{"type":"text","text":"one"}]},
        {"type":"bulletList","content":[{"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":"two"}]}]}]},
        {"type":"paragraph","content":[{"type":"text","text":"three"}]}
    ]}));
    let first_end = caret_at(&editor, &[0], 3);
    let nested_start = caret_at(&editor, &[1, 0, 0], 0);
    let nested_end = caret_at(&editor, &[1, 0, 0], 3);
    let last_start = caret_at(&editor, &[2], 0);
    editor.select(Selection::caret(first_end));
    editor.move_grapheme(true, false).unwrap();
    assert_eq!(editor.selection.head, nested_start);
    editor.move_grapheme(false, false).unwrap();
    assert_eq!(editor.selection.head, first_end);
    editor.select(Selection::caret(nested_end));
    editor.move_word(true, false).unwrap();
    assert_eq!(editor.selection.head, last_start);
    editor.move_word(false, false).unwrap();
    assert_eq!(editor.selection.head, nested_end);
}

#[test]
fn row_insertion_extends_vertical_spans_and_preserves_cell_attributes() {
    let mut editor = fixture(json!({"type":"doc","content":[{"type":"table","content":[
        {"type":"tableRow","content":[
            {"type":"tableCell","attrs":{"rowspan":2,"future":"retained"},"content":[{"type":"paragraph","content":[{"type":"text","text":"span"}]}]},
            {"type":"tableCell","content":[{"type":"paragraph","content":[{"type":"text","text":"first"}]}]}
        ]},
        {"type":"tableRow","content":[{"type":"tableCell","content":[{"type":"paragraph","content":[{"type":"text","text":"second"}]}]}]}
    ]}]}));
    let original = editor.document.root.value();
    editor.select(Selection::caret(caret_at(&editor, &[0, 0, 1, 0], 1)));
    editor.table_add_row().unwrap();
    let value = editor.document.root.value();
    assert_eq!(
        value["content"][0]["content"][0]["content"][0]["attrs"]["rowspan"],
        3
    );
    assert_eq!(
        value["content"][0]["content"][0]["content"][0]["attrs"]["future"],
        "retained"
    );
    assert_eq!(
        value["content"][0]["content"][1]["content"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        value["content"][0]["content"][2],
        original["content"][0]["content"][1]
    );
    editor.undo().unwrap();
    assert_eq!(editor.document.root.value(), original);
}

#[test]
fn composition_is_one_undo_and_cancel_restores_selection() {
    let mut editor = model("hello");
    editor.select(Selection::caret(6));
    editor.compose(None, "に", 1..1).unwrap();
    editor.compose(None, "日本", 0..2).unwrap();
    assert_eq!(editor.selection, Selection { anchor: 6, head: 8 });
    editor.commit_composition();
    editor.undo().unwrap();
    assert_eq!(
        editor.document.serialize().unwrap().as_ref(),
        model("hello").document.serialize().unwrap().as_ref()
    );
    editor.redo().unwrap();
    assert!(editor.document.serialize().unwrap().contains("hello日本"));
    editor.compose(None, "語", 1..1).unwrap();
    editor.cancel_composition();
    assert!(editor.document.serialize().unwrap().contains("hello日本"));
}

#[gpui::test]
fn undoing_typed_text_never_takes_a_neighboring_edit_with_it(cx: &mut gpui::TestAppContext) {
    let type_keys = |editor: &mut EditorModel, now: &mut Instant, text: &str| {
        for key in text.chars() {
            *now += Duration::from_millis(100);
            editor
                .type_text_at(editor.selection.range(), &key.to_string(), *now)
                .unwrap();
        }
    };
    type Step = fn(&mut EditorModel, &mut Instant);
    let steps: [(&str, Step); 7] = [
        ("pause", |_, now| *now += Duration::from_millis(400)),
        ("caret away and back", |editor, _| {
            editor.move_grapheme(false, false).unwrap();
            editor.move_grapheme(true, false).unwrap();
        }),
        ("mark at the caret", |editor, _| {
            editor.toggle_mark("bold").unwrap()
        }),
        ("automatic replacement", |editor, now| {
            for key in ["-", ">"] {
                editor
                    .type_text_at(editor.selection.range(), key, *now)
                    .unwrap();
            }
        }),
        ("paste", |editor, _| {
            editor.insert_slice(model("pasted").document, true).unwrap()
        }),
        ("composition", |editor, _| {
            editor.compose(None, "ㅎ", 1..1).unwrap();
            editor.compose(None, "한", 1..1).unwrap();
            editor.commit_composition();
        }),
        ("undo", |editor, _| editor.undo().unwrap()),
    ];
    for (name, step) in steps {
        let mut now = cx.executor().now();
        let mut editor = model("start ");
        editor.move_document_boundary(true, false);
        type_keys(&mut editor, &mut now, "ab 😀");
        step(&mut editor, &mut now);
        let expected = (editor.document.root.value(), editor.selection);
        type_keys(&mut editor, &mut now, "한c");
        let typed = editor.document.root.value();
        editor.undo().unwrap();
        assert_eq!(
            (editor.document.root.value(), editor.selection),
            expected,
            "{name}"
        );
        editor.redo().unwrap();
        assert_eq!(editor.document.root.value(), typed, "{name}");
    }
}

#[test]
fn schema_roundtrip_preserves_unknown_data_after_neighbor_edit() {
    let paragraph = json!({"type":"paragraph","attrs":{"future":9},"content":[
        {"type":"text","text":"edit","vendor":{"x":[1,2]},"marks":[
            {"type":"bold"},{"type":"italic"},{"type":"underline"},{"type":"strike"},
            {"type":"highlight"},{"type":"future-mark","attrs":{"opaque":true}}
        ]},
        {"type":"hardBreak"},{"type":"mention-@","attrs":{"id":"person","type":"human","label":"名字"}},
        {"type":"appLink","attrs":{"provider":"github","resourceId":"123","label":"issue"}}
    ]});
    let node_types = [
        "horizontalRule",
        "image",
        "fileAttachment",
        "session",
        "clip",
    ];
    let mut blocks = vec![paragraph.clone()];
    for kind in node_types {
        blocks
            .push(json!({"type":kind,"attrs":{"attachmentId":"portable","future": {"keep":true}}}));
    }
    for level in 1..=6 {
        blocks.push(json!({"type":"heading","attrs":{"level":level},"content":[{"type":"text","text":"Title"}]}));
    }
    blocks.push(json!({"type":"codeBlock","content":[{"type":"text","text":"code\n日本"}]}));
    blocks.push(json!({"type":"blockquote","content":[paragraph.clone()]}));
    blocks.push(json!({"type":"orderedList","attrs":{"start":7},"content":[{"type":"listItem","content":[paragraph.clone(),{"type":"bulletList","content":[{"type":"listItem","content":[paragraph.clone()]}]}]}]}));
    blocks.push(json!({"type":"taskList","content":[{"type":"taskItem","attrs":{"taskId":"task","taskItemId":"item","status":"pending","checked":false},"content":[paragraph.clone()]}]}));
    blocks.push(json!({"type":"table","content":[{"type":"tableRow","content":[{"type":"tableHeader","attrs":{"colspan":2,"rowspan":1,"colwidth":[100,140]},"content":[paragraph.clone()]},{"type":"tableCell","attrs":{"colspan":1,"rowspan":2,"colwidth":null},"content":[paragraph]}]}]}));
    blocks.push(json!({"type":"opaque-future","attrs":{"keep":"exact"},"content":[{"type":"text","text":"hidden extension"}]}));
    let original = json!({"type":"doc","futureRoot":[false,42],"content":blocks});
    let bytes: Arc<str> = format!(" \n{}\n", original).into();
    let document = Document::parse(bytes.clone()).unwrap();
    assert!(Arc::ptr_eq(&bytes, &document.serialize().unwrap()));
    let mut editor = EditorModel::new(document);
    editor.replace(2..2, "X").unwrap();
    let changed: Value = serde_json::from_str(&editor.document.serialize().unwrap()).unwrap();
    assert_eq!(changed["futureRoot"], original["futureRoot"]);
    assert_eq!(
        changed["content"][0]["attrs"],
        original["content"][0]["attrs"]
    );
    assert_eq!(
        changed["content"][0]["content"][0]["vendor"],
        original["content"][0]["content"][0]["vendor"]
    );
    assert_eq!(
        changed["content"][0]["content"][0]["marks"],
        original["content"][0]["content"][0]["marks"]
    );
    for index in 1..original["content"].as_array().unwrap().len() {
        assert_eq!(changed["content"][index], original["content"][index]);
    }
}

#[test]
fn malformed_document_never_becomes_an_editable_blank() {
    for body in [
        "oops",
        "null",
        "{}",
        r#"{"type":"doc","content":[]}"#,
        r#"{"type":"doc","content":[{"type":"paragraph","content":[{"type":"heading"}]}]}"#,
        r#"{"type":"doc","content":[{"type":"paragraph","marks":false}]}"#,
    ] {
        assert!(Document::parse(body.into()).is_err(), "{body}");
    }
}

#[test]
fn utf16_boundaries_and_large_text_pieces() {
    assert_eq!(utf8("a😀文", 3).unwrap(), 5);
    assert!(utf8("a😀文", 2).is_err());
    let text = Text::new(&"😀é漢".repeat(20_000));
    let original = text.as_string();
    let (a, b) = text.split(40_002).unwrap();
    assert_eq!(a.concat(&b).as_string(), original);
    assert!(text.split(40_001).is_err());
}

#[test]
fn grapheme_navigation_handles_combining_emoji_rtl_and_cjk() {
    for cluster in ["e\u{301}", "👨‍👩‍👧‍👦", "🇯🇵", "😀", "ש\u{5b8}", "漢"]
    {
        let mut editor = model(&format!("a{cluster}b"));
        editor.select(Selection::caret(2));
        editor.move_grapheme(true, false).unwrap();
        assert_eq!(
            editor.selection.head,
            2 + cluster.encode_utf16().count(),
            "{cluster}"
        );
        editor.delete(false).unwrap();
        assert!(editor.document.serialize().unwrap().contains("\"ab\""));
        editor.undo().unwrap();
        assert!(editor.document.serialize().unwrap().contains(cluster));
    }
}

#[test]
fn reversed_multiblock_selection_and_undo_preserve_fields() {
    let doc = json!({"type":"doc","content":[{"type":"paragraph","attrs":{"x":1},"content":[{"type":"text","text":"abc"}]},{"type":"paragraph","attrs":{"x":2},"content":[{"type":"text","text":"def"}]}]});
    let mut editor = EditorModel::new(Document::parse(doc.to_string().into()).unwrap());
    editor.select(Selection { anchor: 8, head: 2 });
    assert_eq!(
        clipboard::copy(&editor.document, editor.selection, "note")
            .unwrap()
            .text,
        "bc\n\nde"
    );
    editor.replace(editor.selection.range(), "X").unwrap();
    assert_eq!(
        editor.document.root.value()["content"][0]["content"][0]["text"],
        "aXf"
    );
    editor.undo().unwrap();
    assert_eq!(editor.document.root.value(), doc);
    assert_eq!(editor.selection, Selection { anchor: 8, head: 2 });
}

#[test]
fn link_is_noninclusive_but_unknown_marks_survive_typing() {
    let doc = json!({"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"web","marks":[{"type":"link","attrs":{"href":"https://example.com","target":"_blank"}},{"type":"future"}]}]}]});
    let mut editor = EditorModel::new(Document::parse(doc.to_string().into()).unwrap());
    editor.replace(4..4, "!").unwrap();
    let value = editor.document.root.value();
    assert_eq!(
        value["content"][0]["content"][1]["marks"],
        json!([{"type":"future"}])
    );
    assert!(clipboard::openable_link("HTTPS://example.com"));
    for link in [
        "javascript:alert(1)",
        "file:///etc/passwd",
        "https://",
        "http://a\nb",
    ] {
        assert!(!clipboard::openable_link(link));
    }
}

#[test]
fn rich_clipboard_preserves_marks_and_portable_attachment_metadata() {
    let original = json!({"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"bold","marks":[{"type":"bold"}]}]},{"type":"image","attrs":{"attachmentId":"img-1","alt":"[a](b)","editorWidth":80}}]});
    let document = Document::parse(original.to_string().into()).unwrap();
    let payload = clipboard::copy(
        &document,
        Selection {
            anchor: 0,
            head: document.units(),
        },
        "note",
    )
    .unwrap();
    assert!(payload.text.contains("![\\[a\\]\\(b\\)]()"));
    let (fragment, open) = clipboard::parse_slice(&payload.metadata, "note").unwrap();
    assert!(!open);
    let mut editor = model("replace");
    editor.select(Selection {
        anchor: 0,
        head: editor.document.units(),
    });
    editor.insert_slice(fragment, open).unwrap();
    assert_eq!(editor.document.root.value(), original);
    assert!(!editor.document.serialize().unwrap().contains("file://"));
}

#[test]
fn whole_document_cut_paste_preserves_structure_and_undo() {
    for content in [
        json!([{"type":"paragraph","content":[{"type":"text","text":"ABCBC"}]}]),
        json!([
            {"type":"heading","attrs":{"level":2},"content":[{"type":"text","text":"日本語 😀"}]},
            {"type":"paragraph","content":[]},
            {"type":"paragraph","content":[{"type":"text","text":"bold","marks":[{"type":"bold"}]}]},
            {"type":"bulletList","content":[{"type":"listItem","content":[
                {"type":"paragraph","content":[{"type":"text","text":"nested"}]}
            ]}]},
            {"type":"taskList","content":[{"type":"taskItem","attrs":{"taskId":"task","taskItemId":"item"},
                "content":[{"type":"paragraph","content":[{"type":"text","text":"ship"}]}]}]}
        ]),
    ] {
        let mut editor = fixture(json!({"type":"doc","content":content}));
        let original = editor.document.root.value();
        for _ in 0..3 {
            editor.select(Selection {
                anchor: 0,
                head: editor.document.units(),
            });
            let payload = clipboard::copy(&editor.document, editor.selection, "note").unwrap();
            editor.replace(editor.selection.range(), "").unwrap();
            let empty = editor.document.root.value();
            let (fragment, open) = clipboard::parse_slice(&payload.metadata, "note").unwrap();
            editor.insert_slice(fragment, open).unwrap();
            assert_eq!(editor.document.root.value(), original);
            assert_eq!(
                editor.selection,
                Selection::caret(editor.document.edge_caret(true))
            );
            editor.undo().unwrap();
            assert_eq!(editor.document.root.value(), empty);
            editor.undo().unwrap();
            assert_eq!(editor.document.root.value(), original);
            editor.redo().unwrap();
            assert_eq!(editor.document.root.value(), empty);
            editor.redo().unwrap();
            assert_eq!(editor.document.root.value(), original);
        }
    }
}

#[test]
fn pasted_tasks_get_identities_of_their_own() {
    let mut editor = fixture(json!({"type":"doc","content":[
        {"type":"paragraph","content":[{"type":"text","text":"intro"}]},
        {"type":"taskList","content":[{"type":"taskItem","attrs":{"taskId":"task","taskItemId":"item"},
            "content":[{"type":"paragraph","content":[{"type":"text","text":"ship"}]}]}]}
    ]}));
    let everything = Selection {
        anchor: 0,
        head: editor.document.units(),
    };
    let payload = clipboard::copy(&editor.document, everything, "note").unwrap();
    let (fragment, open) = clipboard::parse_slice(&payload.metadata, "note").unwrap();
    editor.select(Selection::caret(caret_at(&editor, &[0], 5)));
    editor.insert_slice(fragment, open).unwrap();
    let tasks = super::tasks::extract(&editor.document.root.value());
    assert_eq!(tasks.len(), 2);
    assert!(tasks.iter().any(|task| task.id == "task"));
    let (elsewhere, _) = clipboard::parse_slice(&payload.metadata, "other").unwrap();
    let tasks = super::tasks::extract(&elsewhere.root.value());
    assert!(tasks.len() == 1 && tasks[0].id != "task");
}

#[test]
fn rich_inline_paste_inherits_slice_marks_without_losing_surroundings() {
    let mut source = model("bold");
    source.select(Selection { anchor: 1, head: 5 });
    source.toggle_mark("bold").unwrap();
    let payload = clipboard::copy(&source.document, source.selection, "source").unwrap();
    let mut destination = model("ab");
    destination.select(Selection::caret(2));
    let (fragment, open) = clipboard::parse_slice(&payload.metadata, "destination").unwrap();
    destination.insert_slice(fragment, open).unwrap();
    let value = destination.document.root.value();
    assert_eq!(value["content"][0]["content"][1]["text"], "bold");
    assert_eq!(
        value["content"][0]["content"][1]["marks"][0]["type"],
        "bold"
    );
}

#[test]
fn list_split_indent_and_outdent_keep_identity_and_ordered_start() {
    let doc = json!({"type":"doc","content":[{"type":"orderedList","attrs":{"start":7,"future":true},"content":[{"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":"one"}]}]},{"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":"two"}]}]}]}]});
    let mut editor = EditorModel::new(Document::parse(doc.to_string().into()).unwrap());
    editor.select(Selection::caret(10));
    let id = editor.document.resolve(10).unwrap().node.id;
    editor.indent_list(false).unwrap();
    assert_eq!(
        editor
            .document
            .resolve(editor.selection.head)
            .unwrap()
            .node
            .id,
        id
    );
    editor.indent_list(true).unwrap();
    assert_eq!(editor.document.root.value(), doc);
    assert_eq!(editor.selection.head, 10);
    editor.split_block().unwrap();
    assert_eq!(
        editor.document.root.value()["content"][0]["attrs"]["start"],
        7
    );
    assert_eq!(
        editor.document.root.children.get(0).unwrap().children.len(),
        3
    );
}

#[test]
fn outdent_drops_only_a_plain_parent_item_it_left_without_content() {
    let paragraph = |text| json!({"type":"paragraph","content":[{"type":"text","text":text}]});
    let item = |content: Vec<Value>| json!({"type":"listItem","content":content});
    let numbered = |start, content: Vec<Value>| json!({"type":"orderedList","attrs":{"start":start},"content":content});
    let around = |rows: Vec<Value>| {
        let mut content = vec![item(vec![paragraph("above")])];
        content.extend(rows);
        content.push(item(vec![paragraph("below")]));
        json!({"type":"doc","content":[numbered(3, content)]})
    };
    let next = || numbered(1, vec![item(vec![paragraph("next")])]);
    let rows = || {
        numbered(
            1,
            vec![item(vec![paragraph("row")]), item(vec![paragraph("next")])],
        )
    };
    let lifted = item(vec![paragraph("row"), next()]);
    let blank = json!({"type":"paragraph"});
    let labelled =
        |content: Vec<Value>| json!({"type":"listItem","attrs":{"label":"kept"},"content":content});
    for (parent, path, expected) in [
        (
            item(vec![rows()]),
            vec![0, 1, 0, 0, 0],
            vec![lifted.clone()],
        ),
        (
            item(vec![blank.clone(), rows()]),
            vec![0, 1, 1, 0, 0],
            vec![item(vec![blank]), lifted.clone()],
        ),
        (
            labelled(vec![rows()]),
            vec![0, 1, 0, 0, 0],
            vec![labelled(vec![]), lifted],
        ),
    ] {
        let original = around(vec![parent]);
        let row = expected.len();
        let expected = around(expected);
        for command in [
            (|editor| editor.indent_list(true)) as fn(&mut EditorModel) -> Result<(), String>,
            |editor| editor.toggle_list("orderedList"),
        ] {
            let mut editor = fixture(original.clone());
            editor.select(Selection::caret(caret_at(&editor, &path, 2)));
            command(&mut editor).unwrap();
            assert_eq!(editor.document.root.value(), expected);
            assert_eq!(
                editor.selection,
                Selection::caret(caret_at(&editor, &[0, row, 0], 2))
            );
            editor.undo().unwrap();
            assert_eq!(editor.document.root.value(), original);
        }
    }
    let task = |id, content: Vec<Value>| {
        json!({"type":"taskItem","attrs":{
            "taskId":id,"taskItemId":id,"status":"done","checked":true
        },"content":content})
    };
    let tasks = |content: Vec<Value>| json!({"type":"taskList","content":content});
    let child = task("child", vec![paragraph("row")]);
    let mut editor = fixture(json!({"type":"doc","content":[
        tasks(vec![task("parent", vec![tasks(vec![child.clone()])])])
    ]}));
    editor.select(Selection::caret(caret_at(&editor, &[0, 0, 0, 0, 0], 2)));
    editor.indent_list(true).unwrap();
    assert_eq!(
        editor.document.root.value()["content"],
        json!([tasks(vec![task("parent", vec![]), child])])
    );
}

#[test]
fn code_block_exit_and_readonly_protection() {
    let mut editor = model("code\n");
    editor.set_block("codeBlock", None).unwrap();
    editor.select(Selection::caret(6));
    editor.split_block().unwrap();
    assert_eq!(editor.document.root.children.len(), 2);
    assert_eq!(
        editor
            .document
            .resolve(editor.selection.head)
            .unwrap()
            .node
            .kind(),
        "paragraph"
    );
    editor.read_only = true;
    assert!(editor.replace(editor.selection.range(), "no").is_err());
    assert!(editor.undo().is_err());
    editor.select(Selection { anchor: 4, head: 1 });
    assert_eq!(editor.selection.range(), 1..4);
}

#[test]
fn mention_generation_rejects_stale_errors_and_dismissed_results() {
    let mut mentions = MentionResults::default();
    let stale = mentions.begin();
    let current = mentions.begin();
    assert!(!mentions.resolve(stale, Err("old".into())));
    let results = (0..10)
        .map(|n| MentionCandidate {
            label: n.to_string(),
            target: MentionTarget::Human(n.to_string()),
        })
        .collect();
    assert!(mentions.resolve(current, Ok(results)));
    assert_eq!(mentions.candidates.len(), 5);
    mentions.dismiss();
    assert!(!mentions.resolve(current, Err("late".into())));
    assert!(mentions.error.is_none());
}

#[test]
fn attachment_resize_preserves_identity_and_clamps_width() {
    let mut editor = EditorModel::new(Document::parse(json!({"type":"doc","content":[{"type":"image","attrs":{"attachmentId":"stable","editorWidth":80,"future":true}}]}).to_string().into()).unwrap());
    editor
        .update_node_attrs(
            &[0],
            serde_json::Map::from_iter([("editorWidth".into(), json!(130))]),
        )
        .unwrap();
    let attrs = editor.document.root.value()["content"][0]["attrs"].clone();
    assert_eq!(
        attrs,
        json!({"attachmentId":"stable","editorWidth":100.0,"future":true})
    );
    assert!(
        editor
            .update_node_attrs(
                &[0],
                serde_json::Map::from_iter([("path".into(), json!("/home/user/private"))])
            )
            .is_err()
    );
}

#[test]
fn projection_utf16_mapping_and_unknown_node_visibility() {
    let editor = model("a😀漢");
    let projected = ProjectedBlock::build(editor.document.root.children.get(0).unwrap().clone());
    let row = &projected.rows[0];
    assert_eq!(row.position(5), 4);
    assert_eq!(row.byte(4), Some(5));
    let document = Document::parse(r#"{"type":"doc","content":[{"type":"future-node","content":[{"type":"text","text":"retained"}]}]}"#.into()).unwrap();
    let projected = ProjectedBlock::build(document.root.children.get(0).unwrap().clone());
    assert!(projected.rows[0].text.contains("Unsupported future-node"));
}

#[test]
fn comment_range_mapping_drops_deleted_anchors() {
    let map = Mapping {
        old: 4..7,
        inserted: 0,
    };
    assert_eq!(map.map_anchor(4..7), None);
    assert_eq!(map.map_anchor(8..12), Some(5..9));
    assert_eq!(map.map_anchor(1..3), Some(1..3));
}

#[test]
fn native_text_range_uses_pm_structural_utf16_units() {
    let document = Document::parse(json!({"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"😀"}]},{"type":"paragraph","content":[{"type":"text","text":"漢"}]}]}).to_string().into()).unwrap();
    assert_eq!(
        clipboard::text_for_range(&document, 0..document.units()).unwrap(),
        "\n😀\n\n漢\n"
    );
    assert!(clipboard::text_for_range(&document, 1..2).is_err());
}

#[test]
fn punctuation_respects_code_context_and_keeps_one_history_step() {
    let mut editor = model("a-");
    editor.select(Selection::caret(3));
    editor.type_text(3..3, "-").unwrap();
    assert_eq!(
        editor.document.root.value()["content"][0]["content"][0]["text"],
        "a—"
    );
    editor.undo().unwrap();
    assert_eq!(
        editor.document.root.value()["content"][0]["content"][0]["text"],
        "a-"
    );
    editor.set_block("codeBlock", None).unwrap();
    editor.type_text(3..3, "-").unwrap();
    assert_eq!(
        editor.document.root.value()["content"][0]["content"][0]["text"],
        "a--"
    );
    let mut editor = model("..");
    editor.type_text(3..3, ".").unwrap();
    assert_eq!(
        editor.document.root.value()["content"][0]["content"][0]["text"],
        "…"
    );
}

#[test]
fn atomic_mention_and_attachment_insertions_are_portable_and_undoable() {
    let mut editor = model("@Jo");
    editor.select(Selection { anchor: 1, head: 4 });
    editor
        .insert_inline_atom(
            "mention-@",
            serde_json::Map::from_iter([
                ("id".into(), json!("person")),
                ("type".into(), json!("human")),
                ("label".into(), json!("John")),
            ]),
        )
        .unwrap();
    assert_eq!(
        editor.document.root.value()["content"][0]["content"][0]["attrs"]["id"],
        "person"
    );
    editor
        .insert_block_atom(
            "image",
            serde_json::Map::from_iter([("attachmentId".into(), json!("attachment"))]),
        )
        .unwrap();
    assert_eq!(
        editor.document.root.value()["content"][1]["attrs"]["attachmentId"],
        "attachment"
    );
    assert_eq!(editor.document.root.children.len(), 3);
    editor.undo().unwrap();
    editor.undo().unwrap();
    assert_eq!(
        editor.document.root.value()["content"][0]["content"][0]["text"],
        "@Jo"
    );
    editor.select(Selection::caret(4));
    assert!(
        editor
            .insert_block_atom(
                "image",
                serde_json::Map::from_iter([("src".into(), json!("file:///private"))])
            )
            .is_err()
    );
}

#[test]
fn failed_structural_transaction_restores_text_selection_and_history() {
    let mut editor = model("/quote");
    editor.select(Selection::caret(7));
    let before = editor.document.serialize().unwrap();
    let revision = editor.revision;
    let result = editor.transaction(|model| {
        model.replace(1..7, "")?;
        Err("Service cannot allocate task identity".into())
    });
    assert!(result.is_err());
    assert_eq!(editor.revision, revision);
    assert_eq!(editor.document.serialize().unwrap(), before);
    assert_eq!(editor.selection, Selection::caret(7));
    editor
        .transaction(|model| {
            model.replace(1..7, "")?;
            model.wrap_block("blockquote")
        })
        .unwrap();
    editor.undo().unwrap();
    assert_eq!(editor.document.serialize().unwrap(), before);
}

#[test]
fn edits_nested_too_deeply_to_save_are_refused_and_change_nothing() {
    type Edit = fn(&mut EditorModel) -> Result<(), String>;
    let demo = json!({"type":"paragraph","content":[{"type":"text","text":"Demo"}]});
    let linked = json!({"type":"paragraph","content":[
        {"type":"text","text":"Link","marks":[{"type":"link","attrs":{"href":"https://example.com"}}]}
    ]});
    let item = json!({"type":"listItem","content":[demo]});
    let list = json!({"type":"bulletList","content":[item, item]});
    let empty = json!({"type":"paragraph"});
    let edits: [(&str, usize, &Value, Option<&Value>, Edit); 9] = [
        ("indent", 57, &list, None, |editor| {
            editor.indent_list(false)
        }),
        ("list", 59, &demo, None, |editor| {
            editor.wrap_block("bulletList")
        }),
        ("quote", 60, &demo, None, |editor| {
            editor.wrap_block("blockquote")
        }),
        ("bold", 60, &demo, None, |editor| editor.toggle_mark("bold")),
        ("link", 59, &demo, None, |editor| {
            editor.set_link("https://example.com")
        }),
        ("paste", 57, &demo, None, |editor| {
            let mut nested = model("");
            nested.wrap_block("bulletList")?;
            nested.wrap_block("bulletList")?;
            nested.type_text(nested.selection.range(), "Demo")?;
            editor.insert_slice(nested.document, false)
        }),
        ("typing", 61, &empty, None, |editor| {
            editor.type_text(editor.selection.range(), "a")
        }),
        ("composition", 61, &empty, None, |editor| {
            editor.compose(None, "한", 1..1)?;
            editor.commit_composition();
            Ok(())
        }),
        ("join", 59, &demo, Some(&linked), |editor| {
            editor.delete(false)
        }),
    ];
    for (name, deepest, block, after, edit) in edits {
        for refused in [false, true] {
            let nested = (0..deepest + usize::from(refused)).fold(
                block.clone(),
                |block, _| json!({"type":"blockquote","content":[block]}),
            );
            let content: Vec<_> = [&demo, &nested].into_iter().chain(after).collect();
            let mut editor = fixture(json!({"type":"doc","content":content}));
            editor.replace(1..1, "Redo ").unwrap();
            editor.undo().unwrap();
            editor.move_document_boundary(true, false);
            let end = editor.selection.head;
            editor.select(match name {
                "bold" | "link" => Selection {
                    anchor: end - 4,
                    head: end,
                },
                "join" => Selection::caret(end - 4),
                _ => Selection::caret(end),
            });
            let state = |editor: &EditorModel| {
                let body = editor.document.serialize_for_save().unwrap();
                (body, editor.selection, editor.revision)
            };
            let before = state(&editor);
            let result = edit(&mut editor);
            assert_eq!(result.is_err(), refused, "{name}: {result:?}");
            Document::parse(state(&editor).0).expect(name);
            if refused {
                assert_eq!(state(&editor), before, "{name}");
                editor.redo().unwrap();
                assert!(editor.document.serialize().unwrap().contains("Redo Demo"));
            }
        }
    }
}

#[gpui::test]
fn a_refused_insertion_elsewhere_leaves_the_cursor_where_it_was(cx: &mut gpui::TestAppContext) {
    let quoted = |levels: usize, block: Value| {
        (0..levels).fold(
            block,
            |block, _| json!({"type":"blockquote","content":[block]}),
        )
    };
    let demo = json!({"type":"paragraph","content":[{"type":"text","text":"Demo"}]});
    let mut mention = fixture(json!({"type":"doc","content":[quoted(61, demo.clone())]}));
    mention.move_document_boundary(true, false);
    let end = mention.selection;
    let typed = Selection {
        anchor: end.head - 4,
        head: end.head,
    };
    mention
        .edit_at(typed, |model| {
            model.insert_inline_atom(
                "mention-@",
                serde_json::Map::from_iter([("id".into(), json!("demo"))]),
            )
        })
        .unwrap_err();
    assert_eq!(mention.selection, end);

    let now = cx.executor().now();
    mention.type_text_at(end.range(), "a", now).unwrap();
    let after = mention.selection;
    mention
        .edit_at(typed, |model| model.wrap_block("blockquote"))
        .unwrap_err();
    mention.type_text_at(after.range(), "b", now).unwrap();
    mention.undo().unwrap();
    assert_eq!(mention.selection, end);

    mention.type_text_at(end.range(), "a", now).unwrap();
    mention.delete(true).unwrap();
    mention.type_text_at(after.range(), "b", now).unwrap();
    mention.undo().unwrap();
    assert_eq!(mention.selection, end);

    let mut title = fixture(json!({"type":"doc","content":[
        quoted(62, json!({"type":"paragraph"})), demo
    ]}));
    title.move_document_boundary(true, false);
    let end = title.selection;
    title.insert_text_at_start("Title").unwrap_err();
    assert_eq!(title.selection, end);
}

#[test]
fn a_refused_edit_keeps_the_typing_style_and_the_undoable_shortcut() {
    let quoted = |levels: usize, block: Value| {
        (0..levels).fold(
            block,
            |block, _| json!({"type":"blockquote","content":[block]}),
        )
    };
    let linked = json!({"type":"paragraph","content":[
        {"type":"text","text":"Link","marks":[{"type":"link","attrs":{"href":"https://example.com"}}]}
    ]});
    let demo = json!({"type":"paragraph","content":[{"type":"text","text":"Demo"}]});
    let mut styled = fixture(json!({"type":"doc","content":[quoted(60, demo), linked]}));
    styled.move_document_boundary(true, false);
    let start = styled.selection.head - 4;
    styled.select(Selection::caret(start));
    styled.toggle_mark("bold").unwrap();
    styled.delete(false).unwrap_err();
    assert_eq!(styled.selection, Selection::caret(start));
    styled.type_text(styled.selection.range(), "s").unwrap();
    styled.select(Selection {
        anchor: start,
        head: start + 1,
    });
    assert!(styled.mark_active("bold"));

    let mut shortcut = fixture(json!({"type":"doc","content":[
        quoted(61, json!({"type":"paragraph"}))
    ]}));
    shortcut.move_document_boundary(true, false);
    for text in [">", " "] {
        shortcut
            .type_text(shortcut.selection.range(), text)
            .unwrap();
    }
    shortcut
        .type_text(shortcut.selection.range(), "a")
        .unwrap_err();
    shortcut.compose(None, "ㅎ", 1..1).unwrap_err();
    shortcut.compose(None, "", 0..0).unwrap();
    assert!(!shortcut.composing());
    shortcut.backspace_smart(true).unwrap();
    assert!(
        shortcut
            .document
            .serialize()
            .unwrap()
            .contains(r#""text":"> ""#)
    );
}

#[test]
fn text_refused_after_an_erased_composition_leaves_the_keys_working() {
    let quoted = (0..61).fold(
        json!({"type":"paragraph"}),
        |block, _| json!({"type":"blockquote","content":[block]}),
    );
    let mut editor = fixture(json!({"type":"doc","content":[quoted]}));
    editor.move_document_boundary(true, false);
    editor.compose(None, "ㅎ", 1..1).unwrap();
    editor.compose(None, "", 0..0).unwrap();
    editor.toggle_mark("bold").unwrap();
    editor.compose(None, "ㅎ", 1..1).unwrap_err();
    assert!(!editor.composing());
    editor.compose(None, "ㅎ", 1..1).unwrap_err();
    editor
        .type_text(editor.selection.range(), "한")
        .unwrap_err();
    assert!(!editor.composing());

    let quoted = (0..61).fold(
        json!({"type":"paragraph","content":[{"type":"text","text":"old"}]}),
        |block, _| json!({"type":"blockquote","content":[block]}),
    );
    let mut editor = fixture(json!({"type":"doc","content":[quoted]}));
    editor.move_document_boundary(false, false);
    editor.move_document_boundary(true, true);
    let selected = editor.selection;
    let before = editor.document.serialize().unwrap();
    editor.compose(None, "ㅎ", 1..1).unwrap();
    editor.compose(None, "", 0..0).unwrap();
    editor.toggle_mark("bold").unwrap();
    editor.compose(None, "ㅎ", 1..1).unwrap_err();
    editor.compose(None, "", 0..0).unwrap();
    editor
        .type_text(editor.selection.range(), "한")
        .unwrap_err();
    assert!(!editor.composing());
    editor.undo().unwrap();
    assert_eq!(editor.document.serialize().unwrap(), before);
    assert_eq!(editor.selection, selected);
}

#[test]
fn clearing_a_refused_composition_keeps_the_selected_text() {
    let quoted = (0..62).fold(
        json!({"type":"paragraph"}),
        |block, _| json!({"type":"blockquote","content":[block]}),
    );
    let mut editor = fixture(json!({"type":"doc","content":[
        quoted,
        {"type":"paragraph","content":[{"type":"text","text":"Demo"}]}
    ]}));
    editor.move_document_boundary(false, false);
    let start = editor.selection.head;
    editor.move_document_boundary(true, false);
    let selected = Selection {
        anchor: start,
        head: editor.selection.head,
    };
    editor.select(selected);
    let before = editor.document.serialize().unwrap();
    editor.compose(None, "ㅎ", 1..1).unwrap_err();
    editor.compose(None, "", 0..0).unwrap();
    assert!(!editor.composing());
    assert_eq!(editor.selection, selected);
    assert_eq!(editor.document.serialize().unwrap(), before);
}

#[test]
fn saved_attachments_match_portable_url_normalization() {
    let value = json!({"type":"doc","content":[
        {"type":"image","attrs":{"attachmentId":"id","src":"asset://localhost/private/file.png","path":"/private/file.png","editorWidth":80,"future":true}},
        {"type":"future-node","attrs":{"path":"opaque path preserved"}}
    ]});
    let document = Document::parse(value.to_string().into()).unwrap();
    let saved: Value = serde_json::from_str(&document.serialize_for_save().unwrap()).unwrap();
    assert_eq!(
        saved["content"][0]["attrs"],
        json!({"attachmentId":"id","editorWidth":80,"future":true})
    );
    assert_eq!(saved["content"][1], value["content"][1]);
    assert_eq!(document.root.value(), value);
    let document = Document::parse(json!({"type":"doc","content":[{"type":"image","attrs":{"src":"file:///private/file.png"}}]}).to_string().into()).unwrap();
    assert!(document.serialize_for_save().is_err());
}

#[test]
fn unicode_edits_match_a_flat_text_oracle() {
    let mut editor = model("seed😀");
    let mut expected = String::from("seed😀");
    let mut seed = 27u64;
    for step in 0..500 {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        let mut boundaries: Vec<_> = expected.char_indices().map(|(index, _)| index).collect();
        boundaries.push(expected.len());
        let a = (seed as usize) % boundaries.len();
        let b = ((seed >> 32) as usize) % boundaries.len();
        let start = boundaries[a.min(b)];
        let end = boundaries[a.max(b)];
        let insert = ["é", "👩‍💻", "漢字", "שלום", "", "x"][step % 6];
        let from = 1 + expected[..start].encode_utf16().count();
        let to = 1 + expected[..end].encode_utf16().count();
        editor.replace(from..to, insert).unwrap();
        expected.replace_range(start..end, insert);
        assert_eq!(
            super::document::inline_text(&editor.document.root.children.get(0).unwrap().children),
            expected
        );
    }
}

#[test]
#[ignore = "Run explicitly with --release --ignored --nocapture; editor model microbenchmark only"]
fn measured_editor_workload() {
    for count in [100, 1000, 10_000] {
        let fixture = json!({"type":"doc","content": (0..count).map(|i| json!({"type":"paragraph","content":[{"type":"text","text":format!("Block {i}: 中文 😀 é")}]})).collect::<Vec<_>>()});
        let bytes = fixture.to_string();
        for trial in 0..6 {
            let mut editor = EditorModel::new(Document::parse(bytes.clone().into()).unwrap());
            let before = editor
                .document
                .root
                .children
                .get(count - 1)
                .unwrap()
                .clone();
            let start = Instant::now();
            for _ in 0..2000 {
                editor.replace(1..1, "x").unwrap();
            }
            let edit_ns = start.elapsed().as_nanos();
            assert!(Arc::ptr_eq(
                &before,
                editor.document.root.children.get(count - 1).unwrap()
            ));
            let start = Instant::now();
            for _ in 0..2000 {
                editor.undo().unwrap();
            }
            let undo_ns = start.elapsed().as_nanos();
            assert_eq!(editor.document.root.value(), fixture);
            println!(
                "model_microbench blocks={count} trial={trial} warmup={} source_bytes={} edits=2000 edit_total_ns={edit_ns} undo_total_ns={undo_ns} unaffected_node_shared=true",
                trial == 0,
                bytes.len()
            );
        }
    }
}

#[test]
fn toolbar_marks_are_active_when_any_selected_text_has_them() {
    let mut model = fixture(
        json!({"type":"doc","content":[{"type":"paragraph","content":[
            {"type":"text","text":"plain "},
            {"type":"text","marks":[{"type":"bold"}],"text":"bold"}
        ]}]}),
    );
    model.select(Selection { anchor: 1, head: 4 });
    assert!(!model.mark_active("bold"));
    model.select(Selection {
        anchor: 1,
        head: 11,
    });
    assert!(model.mark_active("bold"));
    assert!(!model.mark_active("italic"));
}

#[test]
fn double_and_triple_click_select_word_and_block() {
    let mut model = fixture(json!({"type":"doc","content":[
        {"type":"paragraph","content":[{"type":"text","text":"Ship the 日本 release"}]}
    ]}));
    model.select_word_at(7).unwrap();
    assert_eq!((model.selection.anchor, model.selection.head), (6, 9));
    model.select_word_at(15).unwrap();
    assert_eq!((model.selection.anchor, model.selection.head), (13, 20));
    model.select_block_at(3).unwrap();
    assert_eq!((model.selection.anchor, model.selection.head), (1, 20));
}

#[test]
fn image_metadata_html_width_clamping_and_trailing_paragraphs_match_parity() {
    use super::document::{
        image_accessible_label, parse_image_metadata, parse_image_title_metadata,
    };

    assert_eq!(
        parse_image_title_metadata(Some("char-editor-width=65|Architecture diagram")),
        (Some(65.0), Some("Architecture diagram".into()))
    );
    assert_eq!(
        parse_image_title_metadata(Some("char-editor-width=5")),
        (Some(15.0), None)
    );
    assert_eq!(
        parse_image_title_metadata(Some("Simple caption")),
        (None, Some("Simple caption".into()))
    );

    let (fragment, _) = super::html::parse(
        r#"<img src="https://example.com/a.png" alt="Board" width="640" height="480" data-editor-width="4" title="char-editor-width=70|Whiteboard" /><img src="https://example.com/b.png" data-editor-width="250" />"#,
    )
    .unwrap();
    let img_a = fragment.root.children.get(0).unwrap();
    let img_b = fragment.root.children.get(1).unwrap();
    assert_eq!(
        img_a.attr("editorWidth").and_then(Value::as_f64),
        Some(15.0)
    );
    assert_eq!(
        img_b.attr("editorWidth").and_then(Value::as_f64),
        Some(100.0)
    );
    let meta = parse_image_metadata(img_a);
    assert_eq!(meta.width, Some(640));
    assert_eq!(meta.height, Some(480));
    assert_eq!(meta.title.as_deref(), Some("Whiteboard"));
    assert_eq!(image_accessible_label(img_a), "Board");

    let mut doc = Document::parse(
        json!({"type":"doc","content":[
            {"type":"image","attrs":{"src":"https://example.com/a.png"}},
            {"type":"image","attrs":{"src":"https://example.com/b.png"}}
        ]})
        .to_string()
        .into(),
    )
    .unwrap();
    assert!(doc.ensure_image_trailing_paragraphs());
    let kinds: Vec<&str> = (0..doc.root.children.len())
        .map(|i| doc.root.children.get(i).unwrap().kind())
        .collect();
    assert_eq!(kinds, ["image", "paragraph", "image", "paragraph"]);
    assert!(!doc.ensure_image_trailing_paragraphs());
}

#[test]
fn markdown_input_rules_cover_blocks_tasks_inline_marks_and_undo_input_rule() {
    let mut editor = fixture(json!({"type":"doc","content":[
        {"type":"orderedList","content":[
            {"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":"first"}]}]},
            {"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":"[x]"}]}]},
            {"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":"third"}]}]}
        ]}
    ]}));
    let pos = caret_at(&editor, &[0, 1, 0], 3);
    editor.type_text(pos..pos, " ").unwrap();
    let root = editor.document.root.value();
    assert_eq!(root["content"][0]["type"], "orderedList");
    assert_eq!(root["content"][1]["type"], "taskList");
    assert_eq!(root["content"][1]["content"][0]["attrs"]["checked"], true);
    assert_eq!(root["content"][2]["type"], "orderedList");
    assert_eq!(root["content"][2]["attrs"]["start"], 3);

    let mut editor = model(">");
    editor.type_text(2..2, " ").unwrap();
    assert_eq!(
        editor.document.root.value()["content"][0]["type"],
        "blockquote"
    );
    editor.backspace_smart(true).unwrap();
    assert_eq!(
        editor.document.root.value()["content"][0]["type"],
        "paragraph"
    );
    assert_eq!(
        editor.document.root.value()["content"][0]["content"][0]["text"],
        "> "
    );

    let mut editor = model("``");
    editor.type_text(3..3, "`").unwrap();
    assert_eq!(
        editor.document.root.value()["content"][0]["type"],
        "codeBlock"
    );

    let mut editor = model("---");
    editor.type_text(4..4, " ").unwrap();
    assert_eq!(
        editor.document.root.value()["content"][0]["type"],
        "horizontalRule"
    );

    let mut editor = model("**hi*");
    editor.type_text(6..6, "*").unwrap();
    assert_eq!(
        editor.document.root.value()["content"][0]["content"][0]["text"],
        "hi"
    );
    assert_eq!(
        editor.document.root.value()["content"][0]["content"][0]["marks"][0]["type"],
        "bold"
    );

    let mut editor = model("==note=");
    editor.type_text(8..8, "=").unwrap();
    assert_eq!(
        editor.document.root.value()["content"][0]["content"][0]["marks"][0]["type"],
        "highlight"
    );

    let mut editor = model("<u>line</u");
    editor.type_text(11..11, ">").unwrap();
    assert_eq!(
        editor.document.root.value()["content"][0]["content"][0]["marks"][0]["type"],
        "underline"
    );

    let mut editor = model("a -");
    editor.type_text(4..4, ">").unwrap();
    assert_eq!(
        editor.document.root.value()["content"][0]["content"][0]["text"],
        "a →"
    );

    let mut editor = model("1/2");
    editor.type_text(4..4, " ").unwrap();
    assert_eq!(
        editor.document.root.value()["content"][0]["content"][0]["text"],
        "½ "
    );
}

#[test]
fn shortcuts_typed_near_a_link_keep_the_link_text() {
    let link =
        json!({"type":"link","attrs":{"href":"https://example.invalid/a_b_c","target":null}});
    let linked = |text: &str| json!({"type":"text","text":text,"marks":[link]});
    let plain = |text: &str| json!({"type":"text","text":text});
    let paragraph = |content: Value| {
        fixture(json!({"type":"doc","content":[{"type":"paragraph","content":content}]}))
    };
    let type_at = |editor: &mut EditorModel, at: usize, text: &str| {
        editor.select(Selection::caret(at));
        for ch in text.chars() {
            editor
                .type_text(editor.selection.range(), &ch.to_string())
                .unwrap();
        }
    };
    let block = |editor: &EditorModel| editor.document.root.value()["content"][0].clone();
    let after_link = |label: &str, text: &str| {
        let mut editor = paragraph(json!([linked(label)]));
        let end = editor.document.edge_caret(true);
        type_at(&mut editor, end, text);
        block(&editor)["content"].clone()
    };

    for (delim, mark) in [
        ("_", "italic"),
        ("*", "italic"),
        ("~", "strike"),
        ("`", "code"),
        ("__", "bold"),
        ("**", "bold"),
        ("~~", "strike"),
        ("==", "highlight"),
    ] {
        let label = format!("a{delim}😀{delim}e\u{301}");
        let formatted = json!({"type":"text","text":"x","marks":[{"type":mark}]});
        let typed = format!("{delim}x{delim}");
        assert_eq!(
            after_link(&label, &typed),
            json!([linked(&label), formatted])
        );
        assert_eq!(
            after_link(&label, &format!(" and {typed}")),
            json!([linked(&label), plain(" and "), formatted])
        );
    }

    for (label, typed, expected) in [
        ("1/2", " ", " "),
        ("a-", "-", "-"),
        ("a-", ">", ">"),
        ("a<", "->", "→"),
        ("(c", ")", ")"),
        ("a..", ".", "."),
        ("a (", "\"b\"", "“b”"),
        ("a (", "1/2 ", "½ "),
        ("a", "\"b\"", "”b”"),
        ("#", " ", " "),
        ("1.", " ", " "),
    ] {
        assert_eq!(
            after_link(label, typed),
            json!([linked(label), plain(expected)]),
            "{label}{typed}"
        );
    }

    let mut editor = paragraph(json!([linked("a_b_c")]));
    type_at(&mut editor, 1, "_");
    let end = editor.document.edge_caret(true);
    let before = block(&editor);
    type_at(&mut editor, end, "_");
    assert_eq!(
        block(&editor)["content"],
        json!([{"type":"text","text":"a_b_c","marks":[link, {"type":"italic"}]}])
    );
    editor.undo().unwrap();
    assert_eq!(block(&editor), before);

    let mut editor = paragraph(json!([plain("`"), linked("a`")]));
    let end = editor.document.edge_caret(true);
    type_at(&mut editor, end, "`");
    assert_eq!(
        block(&editor)["content"],
        json!([plain("`"), linked("a`"), plain("`")])
    );

    let mut editor = paragraph(json!([linked("a`"), plain("`"), linked("b")]));
    let end = editor.document.edge_caret(true);
    type_at(&mut editor, end, "`");
    assert_eq!(
        block(&editor)["content"],
        json!([linked("a`"), plain("`"), linked("b"), plain("`")])
    );

    let code = |text: &str| json!({"type":"text","text":text,"marks":[{"type":"code"}]});
    for (content, typed, expected) in [
        (
            json!([plain("**"), code("x"), linked("a*b")]),
            "**",
            json!([plain("**"), code("x"), linked("a*b"), plain("**")]),
        ),
        (
            json!([plain("<u>"), code("x"), linked("a<b")]),
            "</u>",
            json!([plain("<u>"), code("x"), linked("a<b"), plain("</u>")]),
        ),
        (
            json!([linked("a*")]),
            "*`x`*",
            json!([linked("a*"), plain("*"), code("x"), plain("*")]),
        ),
    ] {
        let mut editor = paragraph(content);
        let end = editor.document.edge_caret(true);
        type_at(&mut editor, end, typed);
        assert_eq!(block(&editor)["content"], expected);
    }

    for delim in ["`", "_"] {
        let nested = json!({"type":"future","content":[plain("abc")],"marks":[link]});
        let mut editor = paragraph(json!([plain(delim), nested, plain("d")]));
        let end = editor.document.edge_caret(true);
        type_at(&mut editor, end, delim);
        assert_eq!(
            block(&editor)["content"],
            json!([plain(delim), nested, plain(&format!("d{delim}"))])
        );
    }

    let mut editor = paragraph(json!([linked("a_b"), plain(" "), linked("c _d e")]));
    type_at(&mut editor, 6, "_");
    assert_eq!(block(&editor)["content"][0], linked("a_b"));
    let end = editor.document.edge_caret(true) - 2;
    type_at(&mut editor, end, "_");
    assert_eq!(
        block(&editor)["content"],
        json!([
            linked("a_b"),
            plain(" "),
            linked("c_ "),
            {"type":"text","text":"d","marks":[link, {"type":"italic"}]},
            linked(" e")
        ])
    );
}

#[test]
fn shortcuts_typed_near_inline_code_keep_the_code() {
    let code = |text: &str| json!({"type":"text","text":text,"marks":[{"type":"code"}]});
    let plain = |text: &str| json!({"type":"text","text":text});
    let paragraph = |content: Value| {
        fixture(json!({"type":"doc","content":[{"type":"paragraph","content":content}]}))
    };
    let type_text = |editor: &mut EditorModel, text: &str| {
        for ch in text.chars() {
            editor
                .type_text(editor.selection.range(), &ch.to_string())
                .unwrap();
        }
    };
    let content =
        |editor: &EditorModel| editor.document.root.value()["content"][0]["content"].clone();
    let after_code = |label: &str, text: &str| {
        let mut editor = paragraph(json!([code(label)]));
        let end = editor.document.edge_caret(true);
        editor.select(Selection::caret(end));
        editor.toggle_mark("code").unwrap();
        type_text(&mut editor, text);
        content(&editor)
    };

    for (delim, mark) in [
        ("_", "italic"),
        ("*", "italic"),
        ("~", "strike"),
        ("`", "code"),
        ("__", "bold"),
        ("**", "bold"),
        ("~~", "strike"),
        ("==", "highlight"),
    ] {
        let label = format!("a{delim}😀{delim}e\u{301}");
        assert_eq!(
            after_code(&label, &format!(" and {delim}x{delim}")),
            json!([
                code(&label),
                plain(" and "),
                {"type":"text","text":"x","marks":[{"type":mark}]}
            ])
        );

        let mut editor = paragraph(json!([plain("see "), code(&label), plain(" now")]));
        editor.select(Selection::caret(1));
        type_text(&mut editor, delim);
        let end = editor.document.edge_caret(true);
        editor.select(Selection::caret(end));
        type_text(&mut editor, delim);
        assert_eq!(
            content(&editor),
            json!([
                plain(&format!("{delim}see ")),
                code(&label),
                plain(&format!(" now{delim}"))
            ])
        );
    }

    let link = json!({"type":"link","attrs":{"href":"https://example.invalid/a","target":null}});
    let linked = json!({"type":"text","text":"a`","marks":[link]});
    let mut editor = paragraph(json!([linked, code("`b"), plain(" c")]));
    let end = editor.document.edge_caret(true);
    editor.select(Selection::caret(end));
    type_text(&mut editor, "`");
    assert_eq!(content(&editor), json!([linked, code("`b"), plain(" c`")]));

    for (label, typed, expected) in [
        ("1/2", " ", " "),
        ("a-", ">", ">"),
        ("a..", ".", "."),
        ("a (", "\"b\"", "“b”"),
        ("a (", "1/2 ", "½ "),
        ("#", " ", " "),
    ] {
        assert_eq!(
            after_code(label, typed),
            json!([code(label), plain(expected)]),
            "{label}{typed}"
        );
    }
}

#[test]
fn replacements_typed_beside_inline_code_stay_out_of_it() {
    let code = |text: &str| json!({"type":"text","text":text,"marks":[{"type":"code"}]});
    let plain = |text: &str| json!({"type":"text","text":text});
    let link = json!({"type":"text","text":"-링크","marks":[
        {"type":"link","attrs":{"href":"https://example.invalid/a","target":null}}
    ]});
    for (label, before, key, after) in [
        ("한글", "-", ">", "→"),
        ("e\u{301}😀", "-", "-", "—"),
        ("a", "..", ".", "…"),
        ("a ", "(c", ")", "©"),
        ("a (", "1/2", " ", "½ "),
    ] {
        let content = json!([code(label), plain(before), link]);
        let mut editor =
            fixture(json!({"type":"doc","content":[{"type":"paragraph","content":content}]}));
        let caret = 1 + format!("{label}{before}").encode_utf16().count();
        editor.select(Selection::caret(caret));
        editor.type_text(caret..caret, key).unwrap();
        editor.type_text(editor.selection.range(), "x").unwrap();
        assert_eq!(
            editor.document.root.value()["content"][0]["content"],
            json!([code(label), plain(&format!("{after}x")), link])
        );
        editor.undo().unwrap();
        editor.undo().unwrap();
        assert_eq!(
            editor.document.root.value()["content"][0]["content"],
            content
        );
    }
}

#[test]
fn backspace_after_a_smart_quote_keeps_the_typed_quote_out_of_inline_code() {
    let link = json!({"type":"text","text":"링크","marks":[
        {"type":"link","attrs":{"href":"https://example.invalid/a","target":null}}
    ]});
    for quote in ["\"", "'"] {
        for typed_as_backticks in [false, true] {
            let mut editor = fixture(json!({"type":"doc","content":[
                {"type":"paragraph","content":[link]}
            ]}));
            editor.select(Selection::caret(1));
            if typed_as_backticks {
                for key in ["`", "한", "`"] {
                    editor.type_text(editor.selection.range(), key).unwrap();
                }
            } else {
                editor.toggle_mark("code").unwrap();
                editor.type_text(1..1, "한").unwrap();
                editor.toggle_mark("code").unwrap();
            }
            editor.type_text(2..2, quote).unwrap();
            editor.backspace_smart(true).unwrap();
            editor.type_text(editor.selection.range(), "x").unwrap();
            assert_eq!(
                editor.document.root.value()["content"][0]["content"],
                json!([
                    {"type":"text","text":"한","marks":[{"type":"code"}]},
                    {"type":"text","text":format!("{quote}x")},
                    link
                ])
            );
        }
    }
}

#[test]
fn shortcuts_keep_the_characters_of_a_typed_address() {
    let long = format!("https://a.invalid/{}", "a_b--".repeat(60));
    let plain = |text: &str| json!([{"type":"text","text":text}]);
    let bold = json!([{"type":"bold"}]);
    for (typed, expected) in [
        (
            "HTTPS://a.invalid/_a_b__c__~~d~~*e*?q==1&r=+-(c)--1..2",
            plain("HTTPS://a.invalid/_a_b__c__~~d~~*e*?q==1&r=+-(c)--1..2"),
        ),
        (&format!("{long} c_d"), plain(&format!("{long} c_d"))),
        (
            "a_b (https://a.invalid/c_d)",
            plain("a_b (https://a.invalid/c_d)"),
        ),
        (
            "<https://a.invalid/x>|https://b.invalid/c_d_e",
            plain("<https://a.invalid/x>|https://b.invalid/c_d_e"),
        ),
        (
            "==see https://a.invalid/?k=v==",
            plain("==see https://a.invalid/?k=v=="),
        ),
        (
            "a**see https://a.invalid/x**",
            json!([
                {"type":"text","text":"a"},
                {"type":"text","text":"see https://a.invalid/x","marks":bold}
            ]),
        ),
        (
            "**see https://a.invalid/c_d** _e_ -> 1/2 \"ok\"",
            json!([
                {"type":"text","text":"see https://a.invalid/c_d","marks":bold},
                {"type":"text","text":" "},
                {"type":"text","text":"e","marks":[{"type":"italic"}]},
                {"type":"text","text":" → ½ “ok”"}
            ]),
        ),
        (
            "a.invalid/c_d_e",
            json!([
                {"type":"text","text":"a.invalid/c"},
                {"type":"text","text":"d","marks":[{"type":"italic"}]},
                {"type":"text","text":"e"}
            ]),
        ),
    ] {
        let mut editor = fixture(json!({"type":"doc","content":[{"type":"paragraph"}]}));
        for c in typed.chars() {
            editor
                .type_text(editor.selection.range(), &c.to_string())
                .unwrap();
        }
        assert_eq!(
            editor.document.root.value()["content"][0]["content"],
            expected,
            "{typed}"
        );
    }
}

#[test]
fn replacements_and_reverted_quotes_are_formatted_like_a_typed_key() {
    let link =
        json!({"type":"link","attrs":{"href":"https://example.invalid/a?b=1#c","target":null}});
    let bold = json!({"type":"bold"});
    let run = |text: &str, marks: &[&Value]| match marks {
        [] => json!({"type":"text","text":text}),
        marks => json!({"type":"text","text":text,"marks":marks}),
    };
    for (content, caret, toggle, keys, expected) in [
        (
            json!([run("한글", &[&bold]), run("-", &[])]),
            4,
            false,
            ">x",
            json!([run("한글", &[&bold]), run("→x", &[])]),
        ),
        (
            json!([run("한글", &[&bold])]),
            3,
            true,
            "\"\u{8}x",
            json!([run("한글", &[&bold]), run("\"x", &[])]),
        ),
        (
            json!([run("a ", &[])]),
            3,
            true,
            "\"\u{8}x",
            json!([run("a ", &[]), run("\"x", &[&bold])]),
        ),
        (
            json!([run("a ", &[]), run("..site", &[&link])]),
            5,
            false,
            ".x",
            json!([run("a ", &[]), run("…xsite", &[&link])]),
        ),
        (
            json!([run("site", &[&link])]),
            3,
            true,
            "\"\u{8}x",
            json!([
                run("si", &[&link]),
                run("\"x", &[&link, &bold]),
                run("te", &[&link])
            ]),
        ),
    ] {
        let mut editor =
            fixture(json!({"type":"doc","content":[{"type":"paragraph","content":content}]}));
        editor.select(Selection::caret(caret));
        if toggle {
            editor.toggle_mark("bold").unwrap();
        }
        for key in keys.chars() {
            if key == '\u{8}' {
                editor.backspace_smart(true).unwrap();
            } else {
                editor
                    .type_text(editor.selection.range(), &key.to_string())
                    .unwrap();
            }
        }
        assert_eq!(
            editor.document.root.value()["content"][0]["content"],
            expected
        );
        for _ in keys.chars() {
            editor.undo().unwrap();
        }
        assert_eq!(
            editor.document.root.value()["content"][0]["content"],
            content
        );
    }
}

#[test]
fn formatting_chosen_after_a_shortcut_survives_reverting_it() {
    let mut editor = model("a ");
    editor.select(Selection::caret(3));
    editor.toggle_mark("bold").unwrap();
    editor.type_text(3..3, "\"").unwrap();
    editor.toggle_mark("bold").unwrap();
    editor.backspace_smart(true).unwrap();
    editor.type_text(editor.selection.range(), "x").unwrap();
    assert_eq!(
        editor.document.root.value()["content"][0]["content"],
        json!([
            {"type":"text","text":"a "},
            {"type":"text","text":"\"","marks":[{"type":"bold"}]},
            {"type":"text","text":"x"}
        ])
    );

    let mut editor = model("**x*");
    editor.select(Selection::caret(5));
    editor.toggle_mark("bold").unwrap();
    editor.type_text(5..5, "*").unwrap();
    editor.toggle_mark("bold").unwrap();
    editor.toggle_mark("bold").unwrap();
    editor.backspace_smart(true).unwrap();
    editor.type_text(editor.selection.range(), "y").unwrap();
    assert_eq!(
        editor.document.root.value()["content"][0]["content"],
        json!([
            {"type":"text","text":"**x*"},
            {"type":"text","text":"*","marks":[{"type":"bold"}]},
            {"type":"text","text":"y"}
        ])
    );
}

#[test]
fn select_all_navigation_and_partial_copy_normalize_structural_endpoints() {
    let mut editor = fixture(json!({"type":"doc","content":[
        {"type":"paragraph","content":[{"type":"text","text":"alpha"}]},
        {"type":"paragraph","content":[{"type":"text","text":"beta"}]}
    ]}));
    let full = Selection {
        anchor: 0,
        head: editor.document.units(),
    };

    editor.select(full);
    editor.move_grapheme(false, true).unwrap();
    let payload = super::clipboard::copy(&editor.document, editor.selection, "doc").unwrap();
    assert_eq!(payload.text, "alpha\n\nbet");

    editor.select(full);
    editor.move_grapheme(false, false).unwrap();
    assert_eq!(
        editor.selection,
        Selection::caret(editor.document.edge_caret(false))
    );
    editor.select(full);
    editor.move_grapheme(true, false).unwrap();
    assert_eq!(
        editor.selection,
        Selection::caret(editor.document.edge_caret(true))
    );

    editor.select(full);
    editor.move_vertical_blocks(false, 1, true).unwrap();
    assert!(editor.selection.head < editor.document.edge_caret(true));
}

#[test]
fn move_list_item_reorders_siblings_and_lifts_nested_boundaries() {
    let mut editor = fixture(json!({"type":"doc","content":[
        {"type":"bulletList","content":[
            {"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":"one"}]}]},
            {"type":"listItem","content":[
                {"type":"paragraph","content":[{"type":"text","text":"two"}]},
                {"type":"bulletList","content":[
                    {"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":"nested"}]}]}
                ]}
            ]}
        ]}
    ]}));
    editor.select(Selection::caret(caret_at(&editor, &[0, 1, 0], 1)));
    assert!(editor.move_list_item(true).unwrap());
    assert_eq!(
        editor.document.root.value()["content"][0]["content"][0]["content"][0]["content"][0]["text"],
        "two"
    );
    editor.select(Selection::caret(caret_at(&editor, &[0, 0, 1, 0, 0], 1)));
    assert!(editor.move_list_item(true).unwrap());
    assert_eq!(
        editor.document.root.value()["content"][0]["content"][0]["content"][0]["content"][0]["text"],
        "nested"
    );
}

#[test]
fn backspace_and_enter_parity_revert_heading_lift_quote_and_clear_marks() {
    let mut editor = fixture(json!({"type":"doc","content":[
        {"type":"heading","attrs":{"level":2},"content":[{"type":"text","text":"Title"}]}
    ]}));
    editor.select(Selection::caret(caret_at(&editor, &[0], 0)));
    editor.backspace_smart(false).unwrap();
    assert_eq!(
        editor.document.root.value()["content"][0]["type"],
        "paragraph"
    );
    assert!(
        editor.document.root.value()["content"][0]
            .get("attrs")
            .is_none()
    );

    let mut editor = fixture(json!({"type":"doc","content":[
        {"type":"bulletList","content":[
            {"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":"item"}]}]}
        ]}
    ]}));
    editor.select(Selection::caret(caret_at(&editor, &[0, 0, 0], 0)));
    editor.split_block().unwrap();
    assert_eq!(
        editor.document.root.value()["content"][0]["type"],
        "paragraph"
    );
    assert_eq!(
        editor.document.root.value()["content"][1]["type"],
        "bulletList"
    );

    let mut editor = fixture(json!({"type":"doc","content":[
        {"type":"paragraph","content":[
            {"type":"text","text":"bold","marks":[{"type":"bold"}]}
        ]}
    ]}));
    editor.select(Selection::caret(caret_at(&editor, &[0], 4)));
    editor.split_block().unwrap();
    editor.type_text(editor.selection.range(), "plain").unwrap();
    assert!(
        editor.document.root.value()["content"][1]["content"][0]
            .get("marks")
            .is_none()
    );
}

#[test]
fn move_block_atom_reorders_images_in_one_undo_step_and_ignores_noop() {
    let mut editor = fixture(json!({"type":"doc","content":[
        {"type":"image","attrs":{"src":"https://example.com/a.png"}},
        {"type":"paragraph","content":[{"type":"text","text":"middle"}]},
        {"type":"paragraph","content":[{"type":"text","text":"tail"}]}
    ]}));
    let image_id = editor.document.root.children.get(0).unwrap().id;
    let rev = editor.revision;
    editor.move_block(0, image_id, 0).unwrap();
    assert_eq!(editor.revision, rev);

    let target = editor.document.units();
    editor.move_block(0, image_id, target).unwrap();
    let kinds: Vec<&str> = (0..editor.document.root.children.len())
        .map(|i| editor.document.root.children.get(i).unwrap().kind())
        .collect();
    assert_eq!(kinds, ["paragraph", "paragraph", "image", "paragraph"]);

    editor.undo().unwrap();
    let kinds: Vec<&str> = (0..editor.document.root.children.len())
        .map(|i| editor.document.root.children.get(i).unwrap().kind())
        .collect();
    assert_eq!(kinds, ["image", "paragraph", "paragraph"]);
}

#[test]
fn moving_a_text_block_keeps_nodes_caret_and_nested_lists_whole_in_one_undo() {
    let paragraph = |text| json!({"type":"paragraph","content":[{"type":"text","text":text}]});
    let original = json!({"type":"doc","content":[
        {"type":"heading","attrs":{"level":2,"future":"kept"},"content":[
            {"type":"text","text":"한글 "},
            {"type":"text","text":"bold","marks":[{"type":"bold"}]}
        ]},
        {"type":"bulletList","content":[{"type":"listItem","content":[
            paragraph("outer"),
            {"type":"bulletList","content":[{"type":"listItem","content":[paragraph("inner")]}]}
        ]}]},
        paragraph("tail")
    ]});
    let mut editor = fixture(original.clone());
    let ids = |editor: &EditorModel| -> Vec<u64> {
        let blocks = &editor.document.root.children;
        (0..blocks.len())
            .map(|i| blocks.get(i).unwrap().id)
            .collect()
    };
    let before = ids(&editor);
    editor.select(Selection::caret(caret_at(&editor, &[0], 5)));

    editor
        .move_block(0, before[0], editor.document.root.children.prefix(2))
        .unwrap();
    assert_eq!(ids(&editor), [before[1], before[0], before[2]]);
    let content = &original["content"];
    assert_eq!(
        editor.document.root.value()["content"],
        json!([content[1], content[0], content[2]])
    );
    let caret = editor.document.resolve(editor.selection.head).unwrap();
    assert_eq!((caret.node.id, caret.offset), (before[0], 5));

    editor.undo().unwrap();
    assert_eq!(editor.document.root.value(), original);
    editor.undo().unwrap();
    assert_eq!(editor.document.root.value(), original);

    let inner = editor.document.position_at_path(&[1, 0, 1, 0, 0]).unwrap();
    let id = editor.document.node(&[1, 0, 1, 0, 0]).unwrap().id;
    editor.move_block(inner, id, 0).unwrap();
    editor.select(Selection::caret(inner + 1));
    editor.move_text_block(true, 0).unwrap();
    editor.select(Selection::caret(caret_at(&editor, &[0], 0)));
    editor.move_text_block(true, 0).unwrap();
    assert_eq!(editor.document.root.value(), original);

    editor.select(Selection::caret(caret_at(&editor, &[2], 1)));
    editor.move_text_block(true, 1).unwrap();
    editor.move_text_block(true, 1).unwrap();
    assert_eq!(ids(&editor), [before[0], before[2], before[1]]);
}

#[test]
fn ime_marked_underline_splits_overlapping_formatted_runs() {
    let font = gpui::Font {
        family: "sans".into(),
        features: gpui::FontFeatures::default(),
        fallbacks: None,
        weight: gpui::FontWeight::NORMAL,
        style: gpui::FontStyle::Normal,
    };
    let make = |len, color| gpui::TextRun {
        len,
        font: font.clone(),
        color,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let runs = vec![make(4, gpui::red()), make(4, gpui::blue())];
    let marked = super::surface::apply_marked_underline(runs, 2..6, gpui::black());
    assert_eq!(
        marked
            .iter()
            .map(|r| (r.len, r.underline.is_some()))
            .collect::<Vec<_>>(),
        vec![(2, false), (2, true), (2, true), (2, false)]
    );
    assert_eq!(marked[1].color, gpui::red());
    assert_eq!(marked[2].color, gpui::blue());
}

#[test]
fn inline_and_block_input_rules_handle_multibyte_arrows_mentions_and_u64_max() {
    for seed in ["abc界x", "hi😀a"] {
        let mut editor = model(seed);
        let end = editor.document.edge_caret(true);
        editor.type_text(end..end, ">").unwrap();
        assert_eq!(
            editor.document.root.value()["content"][0]["content"][0]["text"],
            format!("{seed}>")
        );
    }
    let mut editor = model("<u>text</u");
    let end = editor.document.edge_caret(true);
    editor.type_text(end..end, ">").unwrap();
    let run = &editor.document.root.value()["content"][0]["content"][0];
    assert_eq!(run["text"], "text");
    assert_eq!(run["marks"][0]["type"], "underline");

    let mut editor = model("");
    for ch in ["<", "-"] {
        let end = editor.document.edge_caret(true);
        editor.type_text(end..end, ch).unwrap();
    }
    assert_eq!(
        editor.document.root.value()["content"][0]["content"][0]["text"],
        "←"
    );
    let end = editor.document.edge_caret(true);
    editor.type_text(end..end, ">").unwrap();
    assert_eq!(
        editor.document.root.value()["content"][0]["content"][0]["text"],
        "↔"
    );

    let mut editor = fixture(json!({"type":"doc","content":[
        {"type":"paragraph","content":[
            {"type":"text","text":"``"},
            {"type":"mention-@","attrs":{"id":"u1","type":"human","label":"@Ada"}}
        ]}
    ]}));
    let at = caret_at(&editor, &[0], 2);
    editor.type_text(at..at, "`").unwrap();
    assert_eq!(
        editor.document.root.value()["content"][0]["type"],
        "paragraph"
    );
    assert_eq!(
        editor.document.root.value()["content"][0]["content"][0]["text"],
        "```"
    );
    assert_eq!(
        editor.document.root.value()["content"][0]["content"][1]["type"],
        "mention-@"
    );

    let mut editor = fixture(json!({"type":"doc","content":[
        {"type":"orderedList","attrs":{"start": u64::MAX},"content":[
            {"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":"max"}]}]}
        ]},
        {"type":"paragraph","content":[{"type":"text","text":"1."}]}
    ]}));
    let at = caret_at(&editor, &[1], 2);
    editor.type_text(at..at, " ").unwrap();
    assert_eq!(editor.document.root.children.len(), 2);
}

#[test]
fn compose_tracks_normalized_insertion_start_for_marked_range() {
    let mut editor = model("alpha");
    editor.compose(Some(0..3), "あ", 1..1).unwrap();
    assert_eq!(editor.marked_range(), Some(1..2));
    assert_eq!(editor.selection, Selection::caret(2));
    assert_eq!(
        editor.document.root.value()["content"][0]["content"][0]["text"],
        "あpha"
    );
    editor.compose(None, "い", 1..1).unwrap();
    assert_eq!(editor.marked_range(), Some(1..2));
    assert_eq!(
        editor.document.root.value()["content"][0]["content"][0]["text"],
        "いpha"
    );
}

#[test]
fn task_list_outdent_blocks_mixed_lists_and_empty_prev_task_does_not_panic() {
    let mut editor = fixture(json!({"type":"doc","content":[
        {"type":"bulletList","content":[
            {"type":"listItem","content":[
                {"type":"paragraph","content":[{"type":"text","text":"bullet"}]},
                {"type":"taskList","content":[
                    {"type":"taskItem","attrs":{"status":"todo"},"content":[
                        {"type":"paragraph","content":[{"type":"text","text":"task"}]}
                    ]}
                ]}
            ]}
        ]}
    ]}));
    let at = caret_at(&editor, &[0, 0, 1, 0, 0], 0);
    editor.select(Selection::caret(at));
    assert!(editor.backspace_smart(false).is_err());
    Document::parse(editor.document.serialize().unwrap()).unwrap();

    let mut nested_tasks = fixture(json!({"type":"doc","content":[
        {"type":"taskList","content":[
            {"type":"taskItem","attrs":{"status":"todo"},"content":[
                {"type":"paragraph","content":[{"type":"text","text":"outer"}]},
                {"type":"taskList","content":[
                    {"type":"taskItem","attrs":{"status":"todo"},"content":[
                        {"type":"paragraph","content":[{"type":"text","text":"inner"}]}
                    ]}
                ]}
            ]}
        ]}
    ]}));
    let inner_start = caret_at(&nested_tasks, &[0, 0, 1, 0, 0], 0);
    nested_tasks.select(Selection::caret(inner_start));
    nested_tasks.indent_list(true).unwrap();
    Document::parse(nested_tasks.document.serialize().unwrap()).unwrap();
    assert_eq!(
        nested_tasks
            .document
            .root
            .children
            .get(0)
            .unwrap()
            .children
            .len(),
        2
    );

    let mut empty_prev = fixture(json!({"type":"doc","content":[
        {"type":"taskList","content":[
            {"type":"taskItem","attrs":{"status":"todo"},"content":[]},
            {"type":"taskItem","attrs":{"status":"todo"},"content":[
                {"type":"paragraph","content":[{"type":"text","text":"second"}]}
            ]}
        ]}
    ]}));
    let second_start = caret_at(&empty_prev, &[0, 1, 0], 0);
    empty_prev.select(Selection::caret(second_start));
    let _ = empty_prev.backspace_smart(false);
}

#[test]
fn image_repair_remaps_caret_undo_checkpoint_and_moved_image_caret() {
    let mut editor = fixture(json!({"type":"doc","content":[
        {"type":"image","attrs":{"src":"https://example.com/a.png"}},
        {"type":"paragraph","content":[{"type":"text","text":"#"}]}
    ]}));
    let at = caret_at(&editor, &[1], 1);
    editor.type_text(at..at, " ").unwrap();
    assert!(editor.ensure_image_trailing_paragraphs());
    assert_eq!(
        editor
            .document
            .resolve(editor.selection.head)
            .unwrap()
            .node
            .kind(),
        "heading"
    );
    let head = editor.selection.head;
    editor.type_text(head..head, "Title").unwrap();
    assert_eq!(
        editor.document.root.value()["content"][2]["content"][0]["text"],
        "Title"
    );
    editor.undo().unwrap();
    editor.undo().unwrap();
    editor.redo().unwrap();
    assert_eq!(
        editor
            .document
            .resolve(editor.selection.head)
            .unwrap()
            .node
            .kind(),
        "heading"
    );

    let mut editor = fixture(json!({"type":"doc","content":[
        {"type":"image","attrs":{"src":"https://example.com/a.png"}},
        {"type":"paragraph","content":[{"type":"text","text":"P"}]},
        {"type":"image","attrs":{"src":"https://example.com/b.png"}},
        {"type":"paragraph","content":[{"type":"text","text":"Q"}]}
    ]}));
    let b_pos = editor.document.root.children.prefix(2);
    let b_id = editor.document.root.children.get(2).unwrap().id;
    editor.move_block(b_pos, b_id, 1).unwrap();
    let resolved = editor.document.resolve(editor.selection.head).unwrap();
    assert_eq!(super::document::inline_text(&resolved.node.children), "P");
}

#[test]
fn caret_movement_invalidates_input_rule_undo_only_when_selection_moves() {
    let mut editor = model("hello..");
    let end = editor.document.edge_caret(true);
    editor.type_text(end..end, ".").unwrap();
    assert_eq!(
        editor.document.root.value()["content"][0]["content"][0]["text"],
        "hello…"
    );
    editor.move_grapheme(true, false).unwrap();
    editor.backspace_smart(true).unwrap();
    assert_eq!(
        editor.document.root.value()["content"][0]["content"][0]["text"],
        "hello..."
    );

    let mut editor = model("hello..");
    let end = editor.document.edge_caret(true);
    editor.type_text(end..end, ".").unwrap();
    editor.move_grapheme(false, false).unwrap();
    editor.backspace_smart(true).unwrap();
    assert_eq!(
        editor.document.root.value()["content"][0]["content"][0]["text"],
        "hell…"
    );

    let mut editor = model("hello world ..");
    let end = editor.document.edge_caret(true);
    editor.type_text(end..end, ".").unwrap();
    editor.move_word(false, false).unwrap();
    editor.backspace_smart(true).unwrap();
    assert_eq!(
        editor.document.root.value()["content"][0]["content"][0]["text"],
        "helloworld …"
    );
}

#[test]
fn select_all_trim_preserves_image_wrap_block_and_list_item_selection_remap() {
    let mut editor = fixture(json!({"type":"doc","content":[
        {"type":"image","attrs":{"src":"https://example.com/a.png","alt":"A"}},
        {"type":"paragraph","content":[{"type":"text","text":"abc"}]}
    ]}));
    editor.select(Selection {
        anchor: 0,
        head: editor.document.units(),
    });
    editor.move_grapheme(false, true).unwrap();
    assert_eq!(editor.selection.anchor, 0);
    let copied = super::clipboard::copy(&editor.document, editor.selection, "doc").unwrap();
    assert_eq!(copied.text, "![A](https://example.com/a.png)\n\nab");

    let mut editor = model("hello");
    editor.select(Selection {
        anchor: 0,
        head: editor.document.units(),
    });
    editor.toggle_list("bulletList").unwrap();
    assert_eq!(
        editor.document.root.value()["content"][0]["type"],
        "bulletList"
    );

    let mut editor = fixture(json!({"type":"doc","content":[
        {"type":"bulletList","content":[
            {"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":"a"}]}]},
            {"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":"b"}]}]}
        ]}
    ]}));
    let item1 = caret_at(&editor, &[0, 0, 0], 0);
    let item2 = caret_at(&editor, &[0, 1, 0], 1);
    editor.select(Selection {
        anchor: item2,
        head: item1,
    });
    assert!(editor.move_list_item(false).unwrap());
    assert!(editor.selection.anchor <= editor.document.units());
    assert!(editor.selection.head <= editor.document.units());
    assert_eq!(
        editor
            .document
            .resolve(editor.selection.anchor)
            .unwrap()
            .offset,
        1
    );
    assert_eq!(
        editor
            .document
            .resolve(editor.selection.head)
            .unwrap()
            .offset,
        0
    );
}

#[test]
fn image_metadata_decodes_title_once_and_strips_src_query_before_slash() {
    let (fragment, _) = super::html::parse(
        r#"<img src="https://example.com/a.png" title="char-editor-width=65|char-editor-width=70" /><img src="https://example.com/b.png" data-editor-width="40" title="char-editor-width=65|char-editor-width=70" />"#,
    )
    .unwrap();
    let img_a = fragment.root.children.get(0).unwrap();
    let img_b = fragment.root.children.get(1).unwrap();
    let meta_a = super::document::parse_image_metadata(img_a);
    assert_eq!(meta_a.editor_width, Some(65.0));
    assert_eq!(meta_a.title.as_deref(), Some("char-editor-width=70"));
    assert_eq!(
        super::document::image_accessible_label(img_a),
        "char-editor-width=70"
    );
    let meta_b = super::document::parse_image_metadata(img_b);
    assert_eq!(meta_b.editor_width, Some(40.0));
    assert_eq!(meta_b.title.as_deref(), Some("char-editor-width=70"));

    let doc = Document::parse(
        json!({"type":"doc","content":[
            {"type":"image","attrs":{"src":"https://example.com/assets/diagram.png?next=/other.png#frag/x"}}
        ]})
        .to_string()
        .into(),
    )
    .unwrap();
    assert_eq!(
        super::document::image_accessible_label(doc.root.children.get(0).unwrap()),
        "diagram.png"
    );
}

#[test]
fn boundary_attachment_insert_and_atom_only_title_transfer() {
    let mut editor = fixture(json!({"type":"doc","content":[
        {"type":"paragraph","content":[{"type":"text","text":"keep selected"}]},
        {"type":"image","attrs":{"attachmentId":"img-1"}},
        {"type":"paragraph","content":[{"type":"text","text":"after"}]}
    ]}));
    let p_start = caret_at(&editor, &[0], 0);
    editor.select(Selection {
        anchor: p_start,
        head: p_start + 13,
    });
    let after_img = editor.document.root.children.prefix(2);
    let attrs = serde_json::Map::from_iter([
        ("attachmentId".into(), json!("pdf-1")),
        ("name".into(), json!("spec.pdf")),
    ]);
    editor
        .insert_block_atom_at_boundary(after_img, "fileAttachment", attrs)
        .unwrap();
    assert_eq!(
        editor.document.root.value()["content"][0]["content"][0]["text"],
        "keep selected"
    );
    assert_eq!(
        editor.document.root.value()["content"][2]["type"],
        "fileAttachment"
    );

    let mut divider_only = fixture(json!({"type":"doc","content":[{"type":"horizontalRule"}]}));
    divider_only.insert_text_at_start(" notes").unwrap();
    assert_eq!(
        divider_only.document.root.value()["content"][0]["content"][0]["text"],
        " notes"
    );
    assert_eq!(
        divider_only.document.root.value()["content"][1]["type"],
        "horizontalRule"
    );
    assert_eq!(divider_only.selection, Selection::caret(1));
    divider_only.undo().unwrap();
    assert_eq!(divider_only.document.root.children.len(), 1);
    assert_eq!(
        divider_only.document.root.value()["content"][0]["type"],
        "horizontalRule"
    );
}

#[test]
fn accesskit_editor_maps_multibyte_atoms_leading_empty_para_and_list_items() {
    use crate::ui::a11y::TestA11ySink;
    use gpui::Role;
    use std::collections::HashMap;

    let long_tail = "x".repeat(20_000);
    let doc = Document::parse(
        json!({"type":"doc","content":[
            {"type":"paragraph","content":[
                {"type":"text","text":"a界😀"},
                {"type":"mention-@","attrs":{"id":"u1","type":"human","label":"@Ada"}},
                {"type":"text","text": long_tail}
            ]}
        ]})
        .to_string()
        .into(),
    )
    .unwrap();
    let mut sink = TestA11ySink::new(Role::MultilineTextInput);
    let map = super::accessibility::emit_editor_a11y(
        &mut sink,
        &doc,
        Selection::caret(1),
        &HashMap::new(),
        1.0,
        false,
    );
    sink.assert_valid_tree();
    let first_run = sink.parent.children()[0];
    assert_eq!(
        map.resolve(gpui::accesskit::TextPosition {
            node: first_run,
            character_index: 3,
        }),
        Some(5)
    );
    assert_eq!(
        map.resolve(gpui::accesskit::TextPosition {
            node: first_run,
            character_index: 7,
        }),
        Some(6)
    );

    let doc = Document::parse(
        json!({"type":"doc","content":[
            {"type":"paragraph"},
            {"type":"paragraph","content":[{"type":"text","text":"abc"}]}
        ]})
        .to_string()
        .into(),
    )
    .unwrap();
    let mut sink_first = TestA11ySink::new(Role::MultilineTextInput);
    let map_first = super::accessibility::emit_editor_a11y(
        &mut sink_first,
        &doc,
        Selection::caret(1),
        &HashMap::new(),
        1.0,
        false,
    );
    let sel_first = sink_first.parent.text_selection().expect("sel first");
    let mut sink_second = TestA11ySink::new(Role::MultilineTextInput);
    let map_second = super::accessibility::emit_editor_a11y(
        &mut sink_second,
        &doc,
        Selection::caret(3),
        &HashMap::new(),
        1.0,
        false,
    );
    let sel_second = sink_second.parent.text_selection().expect("sel second");
    assert_ne!(sel_first.focus, sel_second.focus);
    assert_eq!(map_first.resolve(sel_first.focus), Some(1));
    assert_eq!(map_second.resolve(sel_second.focus), Some(3));

    let list_doc = Document::parse(
        json!({"type":"doc","content":[
            {"type":"bulletList","content":[
                {"type":"listItem","content":[
                    {"type":"paragraph","content":[{"type":"text","text":"one"}]},
                    {"type":"taskList","content":[
                        {"type":"taskItem","attrs":{"status":"todo"},"content":[
                            {"type":"paragraph","content":[{"type":"text","text":"subtask"}]}
                        ]}
                    ]}
                ]},
                {"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":"two"}]}]}
            ]}
        ]})
        .to_string()
        .into(),
    )
    .unwrap();
    let mut list_sink = TestA11ySink::new(Role::MultilineTextInput);
    super::accessibility::emit_editor_a11y(
        &mut list_sink,
        &list_doc,
        Selection::caret(3),
        &HashMap::new(),
        1.0,
        false,
    );
    list_sink.assert_valid_tree();
    let top_lists: Vec<_> = list_sink
        .parent
        .children()
        .iter()
        .filter_map(|id| list_sink.nodes.get(id))
        .filter(|node| node.role() == Role::List)
        .collect();
    assert_eq!(top_lists.len(), 1);
    assert_eq!(top_lists[0].children().len(), 2);
    let item0 = list_sink.nodes.get(&top_lists[0].children()[0]).unwrap();
    assert_eq!(item0.role(), Role::ListItem);
    assert_eq!(item0.label(), Some("one"));
    assert_eq!(item0.children().len(), 1);
    let nested_list = list_sink.nodes.get(&item0.children()[0]).unwrap();
    assert_eq!(nested_list.role(), Role::List);
    assert_eq!(nested_list.children().len(), 1);
    let subtask = list_sink.nodes.get(&nested_list.children()[0]).unwrap();
    assert_eq!(subtask.role(), Role::ListItem);
    assert_eq!(subtask.label(), Some("subtask"));
}

#[test]
fn toggle_list_converts_compatible_bullet_and_ordered_wrappers_in_place() {
    let mut editor = fixture(json!({"type":"doc","content":[
        {"type":"bulletList","content":[
            {"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":"one"}]}]},
            {"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":"two"}]}]}
        ]}
    ]}));
    editor.select(Selection::caret(caret_at(&editor, &[0, 0, 0], 1)));
    editor.toggle_list("orderedList").unwrap();
    let value = editor.document.root.value();
    assert_eq!(value["content"].as_array().unwrap().len(), 1);
    assert_eq!(value["content"][0]["type"], "orderedList");
    assert_eq!(value["content"][0]["content"].as_array().unwrap().len(), 2);
    assert_eq!(value["content"][0]["content"][0]["type"], "listItem");
    assert_eq!(
        value["content"][0]["content"][0]["content"][0]["type"],
        "paragraph"
    );

    editor.undo().unwrap();
    assert_eq!(
        editor.document.root.value()["content"][0]["type"],
        "bulletList"
    );

    let mut ordered = fixture(json!({"type":"doc","content":[
        {"type":"orderedList","attrs":{"start":3},"content":[
            {"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":"one"}]}]},
            {"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":"two"}]}]}
        ]}
    ]}));
    ordered.select(Selection::caret(caret_at(&ordered, &[0, 0, 0], 0)));
    ordered.toggle_list("bulletList").unwrap();
    let value = ordered.document.root.value();
    assert_eq!(value["content"][0]["type"], "bulletList");
    assert!(value["content"][0].get("attrs").is_none());
    assert_eq!(value["content"][0]["content"].as_array().unwrap().len(), 2);

    ordered.toggle_list("bulletList").unwrap();
    let value = ordered.document.root.value();
    assert_eq!(value["content"][0]["type"], "paragraph");
    assert_eq!(value["content"][1]["type"], "bulletList");

    let mut bullet = fixture(json!({"type":"doc","content":[
        {"type":"bulletList","content":[
            {"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":"one"}]}]}
        ]}
    ]}));
    bullet.select(Selection::caret(caret_at(&bullet, &[0, 0, 0], 0)));
    bullet.toggle_list("taskList").unwrap();
    let value = bullet.document.root.value();
    assert_eq!(value["content"][0]["type"], "bulletList");
    assert_eq!(
        value["content"][0]["content"][0]["content"][0]["type"],
        "taskList"
    );
}

#[test]
fn heading_and_text_commands_change_every_selected_row_and_undo_together() {
    let paragraph = |text| json!({"type":"paragraph","content":[{"type":"text","text":text}]});
    let original = json!({"type":"doc","content":[
        paragraph("above"),
        {"type":"paragraph","content":[
            {"type":"text","text":"회의 🚀","marks":[{"type":"bold"}]},
            {"type":"text","text":"link","marks":[{"type":"link","attrs":{"href":"https://example.com"}}]}
        ]},
        {"type":"taskList","content":[{"type":"taskItem","attrs":{"taskItemId":"kept"},"content":[
            paragraph("task"), paragraph("note")
        ]}]},
        {"type":"paragraph"},
        paragraph("last"),
        paragraph("below")
    ]});
    let mut heading = original.clone();
    for pointer in [
        "/content/1",
        "/content/2/content/0/content/1",
        "/content/3",
        "/content/4",
    ] {
        let row = heading.pointer_mut(pointer).unwrap();
        row["type"] = json!("heading");
        row["attrs"] = json!({"level":2});
    }
    let editor = fixture(original.clone());
    let start = caret_at(&editor, &[1], 3);
    for end in [caret_at(&editor, &[4], 1), caret_at(&editor, &[5], 0)] {
        for (anchor, head) in [(start, end), (end, start)] {
            let mut editor = fixture(original.clone());
            let selection = Selection { anchor, head };
            editor.select(selection);
            editor.set_block("heading", Some(2)).unwrap();
            assert_eq!(editor.document.root.value(), heading);
            assert_eq!(editor.selection, selection);
            editor.undo().unwrap();
            assert_eq!(editor.document.root.value(), original);
            editor.redo().unwrap();
            assert_eq!(editor.document.root.value(), heading);
            editor.set_block("paragraph", None).unwrap();
            assert_eq!(editor.document.root.value(), original);
        }
    }
}

#[test]
fn heading_leaves_an_empty_row_unchanged_at_either_end_of_the_selection() {
    let row = |text: &str| match text {
        "" => json!({"type":"paragraph"}),
        text => json!({"type":"paragraph","content":[{"type":"text","text":text}]}),
    };
    for (texts, range, changed) in [
        (["", "b"], 1..3, None),
        (["", "b"], 1..4, Some(1)),
        (["a", ""], 1..4, Some(0)),
    ] {
        let original = json!({"type":"doc","content":texts.map(row)});
        let mut expected = original.clone();
        if let Some(index) = changed {
            expected["content"][index]["type"] = json!("heading");
            expected["content"][index]["attrs"] = json!({"level":2});
        }
        for (anchor, head) in [(range.start, range.end), (range.end, range.start)] {
            let mut editor = fixture(original.clone());
            editor.select(Selection { anchor, head });
            editor.set_block("heading", Some(2)).unwrap();
            assert_eq!(editor.document.root.value(), expected);
        }
    }
}

#[test]
fn text_command_lifts_one_list_or_quote_row_and_keeps_its_neighbors() {
    let paragraph = |text| json!({"type":"paragraph","content":[{"type":"text","text":text}]});
    let item = |content: Vec<Value>| json!({"type":"listItem","content":content});
    let numbered = |start, content: Vec<Value>| json!({"type":"orderedList","attrs":{"start":start},"content":content});
    let quote = |content: Vec<Value>| json!({"type":"blockquote","content":content});
    let row = json!({"type":"paragraph","content":[
        {"type":"text","text":"회의 🚀 "},
        {"type":"text","text":"link","marks":[{"type":"link","attrs":{"href":"https://example.com"}}]}
    ]});
    let nested = item(vec![
        paragraph("one"),
        numbered(1, vec![item(vec![paragraph("nested")])]),
    ]);
    for (before, path, after) in [
        (
            json!([numbered(
                3,
                vec![
                    nested.clone(),
                    item(vec![row.clone()]),
                    item(vec![paragraph("three")])
                ]
            )]),
            vec![0, 1, 0],
            json!([
                numbered(3, vec![nested.clone()]),
                row.clone(),
                numbered(5, vec![item(vec![paragraph("three")])])
            ]),
        ),
        (
            json!([quote(vec![
                paragraph("one"),
                row.clone(),
                paragraph("three")
            ])]),
            vec![0, 1],
            json!([
                quote(vec![paragraph("one")]),
                row.clone(),
                quote(vec![paragraph("three")])
            ]),
        ),
        (
            json!([numbered(1, vec![nested.clone()])]),
            vec![0, 0, 0],
            json!([numbered(1, vec![nested.clone()])]),
        ),
    ] {
        let before = json!({"type":"doc","content":before});
        let mut editor = fixture(before.clone());
        editor.select(Selection {
            anchor: caret_at(&editor, &path, 3),
            head: caret_at(&editor, &path, 1),
        });
        let selected = |editor: &EditorModel| {
            crate::editor::clipboard::text_for_range(&editor.document, editor.selection.range())
        };
        let text = selected(&editor).unwrap();
        editor.set_block("paragraph", None).unwrap();
        assert_eq!(editor.document.root.value()["content"], after);
        assert!(editor.selection.anchor > editor.selection.head);
        assert_eq!(selected(&editor).unwrap(), text);
        editor.undo().unwrap();
        assert_eq!(editor.document.root.value(), before);
        editor.redo().unwrap();
        assert_eq!(editor.document.root.value()["content"], after);
    }
}

#[test]
fn text_command_takes_a_quoted_heading_out_of_the_quote_in_one_step() {
    let paragraph = |text| json!({"type":"paragraph","content":[{"type":"text","text":text}]});
    let heading =
        json!({"type":"heading","attrs":{"level":2},"content":[{"type":"text","text":"Title"}]});
    let quote = |content: Vec<Value>| json!({"type":"blockquote","content":content});
    let before = json!({"type":"doc","content":[quote(vec![paragraph("one"), heading, paragraph("three")])]});
    let mut editor = fixture(before.clone());
    editor.select(Selection {
        anchor: caret_at(&editor, &[0, 1], 4),
        head: caret_at(&editor, &[0, 1], 1),
    });
    editor.set_text().unwrap();
    assert_eq!(
        editor.document.root.value()["content"],
        json!([
            quote(vec![paragraph("one")]),
            paragraph("Title"),
            quote(vec![paragraph("three")])
        ])
    );
    assert_eq!(
        editor.selection,
        Selection {
            anchor: caret_at(&editor, &[1], 4),
            head: caret_at(&editor, &[1], 1),
        }
    );
    editor.undo().unwrap();
    assert_eq!(editor.document.root.value(), before);

    editor.select(Selection::caret(caret_at(&editor, &[0, 1], 0)));
    editor.backspace_smart(false).unwrap();
    assert_eq!(
        editor.document.root.value()["content"],
        json!([quote(vec![
            paragraph("one"),
            paragraph("Title"),
            paragraph("three")
        ])])
    );
}

#[test]
fn list_command_on_one_item_keeps_the_other_rows_and_their_numbers() {
    let paragraph = |text| json!({"type":"paragraph","content":[{"type":"text","text":text}]});
    let item = |content: Vec<Value>| json!({"type":"listItem","content":content});
    let numbered = |start, content: Vec<Value>| json!({"type":"orderedList","attrs":{"start":start},"content":content});
    let bullets = |content: Vec<Value>| json!({"type":"bulletList","content":content});
    let row = item(vec![
        paragraph("four"),
        bullets(vec![item(vec![paragraph("nested")])]),
    ]);
    let original = json!({"type":"doc","content":[numbered(3, vec![
        item(vec![paragraph("three")]),
        row.clone(),
        item(vec![paragraph("five")])
    ])]});
    let split = json!({"type":"doc","content":[
        numbered(3, vec![item(vec![paragraph("three")])]),
        bullets(vec![row]),
        numbered(5, vec![item(vec![paragraph("five")])])
    ]});
    let mut editor = fixture(original.clone());
    editor.select(Selection::caret(caret_at(&editor, &[0, 1, 0], 2)));
    editor.set_list("bulletList").unwrap();
    assert_eq!(editor.document.root.value(), split);
    assert_eq!(
        editor.selection,
        Selection::caret(caret_at(&editor, &[1, 0, 0], 2))
    );
    editor.undo().unwrap();
    assert_eq!(editor.document.root.value(), original);
    editor.redo().unwrap();
    assert_eq!(editor.document.root.value(), split);
    editor.set_list("orderedList").unwrap();
    assert_eq!(editor.document.root.value(), original);
    assert_eq!(
        editor.selection,
        Selection::caret(caret_at(&editor, &[0, 1, 0], 2))
    );
}

#[test]
fn numbered_command_never_joins_past_the_last_number() {
    let item = |text: &&str| json!({"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":text}]}]});
    let numbered = |start: u64, rows: &[&str]| json!({"type":"orderedList","attrs":{"start":start},"content":rows.iter().map(item).collect::<Vec<_>>()});
    let bullet = json!({"type":"bulletList","content":[item(&"row")]});
    for (before, after) in [
        (
            json!([numbered(u64::MAX, &["last"]), bullet]),
            json!([numbered(u64::MAX, &["last"]), {"type":"orderedList","content":[item(&"row")]}]),
        ),
        (
            json!([
                numbered(u64::MAX - 1, &["one"]),
                bullet,
                numbered(u64::MAX, &["last"])
            ]),
            json!([
                numbered(u64::MAX - 1, &["one", "row"]),
                numbered(u64::MAX, &["last"])
            ]),
        ),
        (
            json!([
                numbered(u64::MAX - 2, &["one"]),
                bullet,
                numbered(u64::MAX, &["last"])
            ]),
            json!([numbered(u64::MAX - 2, &["one", "row", "last"])]),
        ),
    ] {
        let before = json!({"type":"doc","content":before});
        let mut editor = fixture(before.clone());
        editor.select(Selection::caret(caret_at(&editor, &[1, 0, 0], 1)));
        editor.set_list("orderedList").unwrap();
        assert_eq!(editor.document.root.value()["content"], after);
        editor.undo().unwrap();
        assert_eq!(editor.document.root.value(), before);
    }
}

#[test]
fn task_command_moves_one_row_to_tasks_and_leaves_existing_tasks_alone() {
    let paragraph = |text| json!({"type":"paragraph","content":[{"type":"text","text":text}]});
    let item = |text| json!({"type":"listItem","content":[paragraph(text)]});
    let done = json!({"type":"taskItem","attrs":{
        "taskId":"task","taskItemId":"item","status":"done","checked":true
    },"content":[paragraph("done")]});
    let original = json!({"type":"doc","content":[
        {"type":"taskList","content":[done.clone()]},
        {"type":"bulletList","content":[item("first"), item("second")]}
    ]});
    let mut editor = fixture(original.clone());
    editor.select(Selection::caret(caret_at(&editor, &[0, 0, 0], 2)));
    editor.set_list("taskList").unwrap();
    assert_eq!(editor.document.root.value(), original);
    editor.select(Selection::caret(caret_at(&editor, &[1, 0, 0], 2)));
    editor.set_list("taskList").unwrap();
    let changed = editor.document.root.value();
    assert_eq!(changed["content"][0]["content"][0], done);
    let added = &changed["content"][0]["content"][1];
    assert_eq!(added["attrs"]["status"], "todo");
    assert_eq!(added["content"], json!([paragraph("first")]));
    assert_eq!(
        changed["content"][1],
        json!({"type":"bulletList","content":[item("second")]})
    );
    assert_eq!(
        editor.selection,
        Selection::caret(caret_at(&editor, &[0, 1, 0], 2))
    );
    editor.undo().unwrap();
    assert_eq!(editor.document.root.value(), original);
}

#[test]
fn heading_on_a_list_item_is_refused_and_typed_hashes_stay() {
    let original = json!({"type":"doc","content":[{"type":"bulletList","content":[
        {"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":"row"}]}]}
    ]}]});
    let mut editor = fixture(original.clone());
    for (anchor, head) in [(1, 1), (0, 2)] {
        editor.select(Selection {
            anchor: caret_at(&editor, &[0, 0, 0], anchor),
            head: caret_at(&editor, &[0, 0, 0], head),
        });
        assert!(editor.set_block("heading", Some(1)).is_err());
        assert_eq!(editor.document.root.value(), original);
        assert!(!editor.has_history());
    }
    let start = caret_at(&editor, &[0, 0, 0], 0);
    editor.type_text(start..start, "#").unwrap();
    editor.type_text(start + 1..start + 1, " ").unwrap();
    let mut typed = original;
    typed["content"][0]["content"][0]["content"][0]["content"][0]["text"] = json!("# row");
    assert_eq!(editor.document.root.value(), typed);
}

#[test]
fn list_shortcut_on_selected_headings_keeps_the_other_heading() {
    let heading = |text| json!({"type":"heading","attrs":{"level":1},"content":[{"type":"text","text":text}]});
    let mut editor = fixture(json!({"type":"doc","content":[heading("one"),heading("two")]}));
    editor.select(Selection {
        anchor: caret_at(&editor, &[0], 0),
        head: caret_at(&editor, &[1], 3),
    });
    editor.toggle_list("bulletList").unwrap();
    let value = editor.document.root.value();
    assert_eq!(value["content"][0], heading("one"));
    assert_eq!(value["content"][1]["type"], "bulletList");
}

#[test]
fn backspace_at_cell_start_does_not_erase_neighboring_image_only_cell() {
    let mut editor = fixture(json!({"type":"doc","content":[
        {"type":"table","content":[
            {"type":"tableRow","content":[
                {"type":"tableCell","content":[{"type":"paragraph","content":[{"type":"text","text":"A"}]}]},
                {"type":"tableCell","content":[{"type":"image","attrs":{"attachmentId":"att-1","src":"attachment://att-1"}}]},
                {"type":"tableCell","content":[{"type":"paragraph","content":[{"type":"text","text":"B"}]}]}
            ]}
        ]}
    ]}));
    let before_b = caret_at(&editor, &[0, 0, 2, 0], 0);
    editor.select(Selection::caret(before_b));
    editor.backspace_smart(false).unwrap();
    editor.delete_word(false).unwrap();
    let row = &editor.document.root.value()["content"][0]["content"][0]["content"];
    assert_eq!(row[0]["content"][0]["content"][0]["text"], "A");
    assert_eq!(row[1]["content"][0]["type"], "image");
    assert_eq!(row[2]["content"][0]["content"][0]["text"], "B");
    assert_eq!(editor.selection, Selection::caret(before_b));

    let mut after_table = fixture(json!({"type":"doc","content":[
        {"type":"table","content":[
            {"type":"tableRow","content":[
                {"type":"tableCell","content":[{"type":"paragraph","content":[{"type":"text","text":"Cell"}]}]}
            ]}
        ]},
        {"type":"horizontalRule"},
        {"type":"paragraph","content":[{"type":"text","text":"Next steps"}]}
    ]}));
    let before_next = caret_at(&after_table, &[2], 0);
    after_table.select(Selection::caret(before_next));
    after_table.backspace_smart(false).unwrap();
    let value = after_table.document.root.value();
    assert_eq!(value["content"].as_array().unwrap().len(), 2);
    assert_eq!(value["content"][0]["type"], "table");
    assert_eq!(value["content"][1]["type"], "paragraph");
    assert_eq!(value["content"][1]["content"][0]["text"], "Next steps");
    assert_eq!(
        after_table.selection,
        Selection::caret(caret_at(&after_table, &[1], 0))
    );
}

#[test]
fn replace_from_opening_paragraph_into_table_keeps_text_before_table() {
    let mut editor = fixture(json!({"type":"doc","content":[
        {"type":"image","attrs":{"attachmentId":"att-0","src":"attachment://att-0"}},
        {"type":"paragraph","content":[{"type":"text","text":"Intro"}]},
        {"type":"table","content":[
            {"type":"tableRow","content":[
                {"type":"tableCell","content":[{"type":"paragraph","content":[{"type":"text","text":"A"}]}]},
                {"type":"tableCell","content":[{"type":"paragraph","content":[{"type":"text","text":"B"}]}]}
            ]}
        ]}
    ]}));
    editor.select(Selection {
        anchor: 0,
        head: editor.document.units(),
    });
    editor.move_grapheme(false, true).unwrap();
    editor.replace(editor.selection.range(), "X").unwrap();
    let value = editor.document.root.value();
    assert_eq!(value["content"][0]["type"], "paragraph");
    assert_eq!(value["content"][0]["content"][0]["text"], "X");
    assert_eq!(value["content"][1]["type"], "table");
    let row = &value["content"][1]["content"][0]["content"];
    assert_eq!(row.as_array().unwrap().len(), 2);
    assert_eq!(
        row[0]["content"],
        json!([{"type": "paragraph", "content": []}])
    );
    assert_eq!(row[1]["content"][0]["content"][0]["text"], "B");
}

#[test]
fn a_body_is_too_large_exactly_when_the_editor_cannot_open_it() {
    let text = |bytes: usize| {
        let body = |text: &str| {
            json!({"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":text}]}]})
                .to_string()
        };
        let filler = bytes - body("").len();
        let body = body(&format!(
            "{}{}",
            "가".repeat(filler / 3),
            "a".repeat(filler % 3)
        ));
        assert_eq!(body.len(), bytes);
        body
    };
    let rules = |nodes: usize| {
        json!({"type":"doc","content":vec![json!({"type":"horizontalRule"}); nodes - 1]})
            .to_string()
    };
    for (body, refused) in [
        (text(MAX_BYTES - 1), false),
        (text(MAX_BYTES), false),
        (text(MAX_BYTES + 1), true),
        (rules(250_000), false),
        (rules(250_001), true),
    ] {
        assert_eq!(matches!(refusal(&body), Some(Refusal::TooLarge)), refused);
        assert_eq!(Document::parse(body.into()).is_err(), refused);
    }
    assert!(refusal("{\"type\":\"doc\"").is_none());
}
