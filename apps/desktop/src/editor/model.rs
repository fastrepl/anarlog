use std::{
    collections::{HashSet, VecDeque},
    ops::Range,
    sync::Arc,
    time::{Duration, Instant},
};

use serde_json::{Map, Value, json};
use unicode_segmentation::UnicodeSegmentation;

use super::{
    document::{
        Document, EditResult, Node, NodeId, NodeRef, Resolved, concat_inline, inline_text,
        split_inline, utf8,
    },
    sequence::{Measured, Sequence},
};

const HISTORY_BYTES: usize = 8 * 1024 * 1024;
const HISTORY_ENTRIES: usize = 2048;
const MAX_INSERT_BYTES: usize = 1024 * 1024;
const TYPING_PAUSE: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Selection {
    pub anchor: usize,
    pub head: usize,
}

impl Selection {
    pub fn caret(position: usize) -> Self {
        Self {
            anchor: position,
            head: position,
        }
    }
    pub fn range(self) -> Range<usize> {
        self.anchor.min(self.head)..self.anchor.max(self.head)
    }
    pub fn is_empty(self) -> bool {
        self.anchor == self.head
    }
}

#[derive(Clone)]
struct Checkpoint {
    root: NodeRef,
    selection: Selection,
    replaced_title: bool,
}

#[derive(Clone)]
struct HistoryEntry {
    before: Checkpoint,
    after: Checkpoint,
    bytes: usize,
}

struct Composition {
    before: Checkpoint,
    range: Range<usize>,
    bytes: usize,
    replaced: bool,
}

struct ErasedComposition {
    composition: Composition,
    revision: u64,
}

#[derive(Clone)]
struct InputRuleUndo {
    before: Checkpoint,
    trigger_range: Range<usize>,
    trigger_text: String,
    stored_marks: Option<Vec<Value>>,
    marks_chosen: bool,
    revision: u64,
}

struct Typing {
    revision: u64,
    at: Instant,
}

#[derive(Clone, Debug)]
pub struct Mapping {
    pub old: Range<usize>,
    pub inserted: usize,
}

impl Mapping {
    pub fn map(&self, position: usize, after: bool) -> usize {
        if position < self.old.start {
            position
        } else if position > self.old.end {
            position - self.old.len() + self.inserted
        } else {
            self.old.start + if after { self.inserted } else { 0 }
        }
    }

    pub fn map_anchor(&self, range: Range<usize>) -> Option<Range<usize>> {
        let start = self.map(range.start, true);
        let end = self.map(range.end, false);
        (start < end).then_some(start..end)
    }
}

pub struct EditorModel {
    pub document: Document,
    pub selection: Selection,
    pub revision: u64,
    pub last_mapping: Option<Mapping>,
    pub read_only: bool,
    pub allow_underline: bool,
    stored_marks: Option<Vec<Value>>,
    undo: VecDeque<HistoryEntry>,
    redo: Vec<HistoryEntry>,
    history_bytes: usize,
    composition: Option<Composition>,
    erased_composition: Option<ErasedComposition>,
    replaced_title: Option<NodeRef>,
    batch_cost: Option<usize>,
    last_input_rule: Option<InputRuleUndo>,
    typing: Option<Typing>,
    joining_bytes: Option<usize>,
}

impl EditorModel {
    pub fn new(document: Document) -> Self {
        let selection = Selection::caret(document.first_caret());
        Self {
            document,
            selection,
            revision: 0,
            last_mapping: None,
            read_only: false,
            allow_underline: true,
            stored_marks: None,
            undo: VecDeque::new(),
            redo: Vec::new(),
            history_bytes: 0,
            composition: None,
            erased_composition: None,
            replaced_title: None,
            batch_cost: None,
            last_input_rule: None,
            typing: None,
            joining_bytes: None,
        }
    }

    fn checkpoint(&self) -> Checkpoint {
        Checkpoint {
            root: self.document.root.clone(),
            selection: self.selection,
            replaced_title: self.replaced_title().is_some(),
        }
    }

    fn restore(&mut self, checkpoint: &Checkpoint) {
        self.document.root = checkpoint.root.clone();
        self.replaced_title = self
            .document
            .root
            .children
            .get(0)
            .filter(|_| checkpoint.replaced_title)
            .cloned();
        self.selection = checkpoint.selection;
        self.stored_marks = None;
        self.last_mapping = None;
        self.last_input_rule = None;
        self.revision += 1;
    }

    fn ensure_editable(&self) -> EditResult<()> {
        if self.read_only {
            Err("Document is read-only".into())
        } else {
            Ok(())
        }
    }

    fn record(&mut self, before: Checkpoint, bytes: usize) {
        self.revision += 1;
        if let Some(cost) = &mut self.batch_cost {
            *cost += bytes;
            return;
        }
        if let Some(composition) = &mut self.composition {
            composition.bytes += bytes;
            return;
        }
        self.push_history(before, bytes);
    }

    pub fn transaction(
        &mut self,
        action: impl FnOnce(&mut Self) -> EditResult<()>,
    ) -> EditResult<()> {
        self.ensure_editable()?;
        if self.batch_cost.is_some() {
            return action(self);
        }
        let before = self.checkpoint();
        let revision = self.revision;
        let mapping = self.last_mapping.take();
        let marks = self.stored_marks.clone();
        let input_rule = self.last_input_rule.clone();
        self.batch_cost = Some(0);
        let result = action(self).and_then(|()| {
            if self.document.too_deep_to_save() {
                Err(crate::i18n::NESTED_TOO_DEEPLY.into())
            } else {
                Ok(())
            }
        });
        let cost = self.batch_cost.take().expect("active transaction");
        if result.is_err() {
            self.document.root = before.root;
            self.selection = before.selection;
            self.revision = revision;
            self.last_mapping = mapping;
            self.stored_marks = marks;
            self.last_input_rule = input_rule;
        } else if revision != self.revision {
            if let Some(composition) = &mut self.composition {
                composition.bytes += cost;
            } else {
                self.push_history(before, cost);
            }
        }
        result
    }

    fn push_history(&mut self, mut before: Checkpoint, mut bytes: usize) {
        self.redo.clear();
        if self.replaced_title().is_none() {
            self.replaced_title = None;
        }
        if let Some(joining) = self.joining_bytes.take()
            && let Some(group) = self.undo.pop_back()
        {
            self.history_bytes -= group.bytes;
            before = group.before;
            bytes = group.bytes + joining;
        }
        let entry = HistoryEntry {
            before,
            after: self.checkpoint(),
            bytes,
        };
        self.history_bytes += bytes;
        self.undo.push_back(entry);
        while (self.history_bytes > HISTORY_BYTES && self.undo.len() > 1)
            || self.undo.len() > HISTORY_ENTRIES
        {
            self.history_bytes -= self.undo.pop_front().expect("nonempty history").bytes;
        }
    }

    pub fn blocks_appended_in(&self, document: &Document) -> Option<Sequence<NodeRef>> {
        let (shown, stored) = (&self.document.root.children, &document.root.children);
        let (before, appended) = stored.split(shown.len());
        (0..shown.len())
            .all(|index| {
                matches!((shown.get(index), before.get(index)),
                    (Some(shown), Some(stored)) if shown.value() == stored.value())
            })
            .then_some(appended)
    }

    pub fn append_to_every_version(&mut self, blocks: &Sequence<NodeRef>) {
        let mut document = self.document.clone();
        let mut append = |root: &mut NodeRef, selection: &mut Selection| {
            document.root = root.clone();
            let units = document.units();
            for end in [&mut selection.anchor, &mut selection.head] {
                if *end >= units {
                    *end = document.normalize_caret(*end, true);
                }
            }
            *root = root.with_children(root.children.concat(blocks));
        };
        append(&mut self.document.root, &mut self.selection);
        for entry in self.undo.iter_mut().chain(&mut self.redo) {
            append(&mut entry.before.root, &mut entry.before.selection);
            append(&mut entry.after.root, &mut entry.after.selection);
        }
        self.last_mapping = None;
        self.last_input_rule = None;
        self.typing = None;
        self.erased_composition = None;
    }

    pub fn select(&mut self, selection: Selection) {
        self.selection = selection;
        self.stored_marks = None;
        self.last_input_rule = None;
        self.typing = None;
        self.erased_composition = None;
    }

    pub fn edit_at(
        &mut self,
        selection: Selection,
        edit: impl FnOnce(&mut Self) -> EditResult<()>,
    ) -> EditResult<()> {
        let before = self.selection;
        let marks = self.stored_marks.clone();
        let input_rule = self.last_input_rule.clone();
        let typing = self.typing.take();
        self.select(selection);
        edit(self).inspect_err(|_| {
            self.selection = before;
            self.stored_marks = marks;
            self.last_input_rule = input_rule;
            self.typing = typing;
        })
    }

    pub fn normalize_endpoint(&self, position: usize, prefer_end: bool) -> usize {
        if position == 0 || position >= self.document.units() {
            self.document.normalize_caret(position, prefer_end)
        } else {
            position
        }
    }

    pub fn ensure_image_trailing_paragraphs(&mut self) -> bool {
        let insertions = self.document.ensure_image_trailing_paragraphs_offsets();
        if insertions.is_empty() {
            return false;
        }
        let remap = |pos: usize| pos + insertions.iter().filter(|&&at| at <= pos).count() * 2;
        self.selection = Selection {
            anchor: remap(self.selection.anchor),
            head: remap(self.selection.head),
        };
        if let Some(composition) = &mut self.composition {
            composition.range = remap(composition.range.start)..remap(composition.range.end);
        }
        if let Some(last) = self.undo.back_mut() {
            last.after.root = self.document.root.clone();
            last.after.selection = Selection {
                anchor: remap(last.after.selection.anchor),
                head: remap(last.after.selection.head),
            };
        }
        true
    }

    pub fn move_document_boundary(&mut self, end: bool, extend: bool) {
        let head = self.document.edge_caret(end);
        self.select(Selection {
            anchor: if extend { self.selection.anchor } else { head },
            head,
        });
    }

    pub fn marked_range(&self) -> Option<Range<usize>> {
        self.composition
            .as_ref()
            .map(|composition| composition.range.clone())
    }

    pub fn composing(&self) -> bool {
        self.composition.is_some()
    }

    pub fn has_history(&self) -> bool {
        !self.undo.is_empty() || !self.redo.is_empty()
    }

    pub fn replace(&mut self, range: Range<usize>, text: &str) -> EditResult<()> {
        self.transaction(|model| model.replace_inner(range, text).map(|_| ()))
    }

    fn replace_inner(&mut self, mut range: Range<usize>, text: &str) -> EditResult<usize> {
        self.ensure_editable()?;
        self.last_input_rule = None;
        if text.len() > MAX_INSERT_BYTES {
            return Err("Paste exceeds the 1 MiB transaction limit".into());
        }
        if range.start > range.end {
            return Err("Invalid replacement range".into());
        }
        if range.start == 0 && range.end == self.document.units() {
            super::transform::removable(&self.document.root)?;
            let fields = Arc::new(Map::from_iter([("type".into(), json!("text"))]));
            let paragraph = Node::fresh(
                "paragraph",
                if text.is_empty() {
                    Sequence::default()
                } else {
                    Sequence::one(Node::text_node(text, fields))
                },
            );
            let before = self.checkpoint();
            self.document.root = self.document.root.with_children(Sequence::one(paragraph));
            self.selection = Selection::caret(1 + text.encode_utf16().count());
            self.last_mapping = Some(Mapping {
                old: range.clone(),
                inserted: self.document.units(),
            });
            self.record(before, text.len() + range.len() * 4 + 4096);
            return Ok(1);
        }
        let original_range = range.clone();
        let original_units = self.document.units();
        if range.start == 0 {
            range.start = self.document.normalize_caret(0, false);
        }
        if range.end == original_units {
            range.end = self.document.normalize_caret(range.end, true);
        }
        if range.start > range.end {
            range.end = range.start;
        }
        let remove_leading =
            !original_range.is_empty() && original_range.start == 0 && range.start > 0;
        let remove_trailing = !original_range.is_empty()
            && original_range.end == original_units
            && range.end < original_units;
        let from = self.document.resolve(range.start)?;
        let to = self.document.resolve(range.end)?;
        super::transform::removable_inline(
            &from.node.children,
            from.offset..if from.path == to.path {
                to.offset
            } else {
                from.node.children.units()
            },
        )?;
        if from.path != to.path {
            super::transform::removable_inline(&to.node.children, 0..to.offset)?;
        }
        let from_cell = self.enclosing_table_cell(&from.path);
        let to_cell = self.enclosing_table_cell(&to.path);
        let effective_start = if remove_leading { 0 } else { range.start };
        let effective_end = if remove_trailing {
            original_units
        } else {
            range.end
        };
        let crosses_table_cell = match (from_cell, to_cell) {
            (None, None) => false,
            (Some(fc), Some(tc)) if fc == tc => {
                let cell_start = self.document.position_at_path(fc).unwrap_or(0);
                let cell_end = cell_start + self.document.node(fc).map_or(0, |node| node.units());
                effective_start < cell_start || effective_end > cell_end
            }
            _ => true,
        };
        if crosses_table_cell {
            let from_fields = self.insertion_fields(&from.node, from.offset);
            let mapped_old = effective_start..effective_end;
            let (root, caret_target) = super::transform::replace_preserving_table(
                &self.document,
                mapped_old.clone(),
                &from,
                from_cell.is_none(),
                text,
                &from_fields,
            )?;
            let before = self.checkpoint();
            self.document.root = root;
            let inserted_units = text.encode_utf16().count();
            let insert_start = caret_target
                .and_then(|(id, offset)| {
                    self.document.position_at_id(id).map(|pos| pos + 1 + offset)
                })
                .unwrap_or_else(|| self.document.first_caret());
            self.selection = Selection::caret(insert_start + inserted_units);
            let removed = mapped_old.len();
            let new_units = self.document.units();
            self.last_mapping = Some(Mapping {
                inserted: (new_units + removed).saturating_sub(original_units),
                old: mapped_old,
            });
            self.record(
                before,
                text.len() + removed * 4 + 2048 * (from.path.len() + to.path.len()),
            );
            return Ok(insert_start);
        }
        let (left, _) = split_inline(&from.node.children, from.offset)?;
        let (_, mut right) = split_inline(&to.node.children, to.offset)?;
        if from.path != to.path && from.node.kind() == "codeBlock" {
            right = code_content(&right)?;
        }
        let fields = self.insertion_fields(&from.node, from.offset);
        let inserted = if text.is_empty() {
            Sequence::default()
        } else {
            Sequence::one(Node::text_node(text, fields))
        };
        let children = concat_inline(&concat_inline(&left, &inserted), &right);
        let before = self.checkpoint();
        if from.path == to.path && !remove_leading && !remove_trailing {
            self.document
                .replace_node(&from.path, from.node.with_children(children));
        } else {
            let delete_start = if remove_leading { 0 } else { from.start - 1 };
            let delete_end = if remove_trailing {
                original_units
            } else {
                to.start + to.node.children.units() + 1
            };
            self.document.root = super::transform::replace_across_range(
                &self.document,
                &from,
                &to,
                delete_start..delete_end,
                children,
            )?;
        }
        let inserted = text.encode_utf16().count();
        let insert_start = if remove_leading {
            self.document
                .position_at_id(from.node.id)
                .map_or(1, |pos| pos + 1 + from.offset)
        } else {
            range.start
        };
        self.selection = Selection::caret(insert_start + inserted);
        let mapped_old = (if remove_leading { 0 } else { range.start })..(if remove_trailing {
            original_units
        } else {
            range.end
        });
        let removed = mapped_old.len();
        self.last_mapping = Some(Mapping {
            inserted: (insert_start + inserted).saturating_sub(mapped_old.start),
            old: mapped_old,
        });
        self.record(
            before,
            text.len() + removed * 4 + 2048 * (from.path.len() + to.path.len()),
        );
        Ok(insert_start)
    }

    pub fn type_text(&mut self, range: Range<usize>, text: &str) -> EditResult<()> {
        self.ensure_editable()?;
        self.resume_erased_composition(&range);
        if self.apply_input_rule(&range, text) {
            return Ok(());
        }
        self.replace(range, text)
            .inspect_err(|_| self.end_erased_composition())
    }

