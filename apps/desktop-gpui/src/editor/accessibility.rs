use std::{collections::HashMap, ops::Range};

use gpui::{Bounds, Pixels, Role, accesskit, point, px, size};
use serde_json::Value;
use unicode_segmentation::UnicodeSegmentation;

use super::{
    document::{Document, NodeId, NodeRef, utf8},
    model::Selection,
    sequence::Measured,
    surface::VisibleLayout,
};
use crate::ui::{
    a11y::A11yTreeSink,
    input::{LineXLookup, to_accesskit_rect, wrapped_visual_rows},
};

struct Segment {
    position: usize,
    units: usize,
    bytes: Range<usize>,
    text: bool,
}

struct BlockRecord {
    node_id: NodeId,
    doc_start: usize,
    doc_end: usize,
    plain_bytes: Range<usize>,
    has_trailing_newline: bool,
    segments: Vec<Segment>,
}

struct ListItemRecord {
    row_ids: Vec<NodeId>,
    label: String,
    nested_lists: Vec<ListRecord>,
}

struct ListRecord {
    kind: String,
    items: Vec<ListItemRecord>,
}

#[derive(Clone, Debug, Default)]
pub struct A11yEditorMap {
    runs: Vec<A11yEditorRunSpan>,
}

#[derive(Clone, Debug)]
struct A11yEditorRunSpan {
    id: accesskit::NodeId,
    /// ProseMirror UTF-16 document position before each grapheme, plus one after the last.
    char_doc_positions: Vec<usize>,
    /// True on the final chunk of a non-final soft-wrapped visual row.
    soft_wrap_end: bool,
}

impl A11yEditorMap {
    pub fn resolve_with_affinity(
        &self,
        position: accesskit::TextPosition,
    ) -> Option<(usize, bool)> {
        let span = self.runs.iter().find(|span| span.id == position.node)?;
        let last = span.char_doc_positions.len().saturating_sub(1);
        let index = position.character_index.min(last);
        let doc_pos = span.char_doc_positions.get(index).copied()?;
        let wrap_end = span.soft_wrap_end && index == last;
        Some((doc_pos, wrap_end))
    }

    pub fn resolve(&self, position: accesskit::TextPosition) -> Option<usize> {
        self.resolve_with_affinity(position).map(|(pos, _)| pos)
    }
}

fn collect_document(document: &Document) -> (String, Vec<BlockRecord>, Vec<ListRecord>) {
    fn walk(
        node: &NodeRef,
        start: usize,
        out: &mut String,
        blocks: &mut Vec<BlockRecord>,
        lists: &mut Vec<ListRecord>,
        current_item: Option<&mut ListItemRecord>,
    ) {
        if node.is_textblock() {
            if let Some(prev) = blocks.last_mut() {
                prev.has_trailing_newline = true;
                out.push('\n');
            }
            let block_byte_start = out.len();
            let mut segments = Vec::new();
            segments.push(Segment {
                position: start,
                units: 0,
                bytes: block_byte_start..block_byte_start,
                text: true,
            });
            let mut position = start;
            for index in 0..node.children.len() {
                let child = node.children.get(index).expect("child");
                let byte = out.len();
                let units = child.units();
                let text = if let Some(text) = &child.text {
                    out.push_str(&text.as_string());
                    true
                } else {
                    out.push_str(match child.kind() {
                        "hardBreak" => "\n",
                        _ => child
                            .attr("label")
                            .and_then(Value::as_str)
                            .unwrap_or("\u{fffc}"),
                    });
                    false
                };
                segments.push(Segment {
                    position,
                    units,
                    bytes: byte..out.len(),
                    text,
                });
                position += units;
            }
            if let Some(item) = current_item {
                item.row_ids.push(node.id);
                let block_text = &out[block_byte_start..out.len()];
                if !block_text.is_empty() {
                    if !item.label.is_empty() {
                        item.label.push('\n');
                    }
                    item.label.push_str(block_text);
                }
            }
            blocks.push(BlockRecord {
                node_id: node.id,
                doc_start: start,
                doc_end: position,
                plain_bytes: block_byte_start..out.len(),
                has_trailing_newline: false,
                segments,
            });
            return;
        }
        if !node.known() || node.is_atom() {
            return;
        }
        if matches!(node.kind(), "bulletList" | "orderedList" | "taskList") {
            let mut items = Vec::new();
            for index in 0..node.children.len() {
                let child = node.children.get(index).expect("child");
                let child_start = start + node.children.prefix(index) + 1;
                if matches!(child.kind(), "listItem" | "taskItem") {
                    let mut item = ListItemRecord {
                        row_ids: Vec::new(),
                        label: String::new(),
                        nested_lists: Vec::new(),
                    };
                    for grandchild_idx in 0..child.children.len() {
                        let grandchild = child.children.get(grandchild_idx).expect("child");
                        walk(
                            grandchild,
                            child_start + child.children.prefix(grandchild_idx) + 1,
                            out,
                            blocks,
                            lists,
                            Some(&mut item),
                        );
                    }
                    items.push(item);
                } else {
                    walk(child, child_start, out, blocks, lists, None);
                }
            }
            let record = ListRecord {
                kind: node.kind().to_owned(),
                items,
            };
            if let Some(item) = current_item {
                item.nested_lists.push(record);
            } else {
                lists.push(record);
            }
            return;
        }
        let mut current_item = current_item;
        for index in 0..node.children.len() {
            let child = node.children.get(index).expect("child");
            walk(
                child,
                start + node.children.prefix(index) + 1,
                out,
                blocks,
                lists,
                current_item.as_deref_mut(),
            );
        }
    }

    let mut out = String::new();
    let mut blocks = Vec::new();
    let mut lists = Vec::new();
    walk(&document.root, 0, &mut out, &mut blocks, &mut lists, None);
    (out, blocks, lists)
}