    pub fn type_text_at(
        &mut self,
        range: Range<usize>,
        text: &str,
        now: Instant,
    ) -> EditResult<()> {
        self.ensure_editable()?;
        self.resume_erased_composition(&range);
        let previous = self.typing.take();
        if self.apply_input_rule(&range, text) {
            return Ok(());
        }
        let typed = self.composition.is_none()
            && range == self.selection.range()
            && text.graphemes(true).count() == 1;
        let joins = typed
            && range.is_empty()
            && previous.is_some_and(|typing| {
                typing.revision == self.revision && now.duration_since(typing.at) < TYPING_PAUSE
            });
        self.joining_bytes = joins.then_some(text.len());
        let result = self
            .replace(range, text)
            .inspect_err(|_| self.end_erased_composition());
        self.joining_bytes = None;
        if typed && result.is_ok() {
            self.typing = Some(Typing {
                revision: self.revision,
                at: now,
            });
        }
        result
    }

    fn apply_input_rule(&mut self, range: &Range<usize>, text: &str) -> bool {
        if !range.is_empty() || text.chars().count() != 1 || self.composition.is_some() {
            return false;
        }
        let before = self.checkpoint();
        let stored_marks = self.stored_marks.clone();
        let applied = matches!(self.try_input_rule(range.clone(), text), Some(Ok(())));
        if applied {
            self.last_input_rule = Some(InputRuleUndo {
                before,
                trigger_range: range.clone(),
                trigger_text: text.to_owned(),
                stored_marks,
                marks_chosen: false,
                revision: self.revision,
            });
        }
        applied
    }

    pub fn undo_input_rule(&mut self) -> EditResult<bool> {
        self.ensure_editable()?;
        let Some(rule) = self.last_input_rule.take() else {
            return Ok(false);
        };
        if rule.revision != self.revision || !self.selection.is_empty() {
            return Ok(false);
        }
        self.transaction(|model| {
            let before = model.checkpoint();
            model.document.root = rule.before.root;
            model.selection = rule.before.selection;
            let chosen = model.stored_marks.take();
            model.stored_marks = rule.stored_marks;
            model.replace(rule.trigger_range, &rule.trigger_text)?;
            if rule.marks_chosen {
                model.stored_marks = chosen;
            }
            model.record(before, 4096);
            Ok(())
        })?;
        self.last_input_rule = None;
        Ok(true)
    }

    fn try_input_rule(&mut self, range: Range<usize>, text: &str) -> Option<EditResult<()>> {
        let resolved = self.document.resolve(range.start).ok()?;
        let fields = self.insertion_fields(&resolved.node, resolved.offset);
        let marks = fields.get("marks").and_then(Value::as_array);
        let in_code = resolved.node.kind() == "codeBlock"
            || marks.is_some_and(|marks| marks.iter().any(|mark| mark["type"] == "code"));
        if in_code {
            return None;
        }
        let typed_link = marks
            .into_iter()
            .flatten()
            .find(|mark| mark["type"] == "link");

        if resolved.node.kind() == "paragraph" && resolved.offset <= 64 {
            let prefix_slice = split_inline(&resolved.node.children, resolved.offset)
                .ok()
                .map(|(left, _)| left);
            if let Some(prefix_slice) = prefix_slice {
                let mut all_text = true;
                prefix_slice.visit(&mut |child| {
                    if child.text.is_none() {
                        all_text = false;
                    }
                });
                if all_text && mask_links_and_code(&prefix_slice, typed_link).1 == resolved.offset {
                    let prefix = inline_text(&prefix_slice);
                    let candidate = format!("{prefix}{text}");
                    if let Some(res) =
                        self.try_block_input_rule(&resolved, &candidate, resolved.offset)
                    {
                        return Some(res);
                    }
                }
            }
        }

        let (left, tail_at_block_start) =
            inline_before(&resolved.node.children, resolved.offset, 128)?;
        let (mut masked_tail, mut unlinked_units) = mask_links_and_code(&left, typed_link);
        if !text.starts_with(char::is_alphanumeric) {
            let start = resolved.offset - left.units();
            let before = word_before(&resolved.node.children, start, typed_link);
            if mask_addresses(&mut masked_tail, &before.unwrap_or_default()) {
                unlinked_units = 0;
            }
        }
        self.try_inline_input_rule(
            &range,
            &left,
            &masked_tail,
            unlinked_units,
            tail_at_block_start,
            text,
        )
    }

    fn try_block_input_rule(
        &mut self,
        resolved: &super::document::Resolved,
        candidate: &str,
        prefix_units: usize,
    ) -> Option<EditResult<()>> {
        if let Some(hashes) = candidate.strip_suffix(' ')
            && (1..=6).contains(&hashes.len())
            && hashes.bytes().all(|b| b == b'#')
        {
            let level = hashes.len() as u8;
            let start = resolved.start;
            return Some(self.transaction(|model| {
                model.replace(start..start + prefix_units, "")?;
                model.set_block("heading", Some(level))
            }));
        }

        if candidate == "```" {
            let start = resolved.start;
            return Some(self.transaction(|model| {
                model.replace(start..start + prefix_units, "")?;
                model.set_block("codeBlock", None)
            }));
        }

        if matches!(candidate, "--- " | "___ " | "*** ") {
            let start = resolved.start;
            return Some(self.transaction(|model| {
                let res = model.document.resolve(start)?;
                let (_, right) = split_inline(&res.node.children, prefix_units)?;
                let path = &res.path[..res.path.len() - 1];
                let index = *res.path.last().expect("paragraph");
                let parent = model.document.node(path).expect("parent");
                if !matches!(
                    parent.kind(),
                    "doc" | "blockquote" | "listItem" | "taskItem" | "tableCell" | "tableHeader"
                ) {
                    return Err("Cannot insert divider here".into());
                }
                let before = model.checkpoint();
                let hr = Node::fresh("horizontalRule", Sequence::default());
                let next_para = Node::fresh("paragraph", right);
                let inserted = Sequence::from_items([hr, next_para]);
                model.document.replace_node(
                    path,
                    parent.with_children(parent.children.splice(index..index + 1, &inserted)),
                );
                let caret = start - 1 + inserted.prefix(1) + 1;
                model.selection = Selection::caret(caret);
                model.record(before, 8192);
                Ok(())
            }));
        }

        if candidate
            .strip_suffix(' ')
            .is_some_and(|s| s.trim_start() == ">")
        {
            let start = resolved.start;
            return Some(self.transaction(|model| {
                model.replace(start..start + prefix_units, "")?;
                model.wrap_block("blockquote")
            }));
        }

        if let Some(inner) = candidate
            .strip_suffix(' ')
            .map(str::trim_start)
            .and_then(|s| s.strip_prefix('['))
            .and_then(|s| s.strip_suffix(']'))
            && matches!(inner, "" | " " | "x" | "X")
        {
            let checked = matches!(inner, "x" | "X");
            return self.apply_task_list_input_rule(resolved, prefix_units, checked);
        }

        let parent = (resolved.path.len() >= 2)
            .then(|| {
                self.document
                    .node(&resolved.path[..resolved.path.len() - 1])
            })
            .flatten();
        let in_list_item = parent
            .as_ref()
            .is_some_and(|p| matches!(p.kind(), "listItem" | "taskItem"));

        if !in_list_item
            && candidate
                .strip_suffix(' ')
                .is_some_and(|s| matches!(s.trim_start(), "-" | "+" | "*"))
        {
            let start = resolved.start;
            return Some(self.transaction(|model| {
                model.replace(start..start + prefix_units, "")?;
                model.wrap_list_and_merge("bulletList", None)
            }));
        }

        if !in_list_item
            && let Some(digits) = candidate
                .strip_suffix(". ")
                .map(str::trim_start)
                .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            && let Ok(num) = digits.parse::<u64>()
        {
            let start = resolved.start;
            return Some(self.transaction(|model| {
                model.replace(start..start + prefix_units, "")?;
                model.wrap_list_and_merge("orderedList", Some(num))
            }));
        }

        None
    }

    fn wrap_list_and_merge(&mut self, kind: &str, start_num: Option<u64>) -> EditResult<()> {
        let resolved = self.document.resolve(self.selection.head)?;
        let container_path = &resolved.path[..resolved.path.len() - 1];
        let block_index = *resolved.path.last().expect("block");
        let container = self.document.node(container_path).expect("container");
        let item = Node::fresh("listItem", Sequence::one(resolved.node.clone()));
        let before = self.checkpoint();

        if block_index > 0
            && let Some(prev) = container.children.get(block_index - 1)
            && prev.kind() == kind
        {
            let can_merge = if kind == "orderedList" {
                let prev_start = prev.attr("start").and_then(Value::as_u64).unwrap_or(1);
                prev_start
                    .checked_add(prev.children.len() as u64)
                    .is_some_and(|expected| start_num.unwrap_or(1) == expected)
            } else {
                true
            };
            if can_merge {
                let merged = prev.with_children(prev.children.concat(&Sequence::one(item)));
                let prev_pos = self
                    .document
                    .position_at_path(container_path)
                    .expect("container")
                    + usize::from(container.kind() != "doc")
                    + container.children.prefix(block_index - 1);
                let caret = prev_pos + 1 + prev.children.units() + 2 + resolved.offset;
                self.document.replace_node(
                    container_path,
                    container.with_children(
                        container
                            .children
                            .splice(block_index - 1..block_index + 1, &Sequence::one(merged)),
                    ),
                );
                self.selection = Selection::caret(caret);
                self.record(before, 8192);
                return Ok(());
            }
        }

        let mut list = Node::fresh(kind, Sequence::one(item));
        if kind == "orderedList" {
            let mut fields = (*list.fields).clone();
            fields.insert("attrs".into(), json!({"start": start_num.unwrap_or(1)}));
            list = list.with_fields(fields);
        }
        self.document.replace_node(&resolved.path, list);
        self.selection.anchor += 2;
        self.selection.head += 2;
        self.record(before, 8192);
        Ok(())
    }

    fn apply_task_list_input_rule(
        &mut self,
        resolved: &super::document::Resolved,
        prefix_units: usize,
        checked: bool,
    ) -> Option<EditResult<()>> {
        let start = resolved.start;
        if resolved.path.len() >= 3 {
            let item_path = resolved.path[..resolved.path.len() - 1].to_vec();
            let list_path = &item_path[..item_path.len() - 1];
            let item_node = self.document.node(&item_path)?;
            let list_node = self.document.node(list_path)?;
            if item_node.kind() == "listItem"
                && matches!(list_node.kind(), "bulletList" | "orderedList")
                && *resolved.path.last()? == 0
            {
                return Some(self.transaction(|model| {
                    let (_, rest_inline) = split_inline(&resolved.node.children, prefix_units)?;
                    let new_first_para = resolved.node.with_children(rest_inline);
                    let rest_children = item_node.children.split(1).1;
                    let new_task_item = fresh_task_with_status(
                        Sequence::one(new_first_para).concat(&rest_children),
                        checked,
                    );
                    model.move_item_to_list(
                        &item_path,
                        new_task_item,
                        list_as(&list_node, "taskList").with_children(Sequence::default()),
                        0,
                    );
                    Ok(())
                }));
            }
            if matches!(item_node.kind(), "listItem" | "taskItem") {
                return None;
            }
        }
        Some(self.transaction(|model| {
            model.replace(start..start + prefix_units, "")?;
            let res = model.document.resolve(model.selection.head)?;
            let task_list = Node::fresh(
                "taskList",
                Sequence::one(fresh_task_with_status(
                    Sequence::one(res.node.clone()),
                    checked,
                )),
            );
            let before = model.checkpoint();
            model.document.replace_node(&res.path, task_list);
            model.selection.anchor += 2;
            model.selection.head += 2;
            model.record(before, 8192);
            Ok(())
        }))
    }

    fn move_item_to_list(
        &mut self,
        item_path: &[usize],
        item: NodeRef,
        empty_list: NodeRef,
        caret_offset: usize,
    ) {
        let (&item_index, list_path) = item_path.split_last().expect("item");
        let (&list_index, container_path) = list_path.split_last().expect("list");
        let list = self.document.node(list_path).expect("list");
        let container = self.document.node(container_path).expect("container");
        let leading = list.children.split(item_index).0;
        let has_trailing = item_index + 1 < list.children.len();
        let kind = empty_list.kind();
        let same_indent = |other: &NodeRef| other.attr("indent") == list.attr("indent");
        let above = (leading.len() == 0 && list_index > 0)
            .then(|| container.children.get(list_index - 1).cloned())
            .flatten()
            .filter(|above| above.kind() == kind);
        let number = above.as_ref().and_then(number_after);
        let previous =
            above.filter(|above| same_indent(above) && (kind != "orderedList" || number.is_some()));
        let target = match (&previous, number) {
            (Some(previous), _) => previous.clone(),
            (None, Some(number)) if kind == "orderedList" => starting_at(&empty_list, number),
            _ => empty_list.clone(),
        };
        let next = (!has_trailing)
            .then(|| container.children.get(list_index + 1).cloned())
            .flatten()
            .filter(|next| {
                next.kind() == kind
                    && same_indent(next)
                    && (kind != "orderedList"
                        || number_after(&target).and_then(|number| number.checked_add(1))
                            == Some(first_number(next)))
            });
        let start = list_index - usize::from(previous.is_some());
        let end = list_index + 1 + usize::from(next.is_some());
        let mut lists = Sequence::default();
        if leading.len() > 0 {
            lists = Sequence::one(list.with_children(leading));
        }
        let caret = self
            .document
            .position_at_path(container_path)
            .expect("container position")
            + usize::from(container.kind() != "doc")
            + container.children.prefix(start)
            + lists.units()
            + 1
            + target.children.units()
            + 2
            + caret_offset;
        let mut items = target.children.concat(&Sequence::one(item));
        if let Some(next) = next {
            items = items.concat(&next.children);
        }
        lists = lists.concat(&Sequence::one(target.with_children(items)));
        if has_trailing {
            lists = lists.concat(&Sequence::one(rows_after(&list, item_index)));
        }
        let before = self.checkpoint();
        self.document.replace_node(
            container_path,
            container.with_children(container.children.splice(start..end, &lists)),
        );
        self.selection = Selection::caret(caret);
        self.record(before, 16384);
    }

    fn try_inline_input_rule(
        &mut self,
        range: &Range<usize>,
        left: &Sequence<NodeRef>,
        masked_tail: &str,
        unlinked_units: usize,
        tail_at_block_start: bool,
        text: &str,
    ) -> Option<EditResult<()>> {
        let tail = inline_text(left);
        let candidate = format!("{tail}{text}");
        let trigger_units = text.encode_utf16().count();

        const SYMBOLS: [(&str, &str); 10] = [
            ("<->", "↔"),
            ("←>", "↔"),
            ("==>", "⇒"),
            ("<==", "⇐"),
            ("<=>", "⇔"),
            ("+/-", "±"),
            ("=/=", "≠"),
            ("->", "→"),
            ("<-", "←"),
            ("+-", "±"),
        ];
        for (pat, replacement) in SYMBOLS {
            if candidate.ends_with(pat) {
                let remove_before = pat.encode_utf16().count().saturating_sub(trigger_units);
                if unlinked_units >= remove_before {
                    return Some(
                        self.replace_shortcut(range.start - remove_before..range.end, replacement),
                    );
                }
            }
        }

        if text == "-"
            && unlinked_units >= 1
            && tail.ends_with('-')
            && tail.chars().rev().nth(1).is_some_and(|c| c != '-')
        {
            return Some(self.replace_shortcut(range.start - 1..range.end, "—"));
        }

        if text == ")" {
            const ABBREVS: [(&str, &str); 3] = [("(tm)", "™"), ("(c)", "©"), ("(r)", "®")];
            let lower = candidate.to_ascii_lowercase();
            for (pat, replacement) in ABBREVS {
                if let Some(before_pat) = lower.strip_suffix(pat) {
                    let boundary = if before_pat.is_empty() {
                        tail_at_block_start
                    } else {
                        before_pat
                            .chars()
                            .last()
                            .is_some_and(|c| c.is_whitespace() || "([{".contains(c))
                    };
                    if boundary {
                        let remove_before =
                            pat.encode_utf16().count().saturating_sub(trigger_units);
                        if unlinked_units >= remove_before {
                            return Some(self.replace_shortcut(
                                range.start - remove_before..range.end,
                                replacement,
                            ));
                        }
                    }
                }
            }
        }

        if text
            .chars()
            .next()
            .is_some_and(|c| c.is_whitespace() || ".,;:!?".contains(c))
        {
            const FRACTIONS: [(&str, &str); 16] = [
                ("c/o", "℅"),
                ("1/2", "½"),
                ("1/3", "⅓"),
                ("1/4", "¼"),
                ("1/5", "⅕"),
                ("1/6", "⅙"),
                ("1/8", "⅛"),
                ("2/3", "⅔"),
                ("2/5", "⅖"),
                ("3/4", "¾"),
                ("3/5", "⅗"),
                ("3/8", "⅜"),
                ("4/5", "⅘"),
                ("5/6", "⅚"),
                ("5/8", "⅝"),
                ("7/8", "⅞"),
            ];
            let lower_tail = tail.to_ascii_lowercase();
            for (pat, replacement) in FRACTIONS {
                if let Some(before_pat) = lower_tail.strip_suffix(pat) {
                    let boundary = if before_pat.is_empty() {
                        tail_at_block_start
                    } else {
                        before_pat
                            .chars()
                            .last()
                            .is_some_and(|c| c.is_whitespace() || "([{".contains(c))
                    };
                    if boundary {
                        let remove_before = pat.encode_utf16().count();
                        if unlinked_units >= remove_before {
                            let mut out = String::from(replacement);
                            out.push_str(text);
                            return Some(
                                self.replace_shortcut(range.start - remove_before..range.end, &out),
                            );
                        }
                    }
                }
            }
        }

        if text == "." && unlinked_units >= 2 && tail.ends_with("..") {
            return Some(self.replace_shortcut(range.start - 2..range.end, "…"));
        }

        if matches!(text, "\"" | "'") {
            let open = tail
                .chars()
                .last()
                .is_none_or(|c| c.is_whitespace() || "{[(<'\"‘“".contains(c));
            let quote = match (text, open) {
                ("\"", true) => "“",
                ("\"", false) => "”",
                (_, true) => "‘",
                _ => "’",
            };
            return Some(self.replace(range.clone(), quote));
        }

        let unmasked = candidate;
        let candidate = format!("{masked_tail}{text}");
        const MARK_RULES: [(&str, &str); 8] = [
            ("**", "bold"),
            ("__", "bold"),
            ("~~", "strike"),
            ("==", "highlight"),
            ("*", "italic"),
            ("_", "italic"),
            ("~", "strike"),
            ("`", "code"),
        ];
        for (delim, mark) in MARK_RULES {
            if let Some(delim_char) = delim.chars().next()
                && text.starts_with(delim_char)
                && let Some(content) =
                    match_delimited_suffix(&candidate, delim, tail_at_block_start)
            {
                let delim_units = delim.encode_utf16().count();
                let content_units = content.encode_utf16().count();
                let in_doc_units = delim_units + content_units + (delim_units - 1);
                let clears_marks = mark == "code"
                    && match_delimited_suffix(&unmasked, delim, tail_at_block_start)
                        .is_none_or(|content| content.encode_utf16().count() != content_units)
                    && has_marks(left, in_doc_units);
                if range.start >= in_doc_units && !clears_marks {
                    let open_start = range.start - in_doc_units;
                    let close_in_doc = delim_units - 1;
                    let range_end = range.end;
                    return Some(self.apply_mark_input_rule(
                        open_start,
                        delim_units,
                        content_units,
                        close_in_doc,
                        range_end,
                        mark,
                    ));
                }
            }
        }

        if self.allow_underline
            && text == ">"
            && candidate.len() >= 8
            && candidate.as_bytes()[candidate.len() - 4..].eq_ignore_ascii_case(b"</u>")
        {
            let before_close = &candidate[..candidate.len() - 4];
            let lower_before = before_close.to_ascii_lowercase();
            if let Some(open_idx) = lower_before.rfind("<u>") {
                let content = &before_close[open_idx + 3..];
                if !content.is_empty() && !content.contains('<') {
                    let open_units = 3usize;
                    let content_units = content.encode_utf16().count();
                    let close_in_doc = 3usize;
                    let in_doc_units = open_units + content_units + close_in_doc;
                    if range.start >= in_doc_units {
                        let open_start = range.start - in_doc_units;
                        let range_end = range.end;
                        return Some(self.apply_mark_input_rule(
                            open_start,
                            open_units,
                            content_units,
                            close_in_doc,
                            range_end,
                            "underline",
                        ));
                    }
                }
            }
        }

        None
    }

    fn apply_mark_input_rule(
        &mut self,
        open_start: usize,
        open_units: usize,
        content_units: usize,
        close_in_doc: usize,
        range_end: usize,
        mark: &str,
    ) -> EditResult<()> {
        self.transaction(|model| {
            if close_in_doc > 0 {
                model.replace(range_end - close_in_doc..range_end, "")?;
            }
            model.replace(open_start..open_start + open_units, "")?;
            model.selection = Selection {
                anchor: open_start,
                head: open_start + content_units,
            };
            model.apply_mark(mark, Some(true))?;
            let caret = open_start + content_units;
            let resolved = model.document.resolve(caret)?;
            let fields = model.insertion_fields(&resolved.node, resolved.offset);
            let mut next_marks = fields
                .get("marks")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            next_marks.retain(|m| m["type"] != mark);
            model.selection = Selection::caret(caret);
            model.stored_marks = Some(next_marks);
            Ok(())
        })
    }

    pub fn replace_all(&mut self, fragment: Document) -> EditResult<()> {
        let selection = self.selection;
        self.select(Selection {
            anchor: 0,
            head: self.document.units(),
        });
        let result = self.insert_slice(fragment, false);
        if result.is_err() {
            self.selection = selection;
        }
        result
    }

    pub fn insert_slice(&mut self, fragment: Document, open: bool) -> EditResult<()> {
        let mut pasted = HashSet::new();
        fragment
            .root
            .children
            .visit(&mut |node| task_nodes(node, &mut pasted));
        self.transaction(|model| {
            model.insert_slice_inner(fragment, open)?;
            if !pasted.is_empty() {
                model.distinct_tasks(&pasted);
            }
            Ok(())
        })
    }

    fn distinct_tasks(&mut self, inserted: &HashSet<NodeId>) {
        fn identities(node: &NodeRef, inserted: &HashSet<NodeId>, seen: &mut [HashSet<String>; 2]) {
            if node.kind() == "taskItem" && !inserted.contains(&node.id) {
                for (seen, key) in seen.iter_mut().zip(["taskId", "taskItemId"]) {
                    if let Some(id) = node.attr(key).and_then(Value::as_str) {
                        seen.insert(id.to_owned());
                    }
                }
            }
            node.children
                .visit(&mut |child| identities(child, inserted, seen));
        }
        fn rewrite(
            node: &NodeRef,
            inserted: &HashSet<NodeId>,
            seen: &mut [HashSet<String>; 2],
        ) -> Option<NodeRef> {
            let mut renamed = None;
            if node.kind() == "taskItem" && inserted.contains(&node.id) {
                let mut attrs = node.attrs().cloned().unwrap_or_default();
                let mut fresh = false;
                for (seen, key) in seen.iter_mut().zip(["taskId", "taskItemId"]) {
                    let id = match attrs.get(key).and_then(Value::as_str) {
                        Some(id) if !id.trim().is_empty() && !seen.contains(id) => id.to_owned(),
                        _ => {
                            fresh = true;
                            uuid::Uuid::new_v4().to_string()
                        }
                    };
                    attrs.insert(key.into(), json!(id));
                    seen.insert(id);
                }
                if fresh {
                    let mut fields = (*node.fields).clone();
                    fields.insert("attrs".into(), attrs.into());
                    renamed = Some(node.with_fields(fields));
                }
            }
            rewrite_children(renamed.as_ref().unwrap_or(node), inserted, seen).or(renamed)
        }
        fn rewrite_children(
            node: &NodeRef,
            inserted: &HashSet<NodeId>,
            seen: &mut [HashSet<String>; 2],
        ) -> Option<NodeRef> {
            let mut children = Vec::with_capacity(node.children.len());
            let mut changed = false;
            node.children.visit(&mut |child| {
                let next = rewrite(child, inserted, seen);
                changed |= next.is_some();
                children.push(next.unwrap_or_else(|| child.clone()));
            });
            changed.then(|| node.with_children(Sequence::from_items(children)))
        }
        let mut seen = [HashSet::new(), HashSet::new()];
        identities(&self.document.root, inserted, &mut seen);
        if let Some(root) = rewrite(&self.document.root, inserted, &mut seen) {
            self.document.root = root;
        }
    }

    fn insert_slice_inner(&mut self, fragment: Document, open: bool) -> EditResult<()> {
        self.ensure_editable()?;
        if self.composing() {
            return Err("Finish composition before pasting rich content".into());
        }
        let range = self.selection.range();
        let empty_document = range.is_empty()
            && range.start == self.document.first_caret()
            && self.document.root.children.len() == 1
            && self
                .document
                .root
                .children
                .get(0)
                .is_some_and(|node| node.kind() == "paragraph" && node.children.len() == 0);
        if (range.start == 0 && range.end == self.document.units()) || empty_document {
            super::transform::removable(&self.document.root)?;
            let before = self.checkpoint();
            let cost = fragment.original.len() + range.len() * 4 + 4096;
            self.document.root = self
                .document
                .root
                .with_children(fragment.root.children.clone());
            self.selection = Selection::caret(self.document.edge_caret(true));
            self.record(before, cost);
            return Ok(());
        }
        let mut from = self.document.resolve(range.start)?;
        let mut to = self.document.resolve(range.end)?;
        if from.path != to.path {
            self.replace(range, "")?;
            from = self.document.resolve(self.selection.head)?;
            to = self.document.resolve(self.selection.head)?;
        }
        let range = self.selection.range();
        super::transform::removable_inline(&from.node.children, from.offset..to.offset)?;
        let first = fragment
            .root
            .children
            .get(0)
            .ok_or("Empty clipboard slice")?;
        let last = fragment
            .root
            .children
            .get(fragment.root.children.len() - 1)
            .expect("first");
        if from.node.kind() == "codeBlock" {
            super::transform::removable(&fragment.root)?;
            let blocks = super::transform::selected_blocks(&fragment, 0..fragment.units())?;
            let text = blocks
                .iter()
                .map(|block| inline_text(&block.node.children))
                .collect::<Vec<_>>()
                .join("\n");
            return self.replace(range, &text);
        }
        let (left, _) = split_inline(&from.node.children, from.offset)?;
        let (_, right) = split_inline(&from.node.children, to.offset)?;
        let before = self.checkpoint();
        if fragment.root.children.len() == 1 && open && first.is_textblock() {
            self.document.replace_node(
                &from.path,
                from.node.with_children(concat_inline(
                    &concat_inline(&left, &first.children),
                    &right,
                )),
            );
            self.selection = Selection::caret(range.start + first.children.units());
        } else {
            let path = &from.path[..from.path.len() - 1];
            let index = *from.path.last().expect("textblock");
            let parent = self.document.node(path).expect("parent");
            let mut inserted = fragment.root.children.clone();
            if open && first.is_textblock() && last.is_textblock() {
                inserted = inserted.splice(
                    0..1,
                    &Sequence::one(
                        from.node
                            .with_children(concat_inline(&left, &first.children)),
                    ),
                );
                inserted = inserted.splice(
                    inserted.len() - 1..inserted.len(),
                    &Sequence::one(last.with_children(concat_inline(&last.children, &right))),
                );
                let caret = from.start - 1
                    + inserted.prefix(inserted.len() - 1)
                    + 1
                    + last.children.units();
                self.selection = Selection::caret(caret);
            } else {
                inserted = Sequence::one(from.node.with_children(left))
                    .concat(&inserted)
                    .concat(&Sequence::one(Node::fresh("paragraph", right)));
                self.selection =
                    Selection::caret(from.start - 1 + inserted.prefix(inserted.len() - 1) + 1);
            }
            self.document.replace_node(
                path,
                parent.with_children(parent.children.splice(index..index + 1, &inserted)),
            );
        }
        self.record(before, fragment.original.len() + range.len() * 4 + 8192);
        Ok(())
    }

    fn replace_shortcut(&mut self, range: Range<usize>, replacement: &str) -> EditResult<()> {
        let marks = self.insertion_marks(range.end)?;
        let stored_marks = self.stored_marks.replace(marks);
        let result = self.replace(range, replacement);
        self.stored_marks = stored_marks;
        result
    }

    fn insertion_marks(&self, position: usize) -> EditResult<Vec<Value>> {
        let resolved = self.document.resolve(position)?;
        let fields = self.insertion_fields(&resolved.node, resolved.offset);
        let marks = fields.get("marks").and_then(Value::as_array);
        Ok(marks.cloned().unwrap_or_default())
    }

    fn insertion_fields(&self, block: &NodeRef, offset: usize) -> Arc<Map<String, Value>> {
        let previous = block.children.locate(offset.saturating_sub(1));
        let next = block.children.locate(offset);
        let source = previous
            .as_ref()
            .map(|(_, _, node)| *node)
            .or_else(|| next.as_ref().map(|(_, _, node)| *node));
        let marks = self.stored_marks.clone().unwrap_or_else(|| {
            let mut marks = source.map(|node| node.marks().to_vec()).unwrap_or_default();
            let at_link_end = offset == block.children.units()
                || match (previous, next) {
                    (Some((a, _, _)), Some((b, _, _))) => a != b,
                    _ => true,
                };
            if at_link_end || offset == 0 {
                marks.retain(|mark| mark.get("type").and_then(Value::as_str) != Some("link"));
            }
            marks
        });
        if let Some(node) = source.filter(|node| node.text.is_some() && node.marks() == marks) {
            return node.fields.clone();
        }
        let mut fields = source
            .filter(|node| node.text.is_some())
            .map(|node| (*node.fields).clone())
            .unwrap_or_else(|| Map::from_iter([("type".into(), json!("text"))]));
        if marks.is_empty() {
            fields.remove("marks");
        } else {
            fields.insert("marks".into(), marks.into());
        }
        Arc::new(fields)
    }

    pub fn compose(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        selected: Range<usize>,
    ) -> EditResult<()> {
        let replaces = range.as_ref().is_some_and(|range| !range.is_empty());
        let replacement = range
            .or_else(|| self.marked_range())
            .unwrap_or_else(|| self.selection.range());
        if selected.start > selected.end || selected.end > text.encode_utf16().count() {
            return Err("Composition selection is outside its text".into());
        }
        utf8(text, selected.start)?;
        utf8(text, selected.end)?;
        self.ensure_editable()?;
        if self.composition.is_none() && text.is_empty() && !replaces {
            return Ok(());
        }
        self.resume_erased_composition(&replacement);
        let new_composition = self.composition.is_none();
        if new_composition {
            self.composition = Some(Composition {
                before: self.checkpoint(),
                range: replacement.clone(),
                bytes: 0,
                replaced: !replacement.is_empty(),
            });
        } else if let Some(composition) = &mut self.composition {
            composition.replaced |= replacement.start < composition.range.start
                || replacement.end > composition.range.end;
        }
        let mut start = 0;
        if let Err(error) = self.transaction(|model| {
            start = model.replace_inner(replacement, text)?;
            Ok(())
        }) {
            if new_composition {
                self.composition = None;
            } else {
                self.end_erased_composition();
            }
            return Err(error);
        }
        let end = start + text.encode_utf16().count();
        self.composition
            .as_mut()
            .expect("composition started")
            .range = start..end;
        self.selection = Selection {
            anchor: start + selected.start,
            head: start + selected.end,
        };
        self.end_erased_composition();
        Ok(())
    }

    fn end_erased_composition(&mut self) {
        if let Some(composition) = self
            .composition
            .take_if(|composition| composition.range.is_empty())
        {
            if composition.replaced {
                self.push_history(composition.before.clone(), composition.bytes.max(2048));
            }
            self.erased_composition = Some(ErasedComposition {
                composition,
                revision: self.revision,
            });
        }
    }

    fn resume_erased_composition(&mut self, range: &Range<usize>) {
        if let Some(erased) = self.erased_composition.take()
            && erased.revision == self.revision
            && erased.composition.range == *range
        {
            if erased.composition.replaced
                && let Some(entry) = self.undo.pop_back()
            {
                self.history_bytes -= entry.bytes;
            }
            self.composition = Some(erased.composition);
        }
    }

    pub fn commit_composition(&mut self) {
        self.erased_composition = None;
        if let Some(composition) = self.composition.take() {
            self.push_history(composition.before, composition.bytes.max(2048));
        }
    }

    pub fn cancel_composition(&mut self) {
        if let Some(composition) = self.composition.take() {
            self.restore(&composition.before);
        }
    }