struct BlockDocCursor<'a> {
    block: &'a BlockRecord,
    full_text: &'a str,
    seg_idx: usize,
    scanned_byte: usize,
    scanned_doc_pos: usize,
}

impl<'a> BlockDocCursor<'a> {
    fn new(block: &'a BlockRecord, full_text: &'a str) -> Self {
        Self {
            block,
            full_text,
            seg_idx: 0,
            scanned_byte: block.plain_bytes.start,
            scanned_doc_pos: block.doc_start,
        }
    }

    fn doc_pos_at(&mut self, byte: usize) -> usize {
        if byte <= self.block.plain_bytes.start {
            return self.block.doc_start;
        }
        if byte >= self.block.plain_bytes.end {
            return self.block.doc_end;
        }
        if byte < self.block.segments[self.seg_idx].bytes.start {
            self.seg_idx = 0;
            self.scanned_byte = self.block.plain_bytes.start;
            self.scanned_doc_pos = self.block.doc_start;
        }
        while self.seg_idx + 1 < self.block.segments.len()
            && self.block.segments[self.seg_idx + 1].bytes.start <= byte
        {
            self.seg_idx += 1;
            let seg = &self.block.segments[self.seg_idx];
            self.scanned_byte = seg.bytes.start;
            self.scanned_doc_pos = seg.position;
        }
        let seg = &self.block.segments[self.seg_idx];
        if byte >= seg.bytes.end {
            return seg.position + seg.units;
        }
        if seg.text {
            if byte < self.scanned_byte {
                self.scanned_byte = seg.bytes.start;
                self.scanned_doc_pos = seg.position;
            }
            if byte > self.scanned_byte {
                self.scanned_doc_pos += self.full_text[self.scanned_byte..byte]
                    .encode_utf16()
                    .count();
                self.scanned_byte = byte;
            }
            self.scanned_doc_pos
        } else {
            let mid = seg.bytes.start + seg.bytes.len() / 2;
            seg.position + if byte > mid { seg.units } else { 0 }
        }
    }
}

fn doc_pos_to_byte(blocks: &[BlockRecord], full_text: &str, position: usize) -> Option<usize> {
    for block in blocks {
        if position < block.doc_start || position > block.doc_end {
            continue;
        }
        if let Some(segment) = block.segments.iter().find(|segment| {
            segment.position <= position && position <= segment.position + segment.units
        }) {
            return Some(if position == segment.position {
                segment.bytes.start
            } else if segment.text {
                segment.bytes.start
                    + utf8(
                        &full_text[segment.bytes.clone()],
                        position - segment.position,
                    )
                    .ok()?
            } else {
                segment.bytes.end
            });
        }
    }
    None
}