    pub fn undo(&mut self) -> EditResult<()> {
        self.ensure_editable()?;
        if self.composing() {
            self.cancel_composition();
            return Ok(());
        }
        if let Some(entry) = self.undo.pop_back() {
            self.history_bytes -= entry.bytes;
            self.restore(&entry.before);
            self.redo.push(entry);
        }
        Ok(())
    }

    pub fn redo(&mut self) -> EditResult<()> {
        self.ensure_editable()?;
        if self.composing() {
            return Err("Finish composition before redo".into());
        }
        if let Some(entry) = self.redo.pop() {
            self.restore(&entry.after);
            self.history_bytes += entry.bytes;
            self.undo.push_back(entry);
        }
        Ok(())
    }

    pub fn toggle_mark(&mut self, kind: &str) -> EditResult<()> {
        if kind == "underline" && !self.allow_underline {
            return Ok(());
        }
        self.transaction(|model| model.apply_mark(kind, None))
    }

    pub fn mark_active(&self, kind: &str) -> bool {
        let range = self.selection.range();
        let Ok(blocks) = super::transform::selected_blocks(&self.document, range.clone()) else {
            return false;
        };
        blocks.iter().any(|block| {
            let end = range
                .end
                .saturating_sub(block.start)
                .min(block.node.children.units());
            let start = range.start.saturating_sub(block.start);
            let Ok(selected) = split_inline(&block.node.children, end)
                .and_then(|(head, _)| split_inline(&head, start))
                .map(|(_, selected)| selected)
            else {
                return false;
            };
            let mut found = false;
            selected.visit(&mut |node| {
                found |=
                    node.text.is_some() && node.marks().iter().any(|mark| mark["type"] == kind);
            });
            found
        })
    }

    fn spans_blocks(&self, range: Range<usize>) -> bool {
        !range.is_empty()
            && match (
                self.document.resolve(range.start),
                self.document.resolve(range.end),
            ) {
                (Ok(from), Ok(to)) => from.path != to.path,
                _ => true,
            }
    }

    fn apply_mark(&mut self, kind: &str, enable: Option<bool>) -> EditResult<()> {
        self.ensure_editable()?;
        let range = self.selection.range();
        if self.spans_blocks(range.clone()) {
            let blocks = super::transform::selected_blocks(&self.document, range.clone())?;
            let mut all_marked = true;
            for block in &blocks {
                let end = range
                    .end
                    .saturating_sub(block.start)
                    .min(block.node.children.units());
                let start = range.start.saturating_sub(block.start);
                let selected = split_inline(&split_inline(&block.node.children, end)?.0, start)?.1;
                selected.visit(&mut |node| {
                    if node.text.is_some() && block.node.kind() != "codeBlock" {
                        all_marked &= node.marks().iter().any(|mark| mark["type"] == kind);
                    }
                });
            }
            return self.transaction(|model| {
                let selection = model.selection;
                for block in blocks {
                    model.selection = Selection {
                        anchor: range.start.max(block.start),
                        head: range.end.min(block.start + block.node.children.units()),
                    };
                    if !model.selection.is_empty() && block.node.kind() != "codeBlock" {
                        model.apply_mark(kind, Some(enable.unwrap_or(!all_marked)))?;
                    }
                }
                model.selection = selection;
                Ok(())
            });
        }
        let from = self.document.resolve(range.start)?;
        let to = self.document.resolve(range.end)?;
        if from.node.kind() == "codeBlock" {
            return Err("Code blocks do not accept formatting marks".into());
        }
        if kind == "code" {
            let mut unknown = false;
            from.node.children.visit(&mut |node| {
                unknown |= node.marks().iter().any(|mark| {
                    !matches!(
                        mark["type"].as_str(),
                        Some(
                            "bold"
                                | "italic"
                                | "underline"
                                | "strike"
                                | "highlight"
                                | "link"
                                | "code"
                        )
                    )
                });
            });
            if unknown {
                return Err(
                    "Code formatting would discard an unknown mark; original retained".into(),
                );
            }
        }
        if self.selection.is_empty() {
            let fields = self.insertion_fields(&from.node, from.offset);
            let mut marks = fields
                .get("marks")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            toggle_marks(&mut marks, kind, None);
            self.stored_marks = Some(marks);
            if let Some(rule) = &mut self.last_input_rule {
                rule.marks_chosen = true;
            }
            self.typing = None;
            return Ok(());
        }
        let (through, right) = split_inline(&from.node.children, to.offset)?;
        let (left, selected) = split_inline(&through, from.offset)?;
        let mut all_marked = true;
        selected.visit(&mut |node| {
            if node.text.is_some() {
                all_marked &= node.marks().iter().any(|mark| mark["type"] == kind);
            }
        });
        let mut changed = Vec::new();
        selected.visit(&mut |node| {
            if node.text.is_none() {
                changed.push(node.clone());
                return;
            }
            let mut fields = (*node.fields).clone();
            let mut marks = node.marks().to_vec();
            toggle_marks(&mut marks, kind, Some(enable.unwrap_or(!all_marked)));
            if marks.is_empty() {
                fields.remove("marks");
            } else {
                fields.insert("marks".into(), marks.into());
            }
            changed.push(node.with_fields(fields));
        });
        let before = self.checkpoint();
        self.document.replace_node(
            &from.path,
            from.node.with_children(concat_inline(
                &concat_inline(&left, &Sequence::from_items(changed)),
                &right,
            )),
        );
        self.record(before, 4096 + selected.len() * 1024);
        Ok(())
    }

    pub fn set_link(&mut self, href: &str) -> EditResult<()> {
        self.transaction(|model| model.set_link_inner(href))
    }

    fn set_link_inner(&mut self, href: &str) -> EditResult<()> {
        self.ensure_editable()?;
        if !href.is_empty() && !super::clipboard::openable_link(href) {
            return Err("Links must use HTTP or HTTPS".into());
        }
        let range = self.selection.range();
        if self.spans_blocks(range.clone()) {
            let blocks = super::transform::selected_blocks(&self.document, range.clone())?;
            return self.transaction(|model| {
                let selection = model.selection;
                for block in blocks {
                    model.selection = Selection {
                        anchor: range.start.max(block.start),
                        head: range.end.min(block.start + block.node.children.units()),
                    };
                    if !model.selection.is_empty() && block.node.kind() != "codeBlock" {
                        model.set_link(href)?;
                    }
                }
                model.selection = selection;
                Ok(())
            });
        }
        let from = self.document.resolve(range.start)?;
        let to = self.document.resolve(range.end)?;
        if range.is_empty() || from.node.kind() == "codeBlock" {
            return Err("Select link text inside one non-code block".into());
        }
        let (through, right) = split_inline(&from.node.children, to.offset)?;
        let (left, selected) = split_inline(&through, from.offset)?;
        let mut linked = Vec::new();
        selected.visit(&mut |node| {
            if node.text.is_none() {
                linked.push(node.clone());
                return;
            }
            let mut fields = (*node.fields).clone();
            let mut marks = node.marks().to_vec();
            marks.retain(|mark| mark["type"] != "link");
            if !href.is_empty() {
                marks.push(json!({"type":"link","attrs":{"href":href,"target":null}}));
            }
            fields.insert("marks".into(), marks.into());
            linked.push(node.with_fields(fields));
        });
        let before = self.checkpoint();
        self.document.replace_node(
            &from.path,
            from.node.with_children(concat_inline(
                &concat_inline(&left, &Sequence::from_items(linked)),
                &right,
            )),
        );
        self.record(before, selected.len() * 1024 + 4096);
        Ok(())
    }

    pub fn insert_inline_atom(&mut self, kind: &str, attrs: Map<String, Value>) -> EditResult<()> {
        self.transaction(|model| model.insert_inline_atom_inner(kind, attrs))
    }

    fn insert_inline_atom_inner(
        &mut self,
        kind: &str,
        attrs: Map<String, Value>,
    ) -> EditResult<()> {
        self.ensure_editable()?;
        if !matches!(kind, "mention-@" | "appLink" | "hardBreak" | "attachment") {
            return Err("Unsupported inline atom".into());
        }
        let range = self.selection.range();
        let mut from = self.document.resolve(range.start)?;
        let mut to = self.document.resolve(range.end)?;
        if from.node.kind() == "codeBlock" {
            return if kind == "hardBreak" {
                self.replace(range, "\n")
            } else {
                Err("Inline mentions cannot be inserted in code".into())
            };
        }
        if from.path != to.path {
            self.replace(range, "")?;
            from = self.document.resolve(self.selection.head)?;
            to = self.document.resolve(self.selection.head)?;
        }
        let range = self.selection.range();
        super::transform::removable_inline(&from.node.children, from.offset..to.offset)?;
        let (left, _) = split_inline(&from.node.children, from.offset)?;
        let (_, right) = split_inline(&from.node.children, to.offset)?;
        let node = Node::fresh(kind, Sequence::default());
        let mut fields = (*node.fields).clone();
        fields.insert("attrs".into(), attrs.into());
        let before = self.checkpoint();
        self.document.replace_node(
            &from.path,
            from.node.with_children(
                left.concat(&Sequence::one(node.with_fields(fields)))
                    .concat(&right),
            ),
        );
        self.selection = Selection::caret(range.start + 1);
        self.last_mapping = Some(Mapping {
            old: range,
            inserted: 1,
        });
        self.record(before, 8192);
        Ok(())
    }

    pub fn insert_block_atom(&mut self, kind: &str, attrs: Map<String, Value>) -> EditResult<()> {
        self.transaction(|model| model.insert_block_atom_inner(kind, attrs))
    }

    pub fn insert_block_atom_at_boundary(
        &mut self,
        boundary: usize,
        kind: &str,
        attrs: Map<String, Value>,
    ) -> EditResult<usize> {
        let mut next_boundary = boundary;
        self.transaction(|model| {
            next_boundary = model.insert_block_atom_at_boundary_inner(boundary, kind, attrs)?;
            Ok(())
        })?;
        Ok(next_boundary)
    }

    fn validate_block_atom(kind: &str, attrs: &Map<String, Value>) -> EditResult<()> {
        if !matches!(kind, "horizontalRule" | "image" | "fileAttachment") {
            return Err("Unsupported block atom".into());
        }
        if attrs.contains_key("path") || attrs.contains_key("src") {
            return Err(
                "Use a catalogued attachment ID; local paths must not enter stored documents"
                    .into(),
            );
        }
        if kind != "horizontalRule"
            && attrs
                .get("attachmentId")
                .and_then(Value::as_str)
                .is_none_or(|id| id.is_empty())
        {
            return Err("Attachment must have a catalogued attachment ID".into());
        }
        Ok(())
    }

    fn insert_block_atom_at_boundary_inner(
        &mut self,
        boundary: usize,
        kind: &str,
        attrs: Map<String, Value>,
    ) -> EditResult<usize> {
        self.ensure_editable()?;
        Self::validate_block_atom(kind, &attrs)?;
        let Some((path, index)) = block_boundary_path(&self.document, boundary) else {
            return Err("Drop target is no longer a valid block boundary".into());
        };
        let parent = self
            .document
            .node(&path)
            .ok_or("Missing attachment parent")?;
        let parent_content_start = self
            .document
            .position_at_path(&path)
            .ok_or("Missing attachment parent")?
            + usize::from(parent.kind() != "doc");
        let atom = Node::fresh(kind, Sequence::default());
        let mut fields = (*atom.fields).clone();
        fields.insert("attrs".into(), attrs.into());
        let atom = atom.with_fields(fields);
        let atom_units = atom.units();
        let inserted_at = parent_content_start + parent.children.prefix(index);
        let before = self.checkpoint();
        let next_is_textblock = parent
            .children
            .get(index)
            .is_some_and(|node| node.is_textblock());
        let inserted = if next_is_textblock {
            Sequence::one(atom)
        } else {
            Sequence::from_items([atom, Node::fresh("paragraph", Sequence::default())])
        };
        self.document.replace_node(
            &path,
            parent.with_children(parent.children.splice(index..index, &inserted)),
        );
        let after_atom = inserted_at + atom_units;
        let caret = self
            .document
            .resolve(after_atom + 1)
            .map(|res| res.start)
            .unwrap_or_else(|_| self.document.normalize_caret(after_atom, true));
        self.selection = Selection::caret(caret);
        self.stored_marks = None;
        self.last_input_rule = None;
        self.record(before, 8192);
        Ok(after_atom)
    }

    fn insert_block_atom_inner(&mut self, kind: &str, attrs: Map<String, Value>) -> EditResult<()> {
        self.ensure_editable()?;
        Self::validate_block_atom(kind, &attrs)?;
        if !self.selection.is_empty() {
            self.replace(self.selection.range(), "")?;
        }
        let resolved = self.document.resolve(self.selection.head)?;
        let node = Node::fresh(kind, Sequence::default());
        let mut fields = (*node.fields).clone();
        fields.insert("attrs".into(), attrs.into());
        let (left, right) = split_inline(&resolved.node.children, resolved.offset)?;
        let path = &resolved.path[..resolved.path.len() - 1];
        let index = *resolved.path.last().expect("textblock");
        let parent = self.document.node(path).expect("parent");
        if !matches!(
            parent.kind(),
            "doc" | "blockquote" | "listItem" | "taskItem" | "tableCell" | "tableHeader"
        ) {
            return Err(
                "Future container cannot accept block attachments; original retained".into(),
            );
        }
        let before = self.checkpoint();
        let leads_container = index == 0
            && matches!(
                parent.kind(),
                "listItem" | "taskItem" | "tableCell" | "tableHeader"
            );
        let inserted = if left.len() == 0 && resolved.node.kind() == "paragraph" && !leads_container
        {
            Sequence::from_items([node.with_fields(fields), resolved.node.with_children(right)])
        } else {
            Sequence::from_items([
                resolved.node.with_children(left),
                node.with_fields(fields),
                Node::fresh("paragraph", right),
            ])
        };
        self.document.replace_node(
            path,
            parent.with_children(parent.children.splice(index..index + 1, &inserted)),
        );
        self.selection =
            Selection::caret(resolved.start - 1 + inserted.prefix(inserted.len() - 1) + 1);
        self.record(before, 8192);
        Ok(())
    }

    pub fn set_block(&mut self, kind: &str, level: Option<u8>) -> EditResult<()> {
        self.transaction(|model| model.set_block_inner(kind, level))
    }

    pub fn set_text(&mut self) -> EditResult<()> {
        let quoted = match self.rows_to_set("paragraph")?.as_slice() {
            [row] => {
                row.node.kind() != "paragraph"
                    && self
                        .document
                        .node(&row.path[..row.path.len() - 1])
                        .is_some_and(|parent| parent.kind() == "blockquote")
            }
            _ => false,
        };
        self.transaction(|model| {
            model.set_block("paragraph", None)?;
            if quoted {
                model.set_block("paragraph", None)?;
            }
            Ok(())
        })
    }

    fn rows_to_set(&self, kind: &str) -> EditResult<Vec<Resolved>> {
        let range = self.selection.range();
        if kind == "codeBlock" || !self.spans_blocks(range.clone()) {
            let head = self.normalize_endpoint(self.selection.head, false);
            return Ok(vec![self.document.resolve(head)?]);
        }
        let mut rows = super::transform::selected_blocks(&self.document, range.clone())?;
        rows.retain(|row| {
            let end = row.start + row.node.children.units();
            range.end > row.start && range.start < end
        });
        Ok(rows)
    }

    fn set_block_inner(&mut self, kind: &str, level: Option<u8>) -> EditResult<()> {
        self.ensure_editable()?;
        let mut rows = self.rows_to_set(kind)?;
        if rows.is_empty() {
            return Ok(());
        }
        if kind == "heading" {
            rows.retain(|row| !self.leads_list_item(&row.path));
            if rows.is_empty() {
                return Err("Lists require a paragraph".into());
            }
        }
        self.transaction(|model| {
            if kind == "paragraph"
                && !model.composing()
                && let [row] = rows.as_slice()
                && model.lift_row(row)
            {
                return Ok(());
            }
            rows.iter()
                .try_for_each(|row| model.set_block_at(row, kind, level))
        })
    }

    fn lift_row(&mut self, row: &Resolved) -> bool {
        let Some((&index, parent_path)) = row.path.split_last() else {
            return false;
        };
        let parent = self.document.node(parent_path).expect("parent");
        let (wrapper_path, index) = match parent.kind() {
            "blockquote" => (parent_path, index),
            "listItem" if parent.children.len() == 1 => {
                let (&item, list_path) = parent_path.split_last().expect("item");
                (list_path, item)
            }
            _ => return false,
        };
        let (&wrapper_index, container_path) = wrapper_path.split_last().expect("wrapper");
        let wrapper = self.document.node(wrapper_path).expect("wrapper");
        let container = self.document.node(container_path).expect("container");
        if row.node.kind() != "paragraph"
            || (parent.kind() == "listItem" && matches!(container.kind(), "listItem" | "taskItem"))
        {
            return false;
        }
        let mut lifted = Sequence::default();
        if index > 0 {
            lifted = Sequence::one(wrapper.with_children(wrapper.children.split(index).0));
        }
        let start = self
            .document
            .position_at_path(wrapper_path)
            .expect("wrapper position")
            + lifted.units()
            + 1;
        lifted = lifted.concat(&Sequence::one(row.node.clone()));
        if index + 1 < wrapper.children.len() {
            lifted = lifted.concat(&Sequence::one(rows_after(&wrapper, index)));
        }
        let before = self.checkpoint();
        let units = self.document.units();
        self.document.replace_node(
            container_path,
            container.with_children(
                container
                    .children
                    .splice(wrapper_index..wrapper_index + 1, &lifted),
            ),
        );
        let row_end = row.start + row.node.children.units();
        let remap = |position: usize| {
            if position < row.start {
                position
            } else if position <= row_end {
                position - row.start + start
            } else {
                position + self.document.units() - units
            }
        };
        self.selection = Selection {
            anchor: remap(before.selection.anchor),
            head: remap(before.selection.head),
        };
        self.record(before, 8192);
        true
    }

    fn leads_list_item(&self, path: &[usize]) -> bool {
        path.split_last().is_some_and(|(&index, parent)| {
            index == 0
                && self
                    .document
                    .node(parent)
                    .is_some_and(|node| matches!(node.kind(), "listItem" | "taskItem"))
        })
    }

    fn set_block_at(
        &mut self,
        resolved: &Resolved,
        kind: &str,
        level: Option<u8>,
    ) -> EditResult<()> {
        let mut fields = (*resolved.node.fields).clone();
        fields.insert("type".into(), json!(kind));
        if let Some(level) = level {
            let mut attrs = resolved.node.attrs().cloned().unwrap_or_default();
            attrs.insert("level".into(), json!(level.clamp(1, 6)));
            fields.insert("attrs".into(), attrs.into());
        } else if kind != "heading"
            && let Some(mut attrs) = resolved.node.attrs().cloned()
        {
            attrs.remove("level");
            if attrs.is_empty() {
                fields.remove("attrs");
            } else {
                fields.insert("attrs".into(), attrs.into());
            }
        }
        let children = if kind == "codeBlock" {
            code_content(&resolved.node.children)?
        } else {
            resolved.node.children.clone()
        };
        let before = self.checkpoint();
        self.document.replace_node(
            &resolved.path,
            resolved.node.with_fields(fields).with_children(children),
        );
        self.record(before, 4096);
        Ok(())
    }

    pub fn active_link_href(&self) -> Option<String> {
        let range = self.selection.range();
        let start = self.normalize_endpoint(range.start, false);
        let end = self.normalize_endpoint(range.end, true);
        let from = self.document.resolve(start).ok()?;
        let slice = if range.is_empty() {
            let offset = from.offset.saturating_sub(1);
            from.node
                .children
                .locate(offset)
                .or_else(|| from.node.children.locate(from.offset))
                .map(|(_, _, node)| Sequence::one(node.clone()))?
        } else if let Ok(to) = self.document.resolve(end)
            && from.path == to.path
        {
            let (through, _) = split_inline(&from.node.children, to.offset).ok()?;
            split_inline(&through, from.offset).ok()?.1
        } else {
            return None;
        };
        let mut href = None;
        slice.visit(&mut |node| {
            if href.is_none() {
                for mark in node.marks() {
                    if mark["type"] == "link"
                        && let Some(url) = mark["attrs"]["href"].as_str()
                        && !url.is_empty()
                    {
                        href = Some(url.to_owned());
                        break;
                    }
                }
            }
        });
        href
    }

    pub fn is_in_table(&self) -> bool {
        let head = self.normalize_endpoint(self.selection.head, false);
        self.document.resolve(head).is_ok_and(|resolved| {
            (1..resolved.path.len()).any(|depth| {
                self.document
                    .node(&resolved.path[..depth])
                    .is_some_and(|node| node.kind() == "table")
            })
        })
    }

    pub fn is_in_list(&self) -> bool {
        let head = self.normalize_endpoint(self.selection.head, false);
        self.document.resolve(head).is_ok_and(|resolved| {
            (1..resolved.path.len()).any(|depth| {
                self.document
                    .node(&resolved.path[..depth])
                    .is_some_and(|node| matches!(node.kind(), "listItem" | "taskItem"))
            })
        })
    }

    pub fn is_in_first_block(&self) -> bool {
        let head = self.normalize_endpoint(self.selection.head, false);
        let Ok(current) = self.document.resolve(head) else {
            return false;
        };
        let Ok(first) = self.document.resolve(self.document.first_caret()) else {
            return false;
        };
        current.path == first.path
    }

    pub fn move_block(
        &mut self,
        from_start: usize,
        id: u64,
        target_position: usize,
    ) -> EditResult<()> {
        self.ensure_editable()?;
        let Some(from_path) = self.atom_path(from_start, id) else {
            return Err("Block no longer exists".into());
        };
        let node = self
            .document
            .node(&from_path)
            .ok_or("Block no longer exists")?;
        let text = matches!(node.kind(), "paragraph" | "heading");
        if !text && !matches!(node.kind(), "image" | "fileAttachment" | "horizontalRule") {
            return Err("Only text, image, attachment, or divider blocks can be reordered".into());
        }
        if from_path.len() != 1 {
            return Ok(());
        }
        let from_index = from_path[0];
        let root = &self.document.root;
        let target_index = self.document.top_level_drop_index(target_position);
        if target_index == from_index || target_index == from_index + 1 {
            return Ok(());
        }
        let before = self.checkpoint();
        let endpoint = |position| {
            let resolved = self.document.resolve(position).ok()?;
            Some((resolved.node.id, resolved.offset))
        };
        let endpoints = (
            endpoint(self.selection.anchor),
            endpoint(self.selection.head),
        );
        let without = root
            .children
            .splice(from_index..from_index + 1, &Sequence::default());
        let insert_at = if target_index > from_index {
            target_index - 1
        } else {
            target_index
        }
        .min(without.len());
        let updated = without.splice(insert_at..insert_at, &Sequence::one(node.clone()));
        self.document.root = root.with_children(updated);
        self.document.ensure_image_trailing_paragraphs();
        self.last_mapping = None;
        if text && let (Some(anchor), Some(head)) = endpoints {
            let position = |(id, offset)| Some(self.document.position_at_id(id)? + 1 + offset);
            if let (Some(anchor), Some(head)) = (position(anchor), position(head)) {
                self.selection = Selection { anchor, head };
                self.record(before, 8192);
                return Ok(());
            }
        }
        let moved_index = (insert_at..self.document.root.children.len())
            .find(|&idx| {
                self.document
                    .root
                    .children
                    .get(idx)
                    .is_some_and(|child| child.id == id)
            })
            .unwrap_or(insert_at);
        let moved_pos = self.document.root.children.prefix(moved_index);
        let after_pos = moved_pos + node.units();
        let next_caret = self
            .document
            .resolve(after_pos + 1)
            .map(|res| res.start)
            .unwrap_or_else(|_| self.document.normalize_caret(after_pos, true));
        self.selection = Selection::caret(next_caret);
        self.record(before, 8192);
        Ok(())
    }

    pub fn move_text_block(&mut self, up: bool, first: usize) -> EditResult<()> {
        let (Ok(anchor), Ok(head)) = (
            self.document.resolve(self.selection.anchor),
            self.document.resolve(self.selection.head),
        ) else {
            return Ok(());
        };
        let blocks = &self.document.root.children;
        let &[index] = head.path.as_slice() else {
            return Ok(());
        };
        let target = if up {
            index.saturating_sub(1)
        } else {
            index + 2
        };
        if anchor.path != head.path
            || !matches!(head.node.kind(), "paragraph" | "heading")
            || index < first
            || !(first..=blocks.len()).contains(&target)
        {
            return Ok(());
        }
        self.move_block(blocks.prefix(index), head.node.id, blocks.prefix(target))
    }

    pub fn replace_all_plain_text(&mut self, text: &str) -> EditResult<()> {
        self.ensure_editable()?;
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        let content: Vec<Value> = normalized
            .split('\n')
            .map(|line| {
                json!({
                    "type": "paragraph",
                    "content": if line.is_empty() {
                        Vec::<Value>::new()
                    } else {
                        vec![json!({"type": "text", "text": line})]
                    }
                })
            })
            .collect();
        let fragment = Document::parse(
            json!({"type": "doc", "content": content})
                .to_string()
                .into(),
        )?;
        self.replace_all(fragment)
    }

    pub fn insert_text_at_start(&mut self, text: &str) -> EditResult<()> {
        self.ensure_editable()?;
        if text.len() > MAX_INSERT_BYTES {
            return Err("Paste exceeds the 1 MiB transaction limit".into());
        }
        let start = self.document.first_caret();
        if self.document.resolve(start).is_ok() {
            self.edit_at(Selection::caret(start), |model| {
                model.replace(start..start, text)
            })?;
            self.select(Selection::caret(start));
            return Ok(());
        }
        let fields = Arc::new(Map::from_iter([("type".into(), json!("text"))]));
        let paragraph = Node::fresh(
            "paragraph",
            if text.is_empty() {
                Sequence::default()
            } else {
                Sequence::one(Node::text_node(text, fields))
            },
        );
        let before = self.checkpoint();
        let children = Sequence::one(paragraph).concat(&self.document.root.children);
        self.document.root = self.document.root.with_children(children);
        self.selection = Selection::caret(1);
        self.stored_marks = None;
        self.last_input_rule = None;
        self.record(before, text.len() + 4096);
        Ok(())
    }

    pub fn remove_added_title(&mut self, title: &str) -> Option<usize> {
        if !self.document.has_added_title_above(title) {
            return None;
        }
        let added = self.document.added_title.take()?;
        self.document.first_line_unsaved = false;
        self.erased_composition = None;
        let units = added.units();
        let shift = |position: usize, first: usize| {
            if position > units {
                position - units
            } else {
                first
            }
        };
        let mut document = self.document.clone();
        let mut strip = |checkpoint: &mut Checkpoint| {
            let children = &checkpoint.root.children;
            if children
                .get(0)
                .is_some_and(|block| Arc::ptr_eq(block, &added))
            {
                let children = if children.len() == 1 {
                    Sequence::one(Node::fresh("paragraph", Sequence::default()))
                } else {
                    children.split(1).1
                };
                checkpoint.root = checkpoint.root.with_children(children);
                document.root = checkpoint.root.clone();
                let first = document.first_caret();
                checkpoint.selection = Selection {
                    anchor: shift(checkpoint.selection.anchor, first),
                    head: shift(checkpoint.selection.head, first),
                };
            }
        };
        let mut current = self.checkpoint();
        strip(&mut current);
        let replaced = super::title::line_text(&added);
        for entry in self.undo.iter_mut().chain(&mut self.redo) {
            for checkpoint in [&mut entry.before, &mut entry.after] {
                strip(checkpoint);
                checkpoint.replaced_title |= checkpoint
                    .root
                    .children
                    .get(0)
                    .is_some_and(|first| super::title::line_text(first) == replaced);
            }
        }
        if let Some(composition) = &mut self.composition {
            strip(&mut composition.before);
        }
        self.document.root = current.root;
        self.selection = current.selection;
        let first = self.document.first_caret();
        if let Some(composition) = &mut self.composition {
            composition.range =
                shift(composition.range.start, first)..shift(composition.range.end, first);
        }
        self.last_input_rule = None;
        self.last_mapping = Some(Mapping {
            old: 0..units,
            inserted: 0,
        });
        Some(units)
    }

    pub fn has_saved_title_below(&self, first: &str, title: &str) -> bool {
        let root = self
            .composition
            .as_ref()
            .map_or(&self.document.root, |composition| &composition.before.root);
        !self.document.first_line_unsaved
            && !first.is_empty()
            && first != title
            && root.children.get(1).is_some_and(|second| {
                second.kind() == "heading"
                    && second.attr("level").and_then(Value::as_u64) == Some(1)
                    && super::title::line_text(second) == title
            })
            && root
                .children
                .get(0)
                .is_some_and(|line| super::title::line_text(line) == first)
    }

    pub fn replaced_title(&self) -> Option<&NodeRef> {
        self.replaced_title
            .as_ref()
            .zip(self.document.root.children.get(0))
            .filter(|(title, first)| Arc::ptr_eq(title, first))
            .map(|(title, _)| title)
    }

    pub fn forget_replaced_titles(&mut self) {
        self.replaced_title = None;
        for entry in self.undo.iter_mut().chain(&mut self.redo) {
            entry.before.replaced_title = false;
            entry.after.replaced_title = false;
        }
        let erased = self.erased_composition.as_mut();
        for composition in self
            .composition
            .iter_mut()
            .chain(erased.map(|erased| &mut erased.composition))
        {
            composition.before.replaced_title = false;
        }
    }

    pub fn atom_path(&self, position: usize, id: u64) -> Option<Vec<usize>> {
        let mut node = self.document.root.clone();
        let mut offset = position;
        let mut path = Vec::new();
        loop {
            let (index, inner, child) = node.children.locate(offset)?;
            path.push(index);
            if inner == 0 && child.id == id {
                return Some(path);
            }
            offset = inner.checked_sub(1)?;
            node = child.clone();
        }
    }

    pub fn remove_block_atom(&mut self, position: usize, id: u64) -> EditResult<()> {
        self.ensure_editable()?;
        let mut node = self.document.root.clone();
        let mut offset = position;
        let mut path = Vec::new();
        loop {
            if !node.known() {
                return Err("Future attachment container retained unchanged".into());
            }
            let (index, inner, child) = node
                .children
                .locate(offset)
                .ok_or("Attachment no longer exists")?;
            path.push(index);
            if inner == 0 && child.id == id {
                node = child.clone();
                break;
            }
            offset = inner
                .checked_sub(1)
                .ok_or("Attachment moved; retry removal")?;
            node = child.clone();
        }
        if !matches!(node.kind(), "image" | "fileAttachment" | "horizontalRule") {
            return Err("Only attachment or divider nodes can be removed here".into());
        }
        let next = super::transform::adjacent_block(&self.document, &path, true)
            .map(|next| next - node.units())
            .or_else(|| super::transform::adjacent_block(&self.document, &path, false));
        let index = path.pop().expect("atom path");
        let parent = self
            .document
            .node(&path)
            .ok_or("Missing attachment parent")?;
        let empty = parent.children.len() == 1 || next.is_none();
        let replacement = if empty {
            Sequence::one(Node::fresh("paragraph", Sequence::default()))
        } else {
            Sequence::default()
        };
        let target = if empty {
            position + 1
        } else {
            next.ok_or("No editable block remains")?
        };
        let inserted = replacement.units();
        let before = self.checkpoint();
        self.document.replace_node(
            &path,
            parent.with_children(parent.children.splice(index..index + 1, &replacement)),
        );
        self.selection = Selection::caret(target);
        self.last_mapping = Some(Mapping {
            old: position..position + node.units(),
            inserted,
        });
        self.record(before, 8192);
        Ok(())
    }

    pub fn split_block(&mut self) -> EditResult<()> {
        self.transaction(Self::split_block_inner)
    }