/// The note as a screen reader reads it: each text block on its own line, mentions and
/// chips by their label. Returns that text and the selection as byte offsets into it, or no
/// selection when it is not inside text (an image or a table cell boundary).
pub fn plain_text(document: &Document, selection: Selection) -> (String, Option<(usize, usize)>) {
    let (out, blocks, _) = collect_document(document);
    let anchor = doc_pos_to_byte(&blocks, &out, selection.anchor);
    let head = doc_pos_to_byte(&blocks, &out, selection.head);
    (out, anchor.zip(head))
}

struct EmittedRun {
    id: accesskit::NodeId,
    node: accesskit::Node,
    byte_start: usize,
    char_lengths: Vec<usize>,
    char_doc_positions: Vec<usize>,
    soft_wrap_end: bool,
}

struct RunGeometry<'a> {
    row_origin_x: Pixels,
    row_top: Pixels,
    line_height: Pixels,
    scale: f32,
    soft_wrap_end: bool,
    x_at: &'a dyn Fn(usize) -> Pixels,
}

#[allow(clippy::too_many_arguments)]
fn push_block_run_chunks<B: A11yTreeSink>(
    builder: &mut B,
    runs: &mut Vec<EmittedRun>,
    mut cursor: Option<&mut BlockDocCursor<'_>>,
    slice_global_start: usize,
    slice: &str,
    geometry: Option<RunGeometry<'_>>,
) {
    let graphemes: Vec<(usize, &str)> = slice.grapheme_indices(true).collect();
    let chunks: Vec<&[(usize, &str)]> = if graphemes.is_empty() {
        vec![&graphemes[..]]
    } else {
        graphemes.chunks(u8::MAX as usize).collect()
    };
    let first = runs.len();
    let chunk_count = chunks.len();
    let row_soft_wrap_end = geometry.as_ref().is_some_and(|g| g.soft_wrap_end);
    for (chunk_ix, chunk) in chunks.into_iter().enumerate() {
        let start = chunk.first().map_or(0, |(offset, _)| *offset);
        let end = chunk.last().map_or(0, |(offset, g)| offset + g.len());
        let mut node = accesskit::Node::new(Role::TextRun);
        node.set_value(&slice[start..end]);
        node.set_text_direction(accesskit::TextDirection::LeftToRight);
        node.set_character_lengths(
            chunk
                .iter()
                .map(|(_, g)| g.len().min(u8::MAX as usize) as u8)
                .collect::<Vec<_>>(),
        );
        let mut previous_space = true;
        let mut word_starts = Vec::new();
        for (index, (_, grapheme)) in chunk.iter().enumerate() {
            let space = grapheme.chars().all(char::is_whitespace);
            if previous_space && !space {
                word_starts.push(index as u8);
            }
            previous_space = space;
        }
        node.set_word_starts(word_starts);

        if let Some(RunGeometry {
            row_origin_x,
            row_top,
            line_height,
            scale,
            x_at,
            ..
        }) = geometry
            && scale > 0.0
            && line_height > px(0.)
        {
            let run_start_x = x_at(start);
            let mut positions = Vec::with_capacity(chunk.len());
            let mut widths = Vec::with_capacity(chunk.len());
            let mut max_end_x = run_start_x;
            for (offset, grapheme) in chunk {
                if *grapheme == "\n" || *grapheme == "\r\n" {
                    let rel = (f32::from(max_end_x - run_start_x) * scale).max(0.0);
                    positions.push(rel);
                    widths.push(0.0);
                } else {
                    let gx0 = x_at(*offset);
                    let gx1 = x_at(*offset + grapheme.len());
                    max_end_x = max_end_x.max(gx1);
                    positions.push((f32::from(gx0 - run_start_x) * scale).max(0.0));
                    widths.push((f32::from(gx1 - gx0) * scale).max(0.0));
                }
            }
            let run_width = (max_end_x - run_start_x).max(px(0.));
            node.set_bounds(to_accesskit_rect(
                Bounds::new(
                    point(row_origin_x + run_start_x, row_top),
                    size(run_width, line_height),
                ),
                scale,
            ));
            node.set_character_positions(positions);
            node.set_character_widths(widths);
        }

        let id = builder.synthetic_node_id(("text-run", runs.len()));
        if runs.len() > first {
            let previous = runs.last_mut().expect("run");
            previous.node.set_next_on_line(id);
            node.set_previous_on_line(previous.id);
        }
        let char_lengths: Vec<usize> = chunk.iter().map(|(_, g)| g.len()).collect();
        let mut char_doc_positions = Vec::with_capacity(chunk.len() + 1);
        if let Some(cursor) = cursor.as_deref_mut() {
            for (offset, _) in chunk {
                char_doc_positions.push(cursor.doc_pos_at(slice_global_start + *offset));
            }
            char_doc_positions.push(cursor.doc_pos_at(slice_global_start + end));
        } else {
            char_doc_positions.resize(chunk.len() + 1, 0);
        }
        runs.push(EmittedRun {
            id,
            node,
            byte_start: slice_global_start + start,
            char_lengths,
            char_doc_positions,
            soft_wrap_end: row_soft_wrap_end && chunk_ix + 1 == chunk_count,
        });
    }
}