    fn split_block_inner(&mut self) -> EditResult<()> {
        self.ensure_editable()?;
        if !self.selection.is_empty() {
            self.replace(self.selection.range(), "")?;
        }
        let resolved = self.document.resolve(self.selection.head)?;
        if resolved.node.kind() == "codeBlock" {
            if resolved.offset == resolved.node.children.units() && resolved.offset > 0 {
                let tail = split_inline(&resolved.node.children, resolved.offset - 1)?.1;
                if inline_text(&tail) == "\n" {
                    let path = &resolved.path[..resolved.path.len() - 1];
                    let index = *resolved.path.last().expect("textblock");
                    let parent = self.document.node(path).expect("parent");
                    let before = self.checkpoint();
                    let trimmed = split_inline(&resolved.node.children, resolved.offset - 1)?.0;
                    let replacement = if trimmed.len() == 0 {
                        Sequence::one(Node::fresh("paragraph", Sequence::default()))
                    } else {
                        Sequence::from_items([
                            resolved.node.with_children(trimmed),
                            Node::fresh("paragraph", Sequence::default()),
                        ])
                    };
                    let position =
                        resolved.start - 1 + replacement.prefix(replacement.len() - 1) + 1;
                    self.document.replace_node(
                        path,
                        parent
                            .with_children(parent.children.splice(index..index + 1, &replacement)),
                    );
                    self.selection = Selection::caret(position);
                    self.record(before, 8192);
                    return Ok(());
                }
            }
            return self.replace(self.selection.range(), "\n");
        }
        let (left, right) = split_inline(&resolved.node.children, resolved.offset)?;
        let path = &resolved.path[..resolved.path.len() - 1];
        let index = *resolved.path.last().expect("textblock");
        let parent = self.document.node(path).expect("parent");
        if matches!(parent.kind(), "listItem" | "taskItem")
            && index == 0
            && resolved.offset == 0
            && resolved.node.kind() == "paragraph"
            && resolved.node.children.len() > 0
            && path.len() >= 2
        {
            let list_path = &path[..path.len() - 1];
            let item_index = *path.last().expect("item index");
            let list_parent_path = &list_path[..list_path.len() - 1];
            let list_parent = self.document.node(list_parent_path);
            if item_index == 0
                && let Some(list_parent) = list_parent
                && !matches!(list_parent.kind(), "listItem" | "taskItem")
            {
                let list_index = *list_path.last().expect("list index");
                let insert_pos = self
                    .document
                    .position_at_path(list_path)
                    .expect("list path");
                let before = self.checkpoint();
                let para = Node::fresh("paragraph", Sequence::default());
                self.document.replace_node(
                    list_parent_path,
                    list_parent.with_children(
                        list_parent
                            .children
                            .splice(list_index..list_index, &Sequence::one(para)),
                    ),
                );
                self.selection = Selection::caret(insert_pos + 1);
                self.clear_enter_marks();
                self.record(before, 8192);
                return Ok(());
            }
        }
        if matches!(parent.kind(), "listItem" | "taskItem") && index == 0 {
            let list_path = &path[..path.len() - 1];
            let item_index = *path.last().expect("list item");
            let list = self.document.node(list_path).expect("list");
            if resolved.node.children.len() == 0 {
                return self.indent_list(true);
            }
            let before = self.checkpoint();
            let left_item = parent.with_children(Sequence::one(resolved.node.with_children(left)));
            let content =
                Sequence::one(Node::fresh("paragraph", right)).concat(&parent.children.split(1).1);
            let right_item = if parent.kind() == "taskItem" {
                fresh_task(content)
            } else {
                Node::fresh("listItem", content)
            };
            self.document.replace_node(
                list_path,
                list.with_children(list.children.splice(
                    item_index..item_index + 1,
                    &Sequence::from_items([left_item, right_item]),
                )),
            );
            self.selection = Selection::caret(self.selection.head + 4);
            self.clear_enter_marks();
            self.record(before, 8192);
            return Ok(());
        }
        if parent.kind() == "blockquote" && resolved.node.children.len() == 0 {
            return self.lift_blockquote();
        }
        let before = self.checkpoint();
        let right = Node::fresh("paragraph", right);
        self.document.replace_node(
            path,
            parent.with_children(parent.children.splice(
                index..index + 1,
                &Sequence::from_items([resolved.node.with_children(left), right]),
            )),
        );
        self.selection = Selection::caret(self.selection.head + 2);
        self.clear_enter_marks();
        self.last_mapping = Some(Mapping {
            old: before.selection.range(),
            inserted: 2,
        });
        self.record(before, 8192);
        Ok(())
    }

    fn clear_enter_marks(&mut self) {
        if let Ok(resolved) = self.document.resolve(self.selection.head)
            && resolved.node.kind() == "paragraph"
            && resolved.node.children.len() == 0
            && resolved.offset == 0
            && let Some(marks) = &mut self.stored_marks
        {
            marks.retain(|mark| !matches!(mark["type"].as_str(), Some("bold" | "italic")));
        }
    }

    pub fn lift_blockquote(&mut self) -> EditResult<()> {
        self.ensure_editable()?;
        let head = self.normalize_endpoint(self.selection.head, false);
        let resolved = self.document.resolve(head)?;
        let Some(quote_depth) = (1..resolved.path.len()).rev().find(|&d| {
            self.document
                .node(&resolved.path[..d])
                .is_some_and(|n| n.kind() == "blockquote")
        }) else {
            return Err("Selection is not in a blockquote".into());
        };
        let quote_path = &resolved.path[..quote_depth];
        let container_path = &quote_path[..quote_path.len() - 1];
        let quote_index = *quote_path.last().expect("quote");
        let child_index = resolved.path[quote_depth];
        let quote = self.document.node(quote_path).expect("blockquote");
        let container = self.document.node(container_path).expect("container");
        let (leading, rest) = quote.children.split(child_index);
        let (lifted, trailing) = rest.split(1);
        let mut replacement = Sequence::default();
        if leading.len() > 0 {
            replacement = replacement.concat(&Sequence::one(quote.with_children(leading)));
        }
        let quote_pos = self
            .document
            .position_at_path(quote_path)
            .expect("quote pos");
        let caret_in_lifted = resolved.start - (quote_pos + 1 + quote.children.prefix(child_index));
        let new_caret = quote_pos + replacement.units() + caret_in_lifted + resolved.offset;
        replacement = replacement.concat(&lifted);
        if trailing.len() > 0 {
            replacement = replacement.concat(&Sequence::one(quote.with_children(trailing)));
        }
        let before = self.checkpoint();
        self.document.replace_node(
            container_path,
            container.with_children(
                container
                    .children
                    .splice(quote_index..quote_index + 1, &replacement),
            ),
        );
        self.selection = Selection::caret(new_caret);
        self.record(before, 8192);
        Ok(())
    }

    pub fn toggle_blockquote(&mut self) -> EditResult<()> {
        if self.lift_blockquote().is_ok() {
            Ok(())
        } else {
            self.wrap_block("blockquote")
        }
    }

    pub fn toggle_list(&mut self, kind: &str) -> EditResult<()> {
        self.ensure_editable()?;
        let head = self.normalize_endpoint(self.selection.head, false);
        let resolved = self.document.resolve(head)?;
        if resolved.path.len() >= 3 {
            let item_path = &resolved.path[..resolved.path.len() - 1];
            let list_path = &item_path[..item_path.len() - 1];
            if let (Some(item), Some(list)) =
                (self.document.node(item_path), self.document.node(list_path))
                && matches!(item.kind(), "listItem" | "taskItem")
            {
                if list.kind() == kind {
                    return self.indent_list(true);
                }
                if item.kind() == "listItem"
                    && matches!(list.kind(), "bulletList" | "orderedList")
                    && matches!(kind, "bulletList" | "orderedList")
                {
                    let before = self.checkpoint();
                    self.document.replace_node(list_path, list_as(&list, kind));
                    self.record(before, 4096);
                    return Ok(());
                }
            }
        }
        self.wrap_row_in_list(&resolved, kind)
    }

    pub fn set_list(&mut self, kind: &str) -> EditResult<()> {
        self.ensure_editable()?;
        let head = self.normalize_endpoint(self.selection.head, false);
        let resolved = self.document.resolve(head)?;
        if self.leads_list_item(&resolved.path) {
            let item_path = &resolved.path[..resolved.path.len() - 1];
            let list = self
                .document
                .node(&item_path[..item_path.len() - 1])
                .expect("list");
            if list.kind() == kind || list.kind() != "taskList" {
                return self.transaction(|model| {
                    if resolved.node.kind() != "paragraph" {
                        model.set_block_at(&resolved, "paragraph", None)?;
                    }
                    if list.kind() != kind {
                        let item = model.document.node(item_path).expect("item");
                        let item = if kind == "taskList" {
                            fresh_task(item.children.clone())
                        } else {
                            item
                        };
                        let empty_list = list_as(&list, kind).with_children(Sequence::default());
                        model.move_item_to_list(item_path, item, empty_list, resolved.offset);
                    }
                    Ok(())
                });
            }
        }
        self.wrap_row_in_list(&resolved, kind)
    }

    fn wrap_row_in_list(&mut self, row: &Resolved, kind: &str) -> EditResult<()> {
        self.transaction(|model| {
            if row.node.kind() != "paragraph" {
                model.set_block_at(row, "paragraph", None)?;
            }
            model.wrap_block(kind)
        })
    }

    pub fn move_list_item(&mut self, up: bool) -> EditResult<bool> {
        self.ensure_editable()?;
        let head = self.normalize_endpoint(self.selection.head, false);
        let resolved = self.document.resolve(head)?;
        let Some(item_depth) = (1..resolved.path.len()).rev().find(|&d| {
            self.document
                .node(&resolved.path[..d])
                .is_some_and(|n| matches!(n.kind(), "listItem" | "taskItem"))
        }) else {
            return Ok(false);
        };
        if item_depth < 2 {
            return Ok(false);
        }
        let item_path = &resolved.path[..item_depth];
        let list_path = &item_path[..item_path.len() - 1];
        let item_index = *item_path.last().expect("item index");
        let list = self.document.node(list_path).expect("list");
        let current_item = list.children.get(item_index).expect("item").clone();
        let current_start = self
            .document
            .position_at_path(item_path)
            .expect("item start");
        let head_offset = head.saturating_sub(current_start);

        let at_boundary = if up {
            item_index == 0
        } else {
            item_index + 1 >= list.children.len()
        };
        if !at_boundary {
            let sibling_index = if up { item_index - 1 } else { item_index + 1 };
            let sibling = list.children.get(sibling_index).expect("sibling").clone();
            let sibling_units = sibling.units();
            let current_units = current_item.units();
            let sibling_start = if up {
                current_start - sibling_units
            } else {
                current_start + current_units
            };
            let remap = |position: usize| {
                if (current_start..current_start + current_units).contains(&position) {
                    if up {
                        position - sibling_units
                    } else {
                        position + sibling_units
                    }
                } else if (sibling_start..sibling_start + sibling_units).contains(&position) {
                    if up {
                        position + current_units
                    } else {
                        position - current_units
                    }
                } else {
                    position
                }
            };
            let new_anchor = remap(self.selection.anchor);
            let new_head = remap(self.selection.head);
            let before = self.checkpoint();
            let (replace_range, swapped) = if up {
                (
                    sibling_index..item_index + 1,
                    Sequence::from_items([current_item, sibling]),
                )
            } else {
                (
                    item_index..sibling_index + 1,
                    Sequence::from_items([sibling, current_item]),
                )
            };
            self.document.replace_node(
                list_path,
                list.with_children(list.children.splice(replace_range, &swapped)),
            );
            self.selection = Selection {
                anchor: new_anchor,
                head: new_head,
            };
            self.record(before, 8192);
            return Ok(true);
        }

        let Some(outer_depth) = (1..item_depth.saturating_sub(1)).rev().find(|&d| {
            self.document
                .node(&resolved.path[..d])
                .is_some_and(|n| matches!(n.kind(), "listItem" | "taskItem"))
        }) else {
            return Ok(false);
        };
        if outer_depth < 2 {
            return Ok(false);
        }
        let outer_item_path = &resolved.path[..outer_depth];
        let outer_list_path = &outer_item_path[..outer_item_path.len() - 1];
        let outer_list = self.document.node(outer_list_path).expect("outer list");
        let compatible = (current_item.kind() == "listItem"
            && matches!(outer_list.kind(), "bulletList" | "orderedList"))
            || (current_item.kind() == "taskItem" && outer_list.kind() == "taskList");
        if !compatible {
            return Ok(false);
        }
        let before = self.checkpoint();
        if list.children.len() == 1 {
            let list_parent_path = &list_path[..list_path.len() - 1];
            let list_idx = *list_path.last().expect("list idx");
            let list_parent = self.document.node(list_parent_path).expect("list parent");
            self.document.replace_node(
                list_parent_path,
                list_parent.with_children(
                    list_parent
                        .children
                        .splice(list_idx..list_idx + 1, &Sequence::default()),
                ),
            );
        } else {
            self.document.replace_node(
                list_path,
                list.with_children(
                    list.children
                        .splice(item_index..item_index + 1, &Sequence::default()),
                ),
            );
        }
        let outer_list = self.document.node(outer_list_path).expect("outer list");
        let outer_item_idx = *outer_item_path.last().expect("outer item idx");
        let insert_idx = if up {
            outer_item_idx
        } else {
            outer_item_idx + 1
        };
        let outer_list_pos = self
            .document
            .position_at_path(outer_list_path)
            .expect("outer list pos");
        let new_start = outer_list_pos + 1 + outer_list.children.prefix(insert_idx);
        self.document.replace_node(
            outer_list_path,
            outer_list.with_children(
                outer_list
                    .children
                    .splice(insert_idx..insert_idx, &Sequence::one(current_item)),
            ),
        );
        self.selection = Selection::caret(new_start + head_offset);
        self.record(before, 16384);
        Ok(true)
    }

    pub fn wrap_block(&mut self, kind: &str) -> EditResult<()> {
        self.transaction(|model| model.wrap_block_inner(kind))
    }

    fn wrap_block_inner(&mut self, kind: &str) -> EditResult<()> {
        self.ensure_editable()?;
        let head = self.normalize_endpoint(
            self.selection.head,
            self.selection.head >= self.document.units(),
        );
        let anchor = self.normalize_endpoint(
            self.selection.anchor,
            self.selection.anchor >= self.document.units(),
        );
        let resolved = self.document.resolve(head)?;
        let (replacement, depth) = match kind {
            "blockquote" => (Node::fresh(kind, Sequence::one(resolved.node.clone())), 1),
            "bulletList" | "orderedList" | "taskList" => {
                if resolved.node.kind() != "paragraph" {
                    return Err("Lists require a paragraph".into());
                }
                (
                    Node::fresh(
                        kind,
                        Sequence::one(if kind == "taskList" {
                            fresh_task(Sequence::one(resolved.node.clone()))
                        } else {
                            Node::fresh("listItem", Sequence::one(resolved.node.clone()))
                        }),
                    ),
                    2,
                )
            }
            _ => return Err("Unsupported wrapping command".into()),
        };
        let block_start = resolved.start - 1;
        let block_end = block_start + resolved.node.units();
        let remap = |pos: usize| {
            if pos <= block_start {
                pos
            } else if pos < block_end {
                pos + depth
            } else {
                pos + 2 * depth
            }
        };
        let before = self.checkpoint();
        self.document.replace_node(&resolved.path, replacement);
        self.selection = Selection {
            anchor: remap(anchor),
            head: remap(head),
        };
        self.record(before, 8192);
        Ok(())
    }

    pub fn indent_list(&mut self, outdent: bool) -> EditResult<()> {
        self.transaction(|model| model.indent_list_inner(outdent))
    }

    fn indent_list_inner(&mut self, outdent: bool) -> EditResult<()> {
        self.ensure_editable()?;
        let head = self.normalize_endpoint(
            self.selection.head,
            self.selection.head >= self.document.units(),
        );
        let resolved = self.document.resolve(head)?;
        if resolved.path.len() < 3 {
            return Err("Selection is not in a list".into());
        }
        let item_path = &resolved.path[..resolved.path.len() - 1];
        let list_path = &item_path[..item_path.len() - 1];
        let item = self.document.node(item_path).expect("item");
        let list = self.document.node(list_path).expect("list");
        if !matches!(item.kind(), "listItem" | "taskItem")
            || !matches!(list.kind(), "bulletList" | "orderedList" | "taskList")
        {
            return Err("Selection is not in a list item".into());
        }
        let item_index = *item_path.last().expect("item");
        let before = self.checkpoint();
        let paragraph_offset = item
            .children
            .prefix(*resolved.path.last().expect("paragraph"))
            + 2
            + resolved.offset;
        let caret;
        if !outdent {
            if item_index == 0 {
                return Err("The first list item has no preceding item to nest under".into());
            }
            let previous = list.children.get(item_index - 1).expect("previous");
            let nested_index = previous.children.len().saturating_sub(1);
            let existing = previous
                .children
                .get(nested_index)
                .filter(|node| node.kind() == list.kind());
            let previous_start = self.document.position_at_path(list_path).expect("list")
                + 1
                + list.children.prefix(item_index - 1);
            caret = previous_start
                + 1
                + if let Some(nested) = existing {
                    previous.children.prefix(nested_index) + 1 + nested.children.units()
                } else {
                    previous.children.units() + 1
                }
                + paragraph_offset;
            let nested = if let Some(nested) = existing {
                nested.with_children(nested.children.concat(&Sequence::one(item.clone())))
            } else {
                Node::fresh(list.kind(), Sequence::one(item.clone()))
            };
            let previous = previous.with_children(if existing.is_some() {
                previous
                    .children
                    .splice(nested_index..nested_index + 1, &Sequence::one(nested))
            } else {
                previous.children.concat(&Sequence::one(nested))
            });
            self.document.replace_node(
                list_path,
                list.with_children(
                    list.children
                        .splice(item_index - 1..item_index + 1, &Sequence::one(previous)),
                ),
            );
        } else {
            if list_path.len() < 3 {
                let container_path = &list_path[..list_path.len() - 1];
                let list_index = *list_path.last().expect("list");
                let container = self.document.node(container_path).expect("container");
                let (leading, rest) = list.children.split(item_index);
                let trailing = rest.split(1).1;
                let mut replacement = Sequence::default();
                if leading.len() > 0 {
                    replacement = replacement.concat(&Sequence::one(list.with_children(leading)));
                }
                let position = self.document.position_at_path(list_path).expect("list")
                    + replacement.units()
                    + paragraph_offset
                    - 1;
                replacement = replacement.concat(&item.children);
                if trailing.len() > 0 {
                    replacement = replacement.concat(&Sequence::one(list.with_children(trailing)));
                }
                self.document.replace_node(
                    container_path,
                    container.with_children(
                        container
                            .children
                            .splice(list_index..list_index + 1, &replacement),
                    ),
                );
                self.selection = Selection::caret(position);
                self.record(before, 16384);
                return Ok(());
            }
            let parent_item_path = &list_path[..list_path.len() - 1];
            let outer_path = &parent_item_path[..parent_item_path.len() - 1];
            let parent_item = self.document.node(parent_item_path).expect("parent item");
            let outer = self.document.node(outer_path).expect("outer list");
            let compatible = (item.kind() == "listItem"
                && matches!(outer.kind(), "bulletList" | "orderedList"))
                || (item.kind() == "taskItem" && outer.kind() == "taskList");
            if !matches!(parent_item.kind(), "listItem" | "taskItem") || !compatible {
                return Err("Cannot outdent across this container".into());
            }
            let nested_index = *list_path.last().expect("nested list");
            let parent_index = *parent_item_path.last().expect("parent item");
            let kept = list.children.split(item_index).0;
            let trailing = list.children.split(item_index + 1).1;
            let item = if trailing.len() > 0 {
                item.with_children(
                    item.children
                        .concat(&Sequence::one(list.with_children(trailing))),
                )
            } else {
                item
            };
            let nested = if kept.len() == 0 {
                Sequence::default()
            } else {
                Sequence::one(list.with_children(kept))
            };
            let parent_item = parent_item.with_children(
                parent_item
                    .children
                    .splice(nested_index..nested_index + 1, &nested),
            );
            let emptied = parent_item.children.len() == 0
                && parent_item.kind() == "listItem"
                && parent_item.fields.len() == 1;
            let kept_parent = if emptied {
                Sequence::default()
            } else {
                Sequence::one(parent_item)
            };
            caret = self
                .document
                .position_at_path(outer_path)
                .expect("outer list")
                + 1
                + outer.children.prefix(parent_index)
                + kept_parent.units()
                + paragraph_offset;
            self.document.replace_node(
                outer_path,
                outer.with_children(outer.children.splice(
                    parent_index..parent_index + 1,
                    &kept_parent.concat(&Sequence::one(item)),
                )),
            );
        }
        self.selection = Selection::caret(caret);
        self.record(before, 16384);
        Ok(())
    }

    pub fn update_node_attrs(
        &mut self,
        path: &[usize],
        attrs: Map<String, Value>,
    ) -> EditResult<()> {
        self.ensure_editable()?;
        let node = self.document.node(path).ok_or("Node no longer exists")?;
        if !matches!(node.kind(), "image" | "taskItem") {
            return Err("Unsupported metadata command".into());
        }
        if attrs
            .keys()
            .any(|key| !matches!(key.as_str(), "editorWidth" | "status" | "checked"))
        {
            return Err(
                "Identity and attachment paths cannot be changed through metadata commands".into(),
            );
        }
        let mut merged = node.attrs().cloned().unwrap_or_default();
        for (key, value) in attrs {
            if key == "editorWidth" {
                let width = value.as_f64().ok_or("Image width must be numeric")?;
                merged.insert(key, json!(width.clamp(15., 100.)));
            } else {
                merged.insert(key, value);
            }
        }
        let mut fields = (*node.fields).clone();
        fields.insert("attrs".into(), merged.into());
        let before = self.checkpoint();
        self.document.replace_node(path, node.with_fields(fields));
        self.record(before, 4096);
        Ok(())
    }

    pub fn move_grapheme(&mut self, forward: bool, extend: bool) -> EditResult<()> {
        let range = self.selection.range();
        if !extend && !range.is_empty() {
            let target = if forward {
                self.normalize_endpoint(range.end, true)
            } else {
                self.normalize_endpoint(range.start, false)
            };
            self.select(Selection::caret(target));
            return Ok(());
        }
        let head = self.normalize_endpoint(
            self.selection.head,
            self.selection.head >= self.document.units(),
        );
        let resolved = self.document.resolve(head)?;
        let start = resolved.offset.saturating_sub(128);
        let end = (resolved.offset + 128).min(resolved.node.children.units());
        let mut safe_start = start;
        let mut safe_end = end;
        let (left, _) = loop {
            if let Ok(parts) = split_inline(&resolved.node.children, safe_end) {
                break parts;
            }
            safe_end -= 1;
        };
        let (_, slice) = loop {
            if let Ok(parts) = split_inline(&left, safe_start) {
                break parts;
            }
            safe_start += 1;
        };
        let text = inline_text(&slice);
        let cursor = resolved.offset - safe_start;
        let mut position = if forward {
            resolved.node.children.units()
        } else {
            0
        };
        let mut units = 0;
        for grapheme in text.graphemes(true) {
            if forward && units > cursor {
                position = safe_start + units;
                break;
            }
            if !forward && units >= cursor {
                break;
            }
            if !forward {
                position = safe_start + units;
            }
            units += grapheme.encode_utf16().count();
        }
        if forward && position == resolved.node.children.units() && units > cursor {
            position = safe_start + units;
        }
        if (!forward && position == safe_start && safe_start > 0)
            || (forward && position >= safe_end && safe_end < resolved.node.children.units())
        {
            return Err("Grapheme exceeds the native navigation window; selection retained".into());
        }
        if (forward && resolved.offset == resolved.node.children.units())
            || (!forward && resolved.offset == 0)
        {
            if let Some(candidate) =
                super::transform::adjacent_block(&self.document, &resolved.path, forward)
            {
                position = candidate;
            } else {
                return Ok(());
            }
        } else {
            position += resolved.start;
        }
        let next = Selection {
            anchor: if extend {
                self.selection.anchor
            } else {
                position
            },
            head: position,
        };
        if next != self.selection {
            self.select(next);
        }
        Ok(())
    }

    pub fn word_range_at(&self, position: usize) -> EditResult<Range<usize>> {
        let position = self.normalize_endpoint(position, false);
        let resolved = self.document.resolve(position)?;
        let text = inline_text(&resolved.node.children);
        let word = text.unicode_word_indices().find_map(|(byte, word)| {
            let start = text[..byte].encode_utf16().count();
            let end = start + word.encode_utf16().count();
            (start..=end)
                .contains(&resolved.offset)
                .then_some(start..end)
        });
        Ok(match word {
            Some(word) => resolved.start + word.start..resolved.start + word.end,
            None => position..position,
        })
    }

    pub fn block_range_at(&self, position: usize) -> EditResult<Range<usize>> {
        let position = self.normalize_endpoint(position, false);
        let resolved = self.document.resolve(position)?;
        Ok(resolved.start..resolved.start + resolved.node.children.units())
    }

    pub fn select_word_at(&mut self, position: usize) -> EditResult<()> {
        let range = self.word_range_at(position)?;
        self.select(Selection {
            anchor: range.start,
            head: range.end,
        });
        Ok(())
    }

    pub fn select_block_at(&mut self, position: usize) -> EditResult<()> {
        let range = self.block_range_at(position)?;
        self.select(Selection {
            anchor: range.start,
            head: range.end,
        });
        Ok(())
    }

    pub fn move_word(&mut self, forward: bool, extend: bool) -> EditResult<()> {
        let head = self.normalize_endpoint(
            self.selection.head,
            self.selection.head >= self.document.units(),
        );
        let resolved = self.document.resolve(head)?;
        let mut start = resolved.offset.saturating_sub(4096);
        let mut end = (resolved.offset + 4096).min(resolved.node.children.units());
        let through = loop {
            match split_inline(&resolved.node.children, end) {
                Ok((through, _)) => break through,
                Err(_) => end -= 1,
            }
        };
        let slice = loop {
            match split_inline(&through, start) {
                Ok((_, slice)) => break slice,
                Err(_) => start += 1,
            }
        };
        let text = inline_text(&slice);
        let cursor = resolved.offset - start;
        let mut boundaries = vec![0];
        for (byte, word) in text.unicode_word_indices() {
            let position = text[..byte].encode_utf16().count();
            boundaries.push(if forward {
                position + word.encode_utf16().count()
            } else {
                position
            });
        }
        boundaries.push(text.encode_utf16().count());
        let target = if forward {
            boundaries.into_iter().find(|position| *position > cursor)
        } else {
            boundaries
                .into_iter()
                .rev()
                .find(|position| *position < cursor)
        };
        if let Some(target) = target {
            let position = resolved.start + start + target;
            let next = Selection {
                anchor: if extend {
                    self.selection.anchor
                } else {
                    position
                },
                head: position,
            };
            if next != self.selection {
                self.select(next);
            }
            Ok(())
        } else {
            self.move_grapheme(forward, extend)
        }
    }

    pub fn insert_table(&mut self) -> EditResult<()> {
        let cell = || {
            Node::fresh(
                "tableCell",
                Sequence::one(Node::fresh("paragraph", Sequence::default())),
            )
        };
        let row = || Node::fresh("tableRow", Sequence::from_items([cell(), cell(), cell()]));
        let table = Node::fresh("table", Sequence::from_items([row(), row(), row()]));
        let mut fragment = self.document.clone();
        fragment.root = Node::fresh("doc", Sequence::one(table));
        self.insert_slice(fragment, false)
    }

    pub fn move_vertical_blocks(
        &mut self,
        forward: bool,
        count: usize,
        extend: bool,
    ) -> EditResult<()> {
        let head = self.normalize_endpoint(
            self.selection.head,
            self.selection.head >= self.document.units(),
        );
        let anchor = if extend { self.selection.anchor } else { head };
        let mut resolved = self.document.resolve(head)?;
        let column = resolved.offset;
        for _ in 0..count.clamp(1, 200) {
            let Some(position) =
                super::transform::adjacent_block(&self.document, &resolved.path, forward)
            else {
                break;
            };
            resolved = self.document.resolve(position)?;
        }
        let mut offset = column.min(resolved.node.children.units());
        if split_inline(&resolved.node.children, offset).is_err() {
            offset = offset.saturating_sub(1);
        }
        let position = resolved.start + offset;
        let next = Selection {
            anchor: if extend { anchor } else { position },
            head: position,
        };
        if next != self.selection {
            self.select(next);
        }
        Ok(())
    }

    pub fn table_move(&mut self, forward: bool) -> EditResult<()> {
        self.transaction(|model| model.table_move_inner(forward))
    }

    fn table_move_inner(&mut self, forward: bool) -> EditResult<()> {
        let resolved = self.document.resolve(self.selection.head)?;
        let cell_depth = (0..resolved.path.len())
            .find(|index| {
                self.document
                    .node(&resolved.path[..=*index])
                    .is_some_and(|node| matches!(node.kind(), "tableCell" | "tableHeader"))
            })
            .ok_or("Selection is not in a table")?;
        let row_path = &resolved.path[..cell_depth];
        let table_path = &row_path[..row_path.len() - 1];
        let table = self.document.node(table_path).expect("table");
        let row_index = *row_path.last().expect("row");
        let cell_index = resolved.path[cell_depth];
        let row = self.document.node(row_path).expect("row");
        let next = if forward {
            if cell_index + 1 < row.children.len() {
                (row_index, cell_index + 1)
            } else if let Some(next) = (row_index + 1..table.children.len()).find(|index| {
                table
                    .children
                    .get(*index)
                    .is_some_and(|row| row.children.len() > 0)
            }) {
                (next, 0)
            } else {
                self.table_add_row_after(Some(table.children.len() - 1))?;
                (table.children.len(), 0)
            }
        } else if cell_index > 0 {
            (row_index, cell_index - 1)
        } else if let Some(previous) = (0..row_index).rev().find(|index| {
            table
                .children
                .get(*index)
                .is_some_and(|row| row.children.len() > 0)
        }) {
            (
                previous,
                table.children.get(previous).expect("row").children.len() - 1,
            )
        } else {
            return Ok(());
        };
        let mut path = table_path.to_vec();
        path.extend([next.0, next.1, 0]);
        let position = self
            .document
            .position_at_path(&path)
            .ok_or("Table cell has no paragraph")?
            + 1;
        self.select(Selection::caret(position));
        Ok(())
    }

    pub fn table_add_row(&mut self) -> EditResult<()> {
        self.table_add_row_after(None)
    }

    fn table_add_row_after(&mut self, after: Option<usize>) -> EditResult<()> {
        self.ensure_editable()?;
        let resolved = self.document.resolve(self.selection.head)?;
        let depth = (0..resolved.path.len())
            .find(|index| {
                self.document
                    .node(&resolved.path[..=*index])
                    .is_some_and(|node| node.kind() == "table")
            })
            .ok_or("Selection is not in a table")?;
        let path = &resolved.path[..=depth];
        let table = self.document.node(path).expect("table");
        let row_index = after.unwrap_or(resolved.path[depth + 1]);
        let mut occupied = Vec::new();
        let mut rows = table.children.clone();
        for index in 0..=row_index {
            let row = rows.get(index).ok_or("Missing table row")?;
            let mut children = row.children.clone();
            let mut column = 0;
            for cell_index in 0..row.children.len() {
                let cell = row.children.get(cell_index).expect("cell");
                while occupied.get(column).is_some_and(|end| *end > index) {
                    column += 1;
                }
                let colspan = cell
                    .attr("colspan")
                    .and_then(Value::as_u64)
                    .unwrap_or(1)
                    .clamp(1, 1000) as usize;
                let rowspan = cell
                    .attr("rowspan")
                    .and_then(Value::as_u64)
                    .unwrap_or(1)
                    .clamp(1, 1000) as usize;
                occupied.resize(occupied.len().max(column + colspan), 0);
                occupied[column..column + colspan].fill(index + rowspan);
                column += colspan;
                if index + rowspan > row_index + 1 {
                    let mut fields = (*cell.fields).clone();
                    let mut attrs = cell.attrs().cloned().unwrap_or_default();
                    attrs.insert("rowspan".into(), json!(rowspan + 1));
                    fields.insert("attrs".into(), attrs.into());
                    children = children.splice(
                        cell_index..cell_index + 1,
                        &Sequence::one(cell.with_fields(fields)),
                    );
                }
            }
            rows = rows.splice(
                index..index + 1,
                &Sequence::one(row.with_children(children)),
            );
        }
        let cells = occupied
            .iter()
            .filter(|end| **end <= row_index + 1)
            .map(|_| {
                Node::fresh(
                    "tableCell",
                    Sequence::one(Node::fresh("paragraph", Sequence::default())),
                )
            })
            .collect::<Vec<_>>();
        let before = self.checkpoint();
        self.document.replace_node(
            path,
            table.with_children(rows.splice(
                row_index + 1..row_index + 1,
                &Sequence::one(Node::fresh("tableRow", Sequence::from_items(cells))),
            )),
        );
        self.record(before, 8192);
        Ok(())
    }

    pub fn task_at_caret(&self) -> Option<usize> {
        let Selection { anchor, head } = if self.selection.is_empty() {
            Selection::caret(self.normalize_endpoint(self.selection.head, false))
        } else {
            self.selection
        };
        let resolved = self.document.resolve(head).ok()?;
        let (_, parent) = resolved.path.split_last()?;
        (resolved.node.kind() == "paragraph"
            && self.document.node(parent)?.kind() == "taskItem"
            && self.document.resolve(anchor).ok()?.path == resolved.path)
            .then_some(head)
    }