/// Emits AccessKit `TextRun` children (with per-character bounds/positions/widths from the
/// current frame's laid-out `VisibleLayout`s) plus structural `Role::List` and `Role::Link`
/// nodes, sets `text_selection` on the editor node, and returns the `A11yEditorMap` used to
/// map `Action::SetTextSelection` requests back to ProseMirror document positions.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn emit_editor_a11y<B: A11yTreeSink>(
    builder: &mut B,
    document: &Document,
    selection: Selection,
    layouts: &HashMap<NodeId, VisibleLayout>,
    scale: f32,
    read_only: bool,
) -> A11yEditorMap {
    emit_editor_a11y_with_affinity(
        builder, document, selection, false, layouts, scale, read_only,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn emit_editor_a11y_with_affinity<B: A11yTreeSink>(
    builder: &mut B,
    document: &Document,
    selection: Selection,
    focus_wrap_end: bool,
    layouts: &HashMap<NodeId, VisibleLayout>,
    scale: f32,
    read_only: bool,
) -> A11yEditorMap {
    if read_only {
        builder.parent_node().set_read_only();
    }

    let (full_text, blocks, lists) = collect_document(document);
    let mut runs: Vec<EmittedRun> = Vec::new();

    if blocks.is_empty() {
        push_block_run_chunks(builder, &mut runs, None, 0, "", None);
    } else {
        for block in &blocks {
            let block_slice = &full_text[block.plain_bytes.clone()];
            let visible = layouts.get(&block.node_id);
            let mut cursor = BlockDocCursor::new(block, &full_text);

            if let Some(visible) = visible
                && scale > 0.0
                && visible.row.text.as_ref() == block_slice
            {
                let bounds = visible.layout.bounds();
                let line_height = visible.layout.line_height();
                let lines = visible.layout.line_layouts();
                if block_slice.is_empty() {
                    let slice = if block.has_trailing_newline { "\n" } else { "" };
                    let zero = |_: usize| px(0.);
                    push_block_run_chunks(
                        builder,
                        &mut runs,
                        Some(&mut cursor),
                        block.plain_bytes.start,
                        slice,
                        Some(RunGeometry {
                            row_origin_x: bounds.left(),
                            row_top: bounds.top(),
                            line_height,
                            scale,
                            soft_wrap_end: false,
                            x_at: &zero,
                        }),
                    );
                    continue;
                }
                let mut line_top = bounds.top();
                let mut line_byte_offset = 0usize;
                let line_count = lines.len();
                for (line_idx, line) in lines.iter().enumerate() {
                    let is_last_line = line_idx + 1 == line_count;
                    let has_inner_nl = !is_last_line
                        && block_slice.as_bytes().get(line_byte_offset + line.len())
                            == Some(&b'\n');
                    let x_lookup = LineXLookup::new(&line.unwrapped_layout);
                    let vrows = wrapped_visual_rows(line);
                    let last_vrow_ix = vrows.len().saturating_sub(1);
                    for vrow in &vrows {
                        let global_start =
                            block.plain_bytes.start + line_byte_offset + vrow.bytes.start;
                        let mut global_end =
                            block.plain_bytes.start + line_byte_offset + vrow.bytes.end;
                        if vrow.row_ix == last_vrow_ix
                            && (has_inner_nl || (is_last_line && block.has_trailing_newline))
                        {
                            global_end += 1;
                        }
                        if global_end > full_text.len()
                            || !full_text.is_char_boundary(global_start)
                            || !full_text.is_char_boundary(global_end)
                        {
                            continue;
                        }
                        let slice = &full_text[global_start..global_end];
                        let measure = |offset_in_slice: usize| {
                            let local = (vrow.bytes.start + offset_in_slice).min(vrow.bytes.end);
                            x_lookup.visual_row_x(vrow, local)
                        };
                        push_block_run_chunks(
                            builder,
                            &mut runs,
                            Some(&mut cursor),
                            global_start,
                            slice,
                            Some(RunGeometry {
                                row_origin_x: bounds.left(),
                                row_top: line_top + line_height * vrow.row_ix as f32,
                                line_height,
                                scale,
                                soft_wrap_end: vrow.row_ix < last_vrow_ix,
                                x_at: &measure,
                            }),
                        );
                    }
                    line_top += line.size(line_height).height.max(line_height);
                    line_byte_offset += line.len() + usize::from(has_inner_nl);
                }
            } else {
                // Off-screen block (virtualized) or block with reserved chip width mismatch:
                // emit clean per-line TextRuns (measuring via point_for_byte if laid out).
                let total_end = block.plain_bytes.end + usize::from(block.has_trailing_newline);
                let slice_with_nl = &full_text[block.plain_bytes.start..total_end];
                if slice_with_nl.is_empty() {
                    let geom = visible.filter(|_| scale > 0.0).map(|v| {
                        let b = v.layout.bounds();
                        (b.left(), b.top(), v.layout.line_height(), scale)
                    });
                    let zero = |_: usize| px(0.);
                    push_block_run_chunks(
                        builder,
                        &mut runs,
                        Some(&mut cursor),
                        block.plain_bytes.start,
                        "",
                        geom.map(|(row_origin_x, row_top, line_height, scale)| RunGeometry {
                            row_origin_x,
                            row_top,
                            line_height,
                            scale,
                            soft_wrap_end: false,
                            x_at: &zero,
                        }),
                    );
                } else {
                    let measure_cursor =
                        std::cell::RefCell::new(BlockDocCursor::new(block, &full_text));
                    let mut offset = 0usize;
                    for piece in slice_with_nl.split_inclusive('\n') {
                        let global_start = block.plain_bytes.start + offset;
                        if let Some(visible) = visible.filter(|_| scale > 0.0) {
                            let bounds = visible.layout.bounds();
                            let lh = visible.layout.line_height();
                            let piece_start_doc =
                                measure_cursor.borrow_mut().doc_pos_at(global_start);
                            let row_y = piece_start_doc
                                .checked_sub(visible.block_start)
                                .and_then(|pos| visible.row.byte(pos))
                                .and_then(|byte| visible.point_for_byte(byte, false))
                                .map_or(bounds.top(), |p| p.y);
                            let measure = |local_offset: usize| {
                                let doc_pos = measure_cursor
                                    .borrow_mut()
                                    .doc_pos_at(global_start + local_offset);
                                doc_pos
                                    .checked_sub(visible.block_start)
                                    .and_then(|pos| visible.row.byte(pos))
                                    .and_then(|byte| visible.point_for_byte(byte, false))
                                    .map_or(px(0.), |p| (p.x - bounds.left()).max(px(0.)))
                            };
                            push_block_run_chunks(
                                builder,
                                &mut runs,
                                Some(&mut cursor),
                                global_start,
                                piece,
                                Some(RunGeometry {
                                    row_origin_x: bounds.left(),
                                    row_top: row_y,
                                    line_height: lh,
                                    scale,
                                    soft_wrap_end: false,
                                    x_at: &measure,
                                }),
                            );
                        } else {
                            push_block_run_chunks(
                                builder,
                                &mut runs,
                                Some(&mut cursor),
                                global_start,
                                piece,
                                None,
                            );
                        }
                        offset += piece.len();
                    }
                }
            }
        }
    }

    // Map anchor & head to AccessKit TextSelection (normalizing Select All structural edges).
    let norm_anchor = if selection.anchor == 0 || selection.anchor >= document.units() {
        document.normalize_caret(selection.anchor, selection.anchor >= document.units())
    } else {
        selection.anchor
    };
    let norm_head = if selection.head == 0 || selection.head >= document.units() {
        document.normalize_caret(selection.head, selection.head >= document.units())
    } else {
        selection.head
    };
    let byte_to_text_pos = |offset: usize, prefer_wrap_end: bool| {
        if prefer_wrap_end
            && let Some(run) = runs.iter().find(|run| {
                run.soft_wrap_end
                    && run.byte_start + run.char_lengths.iter().sum::<usize>() == offset
            })
        {
            return Some(accesskit::TextPosition {
                node: run.id,
                character_index: run.char_lengths.len(),
            });
        }
        let run = runs
            .iter()
            .rev()
            .find(|run| run.byte_start <= offset)
            .or(runs.first())?;
        let mut byte = run.byte_start;
        let character_index = run
            .char_lengths
            .iter()
            .take_while(|length| {
                let before = byte < offset;
                byte += **length;
                before
            })
            .count();
        Some(accesskit::TextPosition {
            node: run.id,
            character_index,
        })
    };
    if let (Some(a_byte), Some(h_byte)) = (
        doc_pos_to_byte(&blocks, &full_text, norm_anchor),
        doc_pos_to_byte(&blocks, &full_text, norm_head),
    ) && let (Some(anchor), Some(focus)) = (
        byte_to_text_pos(a_byte, false),
        byte_to_text_pos(h_byte, focus_wrap_end),
    ) {
        builder
            .parent_node()
            .set_text_selection(accesskit::TextSelection { anchor, focus });
    }

    let mut spans = Vec::with_capacity(runs.len());
    for run in runs {
        builder.push_child(run.id, run.node);
        spans.push(A11yEditorRunSpan {
            id: run.id,
            char_doc_positions: run.char_doc_positions,
            soft_wrap_end: run.soft_wrap_end,
        });
    }

    // Structural Role::List nodes with their Role::ListItem children (including virtualized rows).
    // Snapshot the editor's direct children once so nested list/item nodes pushed into the
    // builder are detached in a single O(N) pass rather than copying on every item.
    if !lists.is_empty() {
        let mut kept_children = builder.parent_node().children().to_vec();
        let mut next_list_id = 0usize;
        let mut next_item_id = 0usize;
        for list in &lists {
            if let Some(list_id) = emit_list_subtree(
                builder,
                list,
                layouts,
                scale,
                &mut next_list_id,
                &mut next_item_id,
            ) {
                kept_children.push(list_id);
            }
        }
        builder.parent_node().set_children(kept_children);
    }

    // Structural Role::Link nodes for inline link marks and appLink chips on laid-out rows.
    let mut link_index = 0usize;
    let mut sorted_rows: Vec<&VisibleLayout> = layouts.values().collect();
    sorted_rows.sort_by_key(|l| l.block_start + l.row.start);
    for visible in sorted_rows {
        for span in &visible.row.spans {
            let link_info = if span.node.kind() == "appLink" {
                let url = span
                    .node
                    .attr("url")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let label =
                    super::app_link::label(span.node.fields.get("attrs").unwrap_or(&Value::Null));
                Some((label, url))
            } else {
                span.marks.iter().find_map(|mark| {
                    if mark["type"] == "link" {
                        let href = mark["attrs"]["href"].as_str().map(str::to_owned);
                        let text = visible.row.text.get(span.bytes.clone()).unwrap_or("");
                        let label = if !text.trim().is_empty() {
                            text.to_owned()
                        } else if let Some(ref href) = href
                            && !href.trim().is_empty()
                        {
                            href.clone()
                        } else {
                            "Link".to_owned()
                        };
                        Some((label, href))
                    } else {
                        None
                    }
                })
            };
            if let Some((label, url)) = link_info {
                let mut node = accesskit::Node::new(Role::Link);
                node.set_label(if label.trim().is_empty() {
                    "Link".to_owned()
                } else {
                    label
                });
                if let Some(url) = url.filter(|u| !u.trim().is_empty()) {
                    node.set_url(url);
                }
                if scale > 0.0
                    && let Some(union) = union_bounds(visible.byte_rects(span.bytes.clone()))
                {
                    node.set_bounds(to_accesskit_rect(union, scale));
                }
                let id = builder.synthetic_node_id(("editor-link", link_index));
                builder.push_child(id, node);
                link_index += 1;
            }
        }
    }

    A11yEditorMap { runs: spans }
}

fn collect_list_item_bounds(
    item: &ListItemRecord,
    layouts: &HashMap<NodeId, VisibleLayout>,
    out: &mut Vec<Bounds<Pixels>>,
) {
    for id in &item.row_ids {
        if let Some(layout) = layouts.get(id) {
            out.push(layout.layout.bounds());
        }
    }
    for nested in &item.nested_lists {
        for nested_item in &nested.items {
            collect_list_item_bounds(nested_item, layouts, out);
        }
    }
}

fn emit_list_subtree<B: A11yTreeSink>(
    builder: &mut B,
    list: &ListRecord,
    layouts: &HashMap<NodeId, VisibleLayout>,
    scale: f32,
    next_list_id: &mut usize,
    next_item_id: &mut usize,
) -> Option<accesskit::NodeId> {
    let list_key = *next_list_id;
    *next_list_id += 1;
    let mut node = accesskit::Node::new(Role::List);
    let (label, list_style) = match list.kind.as_str() {
        "orderedList" => ("Numbered list", accesskit::ListStyle::Numeric),
        "taskList" => ("Task list", accesskit::ListStyle::Other),
        _ => ("Bullet list", accesskit::ListStyle::Disc),
    };
    node.set_label(label);
    node.set_list_style(list_style);
    let mut list_bounds = Vec::new();
    for item in &list.items {
        let item_key = *next_item_id;
        *next_item_id += 1;
        let mut item_node = accesskit::Node::new(Role::ListItem);
        if !item.label.is_empty() {
            item_node.set_label(item.label.clone());
        }
        let mut item_bounds = Vec::new();
        collect_list_item_bounds(item, layouts, &mut item_bounds);
        list_bounds.extend(item_bounds.iter().copied());
        if scale > 0.0
            && let Some(union) = union_bounds(item_bounds)
        {
            item_node.set_bounds(to_accesskit_rect(union, scale));
        }
        for nested in &item.nested_lists {
            if let Some(nested_id) =
                emit_list_subtree(builder, nested, layouts, scale, next_list_id, next_item_id)
            {
                item_node.push_child(nested_id);
            }
        }
        let item_id = builder.synthetic_node_id(("editor-list-item", item_key));
        if builder.push_child(item_id, item_node) {
            node.push_child(item_id);
        }
    }
    if scale > 0.0
        && let Some(union) = union_bounds(list_bounds)
    {
        node.set_bounds(to_accesskit_rect(union, scale));
    }
    let id = builder.synthetic_node_id(("editor-list", list_key));
    builder.push_child(id, node).then_some(id)
}

fn union_bounds(iter: impl IntoIterator<Item = Bounds<Pixels>>) -> Option<Bounds<Pixels>> {
    let mut result: Option<(Pixels, Pixels, Pixels, Pixels)> = None;
    for b in iter {
        result = Some(match result {
            None => (b.left(), b.top(), b.right(), b.bottom()),
            Some((l, t, r, bot)) => (
                l.min(b.left()),
                t.min(b.top()),
                r.max(b.right()),
                bot.max(b.bottom()),
            ),
        });
    }
    result.map(|(l, t, r, b)| Bounds::from_corners(point(l, t), point(r, b)))
}