    pub fn toggle_task(&mut self, position: usize) -> EditResult<()> {
        let resolved = self.document.resolve(position)?;
        for depth in (1..resolved.path.len()).rev() {
            let path = &resolved.path[..depth];
            if let Some(node) = self.document.node(path)
                && node.kind() == "taskItem"
            {
                let checked = node.task_done();
                let attrs = Map::from_iter([
                    ("checked".into(), json!(!checked)),
                    (
                        "status".into(),
                        json!(if checked { "todo" } else { "done" }),
                    ),
                ]);
                return self.transaction(|model| model.update_node_attrs(path, attrs));
            }
        }
        Err("Selection is not in a task".into())
    }

    fn enclosing_table_cell<'a>(&self, path: &'a [usize]) -> Option<&'a [usize]> {
        path.iter().enumerate().find_map(|(index, _)| {
            self.document
                .node(&path[..=index])
                .filter(|node| matches!(node.kind(), "tableCell" | "tableHeader"))
                .map(|_| &path[..=index])
        })
    }

    fn remove_adjacent_block_atom(&mut self, forward: bool) -> EditResult<bool> {
        let head = self.normalize_endpoint(self.selection.head, forward);
        let resolved = self.document.resolve(head)?;
        let at_edge = if forward {
            resolved.offset == resolved.node.children.units()
        } else {
            resolved.offset == 0
        };
        if !at_edge {
            return Ok(false);
        }
        let mut depth = resolved.path.len();
        while depth > 0 {
            let parent_path = &resolved.path[..depth - 1];
            let index = resolved.path[depth - 1];
            let Some(parent) = self.document.node(parent_path) else {
                break;
            };
            let sibling_index = if forward {
                (index + 1 < parent.children.len()).then_some(index + 1)
            } else {
                index.checked_sub(1)
            };
            if let Some(sibling_index) = sibling_index {
                let Some(sibling) = parent.children.get(sibling_index) else {
                    break;
                };
                if !matches!(
                    sibling.kind(),
                    "image" | "fileAttachment" | "horizontalRule"
                ) {
                    break;
                }
                let mut sibling_path = parent_path.to_vec();
                sibling_path.push(sibling_index);
                let Some(position) = self.document.position_at_path(&sibling_path) else {
                    break;
                };
                let sibling_units = sibling.units();
                let sibling_id = sibling.id;
                self.transaction(|model| {
                    model.remove_block_atom(position, sibling_id)?;
                    model.selection = Selection::caret(if forward {
                        head
                    } else {
                        head.saturating_sub(sibling_units)
                    });
                    Ok(())
                })?;
                return Ok(true);
            }
            if matches!(
                parent.kind(),
                "tableCell" | "tableHeader" | "tableRow" | "table"
            ) {
                break;
            }
            depth -= 1;
        }
        Ok(false)
    }

    pub fn delete(&mut self, forward: bool) -> EditResult<()> {
        self.delete_with(forward, |model| model.move_grapheme(forward, true))
    }

    pub fn delete_word(&mut self, forward: bool) -> EditResult<()> {
        self.delete_with(forward, |model| model.move_word(forward, true))
    }

    fn delete_with(
        &mut self,
        forward: bool,
        extend: impl FnOnce(&mut Self) -> EditResult<()>,
    ) -> EditResult<()> {
        let before = self.selection;
        let marks = self.stored_marks.clone();
        let input_rule = self.last_input_rule.clone();
        let typing = self.typing.take();
        if self.selection.is_empty() {
            if self.remove_adjacent_block_atom(forward)? {
                return Ok(());
            }
            extend(self)?;
            if self.selection.is_empty() {
                self.typing = typing;
                return Ok(());
            }
            let range = self.selection.range();
            let from = self.document.resolve(range.start)?;
            let to = self.document.resolve(range.end)?;
            if self.enclosing_table_cell(&from.path) != self.enclosing_table_cell(&to.path) {
                self.selection = before;
                return Ok(());
            }
        }
        self.replace(self.selection.range(), "").inspect_err(|_| {
            self.selection = before;
            self.stored_marks = marks;
            self.last_input_rule = input_rule;
            self.typing = typing;
        })
    }

    pub fn backspace_smart(&mut self, allow_undo_input_rule: bool) -> EditResult<()> {
        self.ensure_editable()?;
        if !self.selection.is_empty() {
            return self.replace(self.selection.range(), "");
        }
        if allow_undo_input_rule && self.undo_input_rule()? {
            return Ok(());
        }
        let head = self.normalize_endpoint(self.selection.head, false);
        let resolved = self.document.resolve(head)?;
        if resolved.offset == 0 {
            if matches!(resolved.node.kind(), "heading" | "codeBlock") {
                return self.set_block("paragraph", None);
            }
            if resolved.path.len() >= 3 {
                let item_path = &resolved.path[..resolved.path.len() - 1];
                let list_path = &item_path[..item_path.len() - 1];
                if let (Some(item), Some(list)) =
                    (self.document.node(item_path), self.document.node(list_path))
                    && item.kind() == "taskItem"
                    && list.kind() == "taskList"
                    && *resolved.path.last().expect("para") == 0
                {
                    let item_index = *item_path.last().expect("item index");
                    if item_index == 0 {
                        return self.indent_list(true);
                    }
                    if self.join_task_item_backward(list_path, item_index)? {
                        return Ok(());
                    }
                }
            }
            if resolved.path.len() >= 2
                && let Some(parent) = self
                    .document
                    .node(&resolved.path[..resolved.path.len() - 1])
                && parent.kind() == "blockquote"
                && *resolved.path.last().expect("child") == 0
            {
                return self.lift_blockquote();
            }
        }
        self.delete(false)
    }

    fn join_task_item_backward(
        &mut self,
        list_path: &[usize],
        item_index: usize,
    ) -> EditResult<bool> {
        let list = self.document.node(list_path).expect("taskList");
        let prev_item = list.children.get(item_index - 1).expect("prev task");
        let cur_item = list.children.get(item_index).expect("cur task");
        let Some(prev_para_idx) = prev_item.children.len().checked_sub(1) else {
            return Ok(false);
        };
        let Some(prev_para) = prev_item.children.get(prev_para_idx) else {
            return Ok(false);
        };
        let Some(cur_para) = cur_item.children.get(0) else {
            return Ok(false);
        };
        if prev_para.kind() != "paragraph" || cur_para.kind() != "paragraph" {
            return Ok(false);
        }
        let merged_para =
            prev_para.with_children(concat_inline(&prev_para.children, &cur_para.children));
        let mut merged_children = prev_item.children.split(prev_para_idx).0;
        merged_children = merged_children.concat(&Sequence::one(merged_para));
        if cur_item.children.len() > 1 {
            merged_children = merged_children.concat(&cur_item.children.split(1).1);
        }
        let merged_item = prev_item.with_children(merged_children);
        let list_pos = self.document.position_at_path(list_path).expect("list pos");
        let prev_start = list_pos + 1 + list.children.prefix(item_index - 1);
        let para_offset = prev_item.children.prefix(prev_para_idx);
        let caret = prev_start + 1 + para_offset + 1 + prev_para.children.units();
        let before = self.checkpoint();
        self.document.replace_node(
            list_path,
            list.with_children(
                list.children
                    .splice(item_index - 1..item_index + 1, &Sequence::one(merged_item)),
            ),
        );
        self.selection = Selection::caret(caret);
        self.record(before, 8192);
        Ok(true)
    }
}

fn block_boundary_path(document: &Document, boundary: usize) -> Option<(Vec<usize>, usize)> {
    let mut node = document.root.clone();
    let mut offset = boundary;
    let mut path = Vec::new();
    loop {
        let allows_block_atom = matches!(
            node.kind(),
            "doc" | "blockquote" | "listItem" | "taskItem" | "tableCell" | "tableHeader"
        );
        if offset == 0 {
            return allows_block_atom.then_some((path, 0));
        }
        if offset == node.children.units() {
            return allows_block_atom.then_some((path, node.children.len()));
        }
        let (index, inner, child) = node.children.locate(offset)?;
        if inner == 0 {
            return allows_block_atom.then_some((path, index));
        }
        if inner == child.units() {
            return allows_block_atom.then_some((path, index + 1));
        }
        if child.is_textblock() || child.is_atom() || !child.known() {
            return None;
        }
        path.push(index);
        offset = inner.checked_sub(1)?;
        node = child.clone();
    }
}

fn mask_links_and_code(
    children: &Sequence<NodeRef>,
    typed_link: Option<&Value>,
) -> (String, usize) {
    let mut nodes = Vec::new();
    children.visit(&mut |node| nodes.push(node.clone()));
    let mut in_typed_link = typed_link.is_some();
    let mut masked = Vec::new();
    let mut unlinked_units = None;
    let mut units = 0;
    for node in nodes.into_iter().rev() {
        let link = node.marks().iter().find(|mark| mark["type"] == "link");
        in_typed_link &= link == typed_link;
        let text = inline_text(&Sequence::one(node.clone()));
        let off_limits = text.encode_utf16().count() != node.units()
            || node.marks().iter().any(|mark| mark["type"] == "code");
        if off_limits || (link.is_some() && !in_typed_link) {
            unlinked_units.get_or_insert(units);
            masked.push("\u{fffc}".repeat(node.units()));
        } else {
            masked.push(text);
        }
        if off_limits {
            break;
        }
        units += node.units();
    }
    masked.reverse();
    (masked.concat(), unlinked_units.unwrap_or(units))
}

fn inline_before(
    children: &Sequence<NodeRef>,
    offset: usize,
    units: usize,
) -> Option<(Sequence<NodeRef>, bool)> {
    let through = split_inline(children, offset).ok()?.0;
    (offset.saturating_sub(units)..=offset)
        .find_map(|start| Some((split_inline(&through, start).ok()?.1, start == 0)))
}

fn word_before(
    children: &Sequence<NodeRef>,
    offset: usize,
    typed_link: Option<&Value>,
) -> Option<String> {
    [128, 2048].into_iter().find_map(|units| {
        let (left, at_block_start) = inline_before(children, offset, units)?;
        let (text, _) = mask_links_and_code(&left, typed_link);
        match text.rsplit_once(char::is_whitespace) {
            Some((_, word)) => Some(word.to_owned()),
            None => at_block_start.then_some(text),
        }
    })
}

fn mask_addresses(tail: &mut String, before: &str) -> bool {
    const DELIMITERS: [char; 5] = ['*', '_', '~', '=', '`'];
    let text = format!("{before}{tail}");
    let mut rest = text.as_str();
    let mut masked = String::with_capacity(text.len());
    let mut after_address = false;
    while let Some(address) = super::clipboard::address_run(rest) {
        masked.push_str(&rest[..address.start]);
        after_address = address.end == rest.len();
        let mut kept = &rest[address.clone()];
        if after_address {
            kept = kept.trim_end_matches(DELIMITERS);
            let mut in_word = false;
            masked = masked
                .chars()
                .map(|c| {
                    in_word = c.is_alphanumeric() || (in_word && c == '_');
                    let in_address = DELIMITERS.contains(&c) && kept.contains(c);
                    if in_address || (in_word && c == '_') {
                        '\u{fffc}'
                    } else {
                        c
                    }
                })
                .collect();
        }
        masked.push_str(&"\u{fffc}".repeat(kept.len()));
        rest = &rest[address.start + kept.len()..];
    }
    masked.push_str(rest);
    *tail = masked.chars().skip(before.chars().count()).collect();
    after_address
}

fn has_marks(children: &Sequence<NodeRef>, units: usize) -> bool {
    let Ok((_, span)) = split_inline(children, children.units().saturating_sub(units)) else {
        return true;
    };
    let mut marked = false;
    span.visit(&mut |node| marked |= !node.marks().is_empty());
    marked
}

fn match_delimited_suffix<'a>(
    candidate: &'a str,
    delim: &str,
    at_block_start: bool,
) -> Option<&'a str> {
    let delim_char = delim.chars().next()?;
    let before_close = candidate.strip_suffix(delim)?;
    let open_idx = before_close.rfind(delim)?;
    let content = &before_close[open_idx + delim.len()..];
    if content.is_empty() || content.contains(delim_char) {
        return None;
    }
    let before_open = &before_close[..open_idx];
    if before_open.is_empty() {
        return at_block_start.then_some(content);
    }
    if before_open.ends_with(delim_char) {
        return None;
    }
    Some(content)
}

fn fresh_task_with_status(content: Sequence<NodeRef>, checked: bool) -> NodeRef {
    let node = Node::fresh("taskItem", content);
    let mut fields = (*node.fields).clone();
    fields.insert(
        "attrs".into(),
        json!({
            "taskId": uuid::Uuid::new_v4().to_string(),
            "taskItemId": uuid::Uuid::new_v4().to_string(),
            "status": if checked { "done" } else { "todo" },
            "checked": checked
        }),
    );
    node.with_fields(fields)
}

fn list_as(list: &NodeRef, kind: &str) -> NodeRef {
    let mut fields = (*list.fields).clone();
    fields.insert("type".into(), json!(kind));
    if kind != "orderedList"
        && let Some(mut attrs) = list.attrs().cloned()
    {
        attrs.remove("start");
        if attrs.is_empty() {
            fields.remove("attrs");
        } else {
            fields.insert("attrs".into(), attrs.into());
        }
    }
    list.with_fields(fields)
}

fn first_number(list: &NodeRef) -> u64 {
    list.attr("start").and_then(Value::as_u64).unwrap_or(1)
}

fn number_after(list: &NodeRef) -> Option<u64> {
    first_number(list).checked_add(list.children.len() as u64)
}

fn rows_after(list: &NodeRef, index: usize) -> NodeRef {
    let rows = list.with_children(list.children.split(index + 1).1);
    if list.kind() != "orderedList" {
        return rows;
    }
    let start = first_number(list)
        .saturating_add(index as u64)
        .saturating_add(1);
    starting_at(&rows, start)
}

fn starting_at(list: &NodeRef, start: u64) -> NodeRef {
    let mut attrs = list.attrs().cloned().unwrap_or_default();
    attrs.insert("start".into(), json!(start));
    let mut fields = (*list.fields).clone();
    fields.insert("attrs".into(), attrs.into());
    list.with_fields(fields)
}

fn task_nodes(node: &NodeRef, tasks: &mut HashSet<NodeId>) {
    if node.kind() == "taskItem" {
        tasks.insert(node.id);
    }
    node.children.visit(&mut |child| task_nodes(child, tasks));
}

fn code_content(children: &Sequence<NodeRef>) -> EditResult<Sequence<NodeRef>> {
    let mut invalid = false;
    let mut content = Vec::new();
    children.visit(&mut |child| {
        if child.kind() == "hardBreak" {
            let fields = Map::from_iter([("type".into(), json!("text"))]);
            content.push(Node::text_node("\n", Arc::new(fields)));
        } else if child.text.is_some()
            && child.marks().iter().all(|mark| {
                matches!(
                    mark["type"].as_str(),
                    Some(
                        "bold" | "italic" | "underline" | "strike" | "code" | "highlight" | "link"
                    )
                )
            })
        {
            let mut fields = (*child.fields).clone();
            fields.remove("marks");
            content.push(child.with_fields(fields));
        } else {
            invalid = true;
        }
    });
    if invalid {
        return Err(
            "Code conversion would remove embedded content or future marks; original retained"
                .into(),
        );
    }
    Ok(Sequence::from_items(content))
}

fn fresh_task(content: Sequence<NodeRef>) -> NodeRef {
    let node = Node::fresh("taskItem", content);
    let mut fields = (*node.fields).clone();
    fields.insert(
        "attrs".into(),
        json!({
            "taskId": uuid::Uuid::new_v4().to_string(),
            "taskItemId": uuid::Uuid::new_v4().to_string(),
            "status": "todo",
            "checked": false
        }),
    );
    node.with_fields(fields)
}

fn toggle_marks(marks: &mut Vec<Value>, kind: &str, enabled: Option<bool>) {
    let active = marks.iter().any(|mark| mark["type"] == kind);
    let enabled = enabled.unwrap_or(!active);
    if enabled && kind == "code" {
        marks.clear();
    }
    if enabled && kind != "code" {
        marks.retain(|mark| mark["type"] != "code");
    }
    marks.retain(|mark| mark["type"] != kind);
    if enabled {
        marks.push(json!({"type": kind}));
    }
}
