use std::{ops::Range, sync::Arc};

use gpui::{
    Bounds, Context, FontStyle, FontWeight, IntoElement, MouseButton, Pixels, Point, SharedString,
    StrikethroughStyle, StyledText, TextLayout, TextRun, UnderlineStyle, Window, canvas, div, fill,
    point, prelude::*, px, size,
};
use serde_json::Value;

use super::{
    EditorPane,
    document::{Document, NodeRef, utf8},
    drop::BlockDrag,
    model::Selection,
    sequence::Measured,
};
use crate::ui::{
    a11y::Accessible,
    input::{
        editable_visual_rows, glyph_index_in_wrapped_line, hit_test_visual_row,
        hit_test_wrapped_line, position_in_wrapped_line, range_rects_in_wrapped_line,
        visual_row_for_index, visual_row_x, wrapped_visual_rows,
    },
    theme::{MEDIUM, is_dark, radius, text_selection, theme},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Rail {
    Line,
    Branch,
    End,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BlockStyle {
    pub depth: usize,
    lists: usize,
    bullets: usize,
    ordered: usize,
    marker: String,
    guides: Vec<(usize, Rail)>,
    quotes: Vec<(usize, usize)>,
    parent_is_item: bool,
    list_follows: bool,
    done: bool,
    strike: bool,
    pub(super) space: usize,
}

impl BlockStyle {
    pub(super) fn indent(&self) -> usize {
        self.depth * 20 + self.lists * 4
    }

    fn child(&self, node: &NodeRef, index: usize) -> Self {
        let mut child = self.clone();
        if index > 0 {
            child.guides.retain(|(_, rail)| *rail != Rail::End);
            for (_, rail) in &mut child.guides {
                *rail = Rail::Line;
            }
        }
        if is_list(node) {
            if self.parent_is_item {
                let last = index + 1 == node.children.len() && !self.list_follows;
                let rail = if last { Rail::End } else { Rail::Branch };
                child.guides.push((self.indent(), rail));
            }
            child.lists += 1;
            child.depth += 1;
        } else if node.kind() == "blockquote" {
            child.quotes.push((self.indent(), self.space));
            child.depth += 1;
        }
        if node.kind() == "bulletList" {
            child.bullets += 1;
        }
        if node.kind() == "orderedList" {
            child.ordered += 1;
        }
        child.marker = match node.kind() {
            "orderedList" => ordered_marker(
                node.attr("start").and_then(Value::as_u64).unwrap_or(1) + index as u64,
                child.ordered,
            ),
            "bulletList" => "•".into(),
            "taskItem" => if node.task_done() { "[x]" } else { "[ ]" }.into(),
            _ if index == 0 => self.marker.clone(),
            _ => String::new(),
        };
        child.parent_is_item = matches!(node.kind(), "listItem" | "taskItem");
        child.list_follows =
            child.parent_is_item && node.children.get(index + 1).is_some_and(is_list);
        if node.kind() == "taskItem" {
            child.done = self.done || node.task_done();
            child.strike = node.task_done();
        } else {
            child.strike = false;
        }
        if index > 0 {
            child.space = space_above(node, index);
            for (_, top) in &mut child.quotes {
                *top = 0;
            }
        }
        child
    }
}

fn is_list(node: &NodeRef) -> bool {
    matches!(node.kind(), "bulletList" | "orderedList" | "taskList")
}

fn space_above(parent: &NodeRef, index: usize) -> usize {
    let (Some(above), Some(node)) = (parent.children.get(index - 1), parent.children.get(index))
    else {
        return 0;
    };
    if above.kind() == "paragraph" && above.children.len() == 0 {
        return 0;
    }
    let is_prose =
        |node: &NodeRef| is_list(node) || matches!(node.kind(), "paragraph" | "blockquote");
    if node.kind() == "heading" {
        return heading_scale(heading_level(node)).2;
    }
    if !is_prose(above) || !is_prose(node) || matches!(parent.kind(), "listItem" | "taskItem") {
        return 0;
    }
    if is_list(above) != is_list(node) {
        8
    } else if parent.kind() == "blockquote" {
        4
    } else {
        0
    }
}

pub(super) fn heading_level(node: &NodeRef) -> u8 {
    node.attr("level").and_then(Value::as_u64).unwrap_or(1) as u8
}

fn heading_scale(level: u8) -> (f32, f32, usize) {
    match level {
        1 => (24., 30., 24),
        2 => (20., 28., 20),
        3 => (18., 27., 14),
        _ => (16., 24., 8),
    }
}

fn ordered_marker(number: u64, depth: usize) -> String {
    match depth.saturating_sub(1) % 3 {
        1 => {
            let mut letters = Vec::new();
            let mut rest = number.max(1);
            while rest > 0 {
                rest -= 1;
                letters.push(b'a' + (rest % 26) as u8);
                rest /= 26;
            }
            letters.reverse();
            format!("{}.", String::from_utf8(letters).expect("ascii"))
        }
        2 if (1..4000).contains(&number) => {
            let mut rest = number;
            let mut roman = String::new();
            for (value, digits) in [
                (1000, "m"),
                (900, "cm"),
                (500, "d"),
                (400, "cd"),
                (100, "c"),
                (90, "xc"),
                (50, "l"),
                (40, "xl"),
                (10, "x"),
                (9, "ix"),
                (5, "v"),
                (4, "iv"),
                (1, "i"),
            ] {
                while rest >= value {
                    roman.push_str(digits);
                    rest -= value;
                }
            }
            format!("{roman}.")
        }
        _ => format!("{number}."),
    }
}

#[cfg(test)]
pub fn block_target(document: &Document, index: usize) -> Option<(NodeRef, usize, usize, String)> {
    block_layout(document, index)
        .map(|(node, start, style)| (node, start, style.depth, style.marker))
}

pub fn block_layout(document: &Document, mut index: usize) -> Option<(NodeRef, usize, BlockStyle)> {
    let mut node = document.root.clone();
    let mut start = 0;
    let mut style = BlockStyle::default();
    while node.projects_children() {
        let (child_index, remaining, child) = node.children.locate_render(index)?;
        style = style.child(&node, child_index);
        start += usize::from(node.kind() != "doc") + node.children.prefix(child_index);
        node = child.clone();
        index = remaining;
    }
    Some((node, start, style))
}

pub fn block_index(document: &Document, position: usize) -> Option<usize> {
    let resolved = document.resolve(position).ok()?;
    let mut node = document.root.clone();
    let mut index = 0;
    for child_index in resolved.path {
        if !node.projects_children() {
            break;
        }
        index += node.children.render_prefix(child_index);
        node = node.children.get(child_index)?.clone();
    }
    Some(index)
}

pub fn changed_blocks(old: &NodeRef, new: &NodeRef) -> Range<usize> {
    let (mut old, mut new, mut start) = (old, new, 0);
    while old.projects_children() && new.projects_children() && old.fields == new.fields {
        let len = new.children.len();
        let shorter = len.min(old.children.len());
        let before = old.children.shared(&new.children, false);
        let after = old
            .children
            .shared(&new.children, true)
            .min(shorter - before);
        let first = start + new.children.render_prefix(before);
        if old.children.len() == len
            && before + after + 1 == len
            && let (Some(old_child), Some(new_child)) =
                (old.children.get(before), new.children.get(before))
        {
            (old, new, start) = (old_child, new_child, first);
        } else {
            return first..start + new.children.render_prefix(len - after);
        }
    }
    start..start + new.render_blocks()
}

#[derive(Clone)]
pub struct Span {
    pub bytes: Range<usize>,
    pub position: usize,
    pub units: usize,
    pub atom: bool,
    pub marks: Vec<Value>,
    pub node: NodeRef,
}

#[derive(Clone)]
pub struct Row {
    pub id: u64,
    pub start: usize,
    pub text: SharedString,
    pub spans: Vec<Span>,
    pub kind: String,
    pub level: u8,
    pub style: BlockStyle,
}

impl Row {
    pub fn position(&self, byte: usize) -> usize {
        let byte = byte.min(self.text.len());
        for span in &self.spans {
            if byte <= span.bytes.end {
                return self.start
                    + span.position
                    + if span.atom {
                        usize::from(byte > span.bytes.start + span.bytes.len() / 2) * span.units
                    } else {
                        self.text[span.bytes.start..byte.max(span.bytes.start)]
                            .encode_utf16()
                            .count()
                    };
            }
        }
        self.start
    }

    pub fn byte(&self, position: usize) -> Option<usize> {
        let offset = position.checked_sub(self.start)?;
        if self.spans.is_empty() {
            return (offset == 0).then_some(0);
        }
        for span in &self.spans {
            if (span.position..=span.position + span.units).contains(&offset) {
                return if span.atom {
                    Some(if offset == span.position {
                        span.bytes.start
                    } else {
                        span.bytes.end
                    })
                } else {
                    utf8(&self.text[span.bytes.clone()], offset - span.position)
                        .ok()
                        .map(|n| n + span.bytes.start)
                };
            }
        }
        None
    }
}

pub struct ProjectedBlock {
    pub source: NodeRef,
    pub style: BlockStyle,
    pub rows: Vec<Arc<Row>>,
    pub grid: Option<Grid>,
}

pub struct Grid {
    pub columns: u16,
    pub cells: Vec<GridCell>,
}

pub struct GridCell {
    pub row: i16,
    pub column: i16,
    pub colspan: u16,
    pub rowspan: u16,
    pub header: bool,
    pub rows: Range<usize>,
}

impl ProjectedBlock {
    #[cfg(test)]
    pub fn build(source: NodeRef) -> Self {
        Self::with_layout(source, BlockStyle::default())
    }

    #[cfg(test)]
    pub fn with_context(source: NodeRef, depth: usize, marker: String) -> Self {
        Self::with_layout(
            source,
            BlockStyle {
                depth,
                marker,
                ..Default::default()
            },
        )
    }

    pub fn with_layout(source: NodeRef, style: BlockStyle) -> Self {
        fn visit(node: &NodeRef, start: usize, style: BlockStyle, rows: &mut Vec<Arc<Row>>) {
            if node.is_textblock() {
                let mut text = String::new();
                let mut spans = Vec::new();
                let mut position = 0;
                node.children.visit(&mut |child| {
                    let begin = text.len();
                    if let Some(content) = &child.text {
                        text.push_str(&content.as_string());
                    } else if child.kind() == "hardBreak" {
                        text.push('\n');
                    } else if child.kind() == "appLink" {
                        text.push_str(&super::app_link::label(
                            child.fields.get("attrs").unwrap_or(&Value::Null),
                        ));
                    } else {
                        let label = child
                            .attr("label")
                            .or_else(|| child.attr("name"))
                            .or_else(|| child.attr("alt"))
                            .and_then(Value::as_str)
                            .unwrap_or(child.kind());
                        text.push_str(&format!("[{label}]"));
                    }
                    spans.push(Span {
                        bytes: begin..text.len(),
                        position,
                        units: child.units(),
                        atom: child.text.is_none(),
                        marks: child.marks().to_vec(),
                        node: child.clone(),
                    });
                    position += child.units();
                });
                rows.push(Arc::new(Row {
                    id: node.id,
                    start: start + 1,
                    text: text.into(),
                    spans,
                    kind: node.kind().into(),
                    level: heading_level(node),
                    style,
                }));
            } else if node.is_atom() || !node.known() {
                let label = node
                    .attr("name")
                    .or_else(|| node.attr("alt"))
                    .or_else(|| node.attr("label"))
                    .and_then(Value::as_str)
                    .unwrap_or(node.kind());
                let text: SharedString = if node.kind() == "horizontalRule" {
                    "────────────".into()
                } else if !node.known() {
                    format!("[Unsupported {} — preserved read-only]", node.kind()).into()
                } else {
                    format!("[{label}]").into()
                };
                rows.push(Arc::new(Row {
                    id: node.id,
                    start,
                    spans: vec![Span {
                        bytes: 0..text.len(),
                        position: 0,
                        units: node.units(),
                        atom: true,
                        marks: Vec::new(),
                        node: node.clone(),
                    }],
                    text,
                    kind: node.kind().into(),
                    level: 0,
                    style,
                }));
            } else {
                for index in 0..node.children.len() {
                    let child = node.children.get(index).expect("child");
                    visit(
                        child,
                        start + 1 + node.children.prefix(index),
                        style.child(node, index),
                        rows,
                    );
                }
            }
        }
        let mut rows = Vec::new();
        visit(&source, 0, style.clone(), &mut rows);
        let grid = if source.kind() == "table" {
            let mut cells = Vec::new();
            let mut occupied = std::collections::HashMap::new();
            let mut columns = 0;
            for ri in 0..source.children.len() {
                let row = source.children.get(ri).expect("row");
                let mut column = 0;
                for ci in 0..row.children.len() {
                    while occupied.get(&column).is_some_and(|until| *until > ri) {
                        column += 1;
                    }
                    let cell = row.children.get(ci).expect("cell");
                    let colspan = cell
                        .attr("colspan")
                        .and_then(Value::as_u64)
                        .unwrap_or(1)
                        .clamp(1, 1000) as u16;
                    let rowspan = cell
                        .attr("rowspan")
                        .and_then(Value::as_u64)
                        .unwrap_or(1)
                        .clamp(1, 1000) as u16;
                    let start = 2 + source.children.prefix(ri) + row.children.prefix(ci);
                    let end = start + cell.units();
                    let first = rows.partition_point(|row| row.start < start);
                    let last = rows.partition_point(|row| row.start < end);
                    cells.push(GridCell {
                        row: ri as i16 + 1,
                        column: column as i16 + 1,
                        colspan,
                        rowspan,
                        header: cell.kind() == "tableHeader",
                        rows: first..last,
                    });
                    for index in column..column + usize::from(colspan) {
                        occupied.insert(index, ri + usize::from(rowspan));
                    }
                    column += usize::from(colspan);
                    columns = columns.max(column);
                }
            }
            Some(Grid {
                columns: columns as u16,
                cells,
            })
        } else {
            None
        };
        Self {
            source,
            style,
            rows,
            grid,
        }
    }
}

#[derive(Clone)]
pub struct VisibleLayout {
    pub row: Arc<Row>,
    pub layout: TextLayout,
    pub block_start: usize,
}

impl VisibleLayout {
    pub fn position_with_affinity(&self, point: Point<Pixels>) -> (usize, bool) {
        let (byte, wrap_end) = self.byte_with_affinity_at_point(point);
        (self.block_start + self.row.position(byte), wrap_end)
    }

    pub fn position(&self, point: Point<Pixels>) -> usize {
        self.position_with_affinity(point).0
    }

    pub fn glyph_position_at(&self, point: Point<Pixels>) -> Option<usize> {
        let lines = self.layout.line_layouts();
        let bounds = self.layout.bounds();
        if lines.is_empty() || !bounds.contains(&point) {
            return None;
        }
        let line_height = self.layout.line_height();
        let mut line_top = bounds.top();
        let mut line_start_byte = 0usize;
        for line in &lines {
            let line_h = line.size(line_height).height.max(line_height);
            let line_bottom = line_top + line_h;
            if point.y < line_bottom {
                let local = gpui::point(point.x - bounds.left(), point.y - line_top);
                let local_byte = glyph_index_in_wrapped_line(line, local, line_height)?;
                let byte = (line_start_byte + local_byte).min(self.row.text.len());
                return Some(self.block_start + self.row.position(byte));
            }
            line_top = line_bottom;
            line_start_byte += line.len() + 1;
        }
        None
    }

    pub fn byte_at_point(&self, point: Point<Pixels>) -> Option<usize> {
        if self.row.text.is_empty() {
            return None;
        }
        Some(self.byte_with_affinity_at_point(point).0)
    }

    fn byte_with_affinity_at_point(&self, point: Point<Pixels>) -> (usize, bool) {
        let lines = self.layout.line_layouts();
        if lines.is_empty() {
            return (0, false);
        }
        let bounds = self.layout.bounds();
        let line_height = self.layout.line_height();
        let mut line_top = bounds.top();
        let mut line_start_byte = 0usize;
        for (idx, line) in lines.iter().enumerate() {
            let line_h = line.size(line_height).height.max(line_height);
            let line_bottom = line_top + line_h;
            let is_last = idx + 1 == lines.len();
            if point.y < line_bottom || is_last {
                let local = gpui::point(point.x - bounds.left(), point.y - line_top);
                let (local_byte, wrap_end) = hit_test_wrapped_line(line, local, line_height);
                return (
                    (line_start_byte + local_byte).min(self.row.text.len()),
                    wrap_end,
                );
            }
            line_top = line_bottom;
            line_start_byte += line.len() + 1;
        }
        (self.row.text.len(), false)
    }

    pub fn caret_bounds(&self, position: usize, wrap_end: bool) -> Option<Bounds<Pixels>> {
        let byte = self.row.byte(position.checked_sub(self.block_start)?)?;
        let point = self.point_for_byte(byte, wrap_end)?;
        Some(Bounds::new(point, size(px(1.), self.layout.line_height())))
    }

    pub fn point_for_byte(&self, byte: usize, wrap_end: bool) -> Option<Point<Pixels>> {
        let lines = self.layout.line_layouts();
        if lines.is_empty() {
            return None;
        }
        let bounds = self.layout.bounds();
        let line_height = self.layout.line_height();
        let mut line_top = bounds.top();
        let mut line_start_byte = 0usize;
        for (idx, line) in lines.iter().enumerate() {
            let line_end_byte = line_start_byte + line.len();
            let is_last = idx + 1 == lines.len();
            if byte <= line_end_byte || is_last {
                let local_byte = byte.saturating_sub(line_start_byte).min(line.len());
                let local = position_in_wrapped_line(line, local_byte, line_height, wrap_end);
                return Some(point(bounds.left() + local.x, line_top + local.y));
            }
            line_top += line.size(line_height).height.max(line_height);
            line_start_byte = line_end_byte + 1;
        }
        None
    }

    pub fn bounds_for(&self, range: Range<usize>) -> Option<Bounds<Pixels>> {
        if range.start == range.end {
            return self.caret_bounds(range.start, false);
        }
        let rects = self.line_rects(range.start, range.end);
        rects
            .into_iter()
            .next()
            .or_else(|| self.caret_bounds(range.start, false))
    }

    pub fn byte_rects(&self, range: Range<usize>) -> Vec<Bounds<Pixels>> {
        let lines = self.layout.line_layouts();
        if lines.is_empty() {
            return Vec::new();
        }
        let bounds = self.layout.bounds();
        let line_height = self.layout.line_height();
        let mut rects = Vec::new();
        let mut line_top = bounds.top();
        let mut line_start_byte = 0usize;
        for (idx, line) in lines.iter().enumerate() {
            let line_end_byte = line_start_byte + line.len();
            if range.end >= line_start_byte && range.start <= line_end_byte {
                let local_start = range.start.saturating_sub(line_start_byte).min(line.len());
                let local_end = range.end.saturating_sub(line_start_byte).min(line.len());
                let covers_hard_break = idx + 1 < lines.len()
                    && range.start <= line_end_byte
                    && range.end > line_end_byte;
                if local_start < local_end || covers_hard_break {
                    rects.extend(range_rects_in_wrapped_line(
                        line,
                        point(bounds.left(), line_top),
                        line_height,
                        local_start..local_end,
                        covers_hard_break,
                    ));
                }
            }
            line_top += line.size(line_height).height.max(line_height);
            line_start_byte = line_end_byte + 1;
        }
        rects
    }

    pub fn line_rects(&self, start: usize, end: usize) -> Vec<Bounds<Pixels>> {
        let Some(start_byte) = start
            .checked_sub(self.block_start)
            .and_then(|pos| self.row.byte(pos))
        else {
            return Vec::new();
        };
        let Some(end_byte) = end
            .checked_sub(self.block_start)
            .and_then(|pos| self.row.byte(pos))
        else {
            return Vec::new();
        };
        if start_byte == end_byte {
            return self
                .point_for_byte(start_byte, false)
                .map(|origin| vec![Bounds::new(origin, size(px(1.), self.layout.line_height()))])
                .unwrap_or_default();
        }
        self.byte_rects(start_byte..end_byte)
    }

    pub fn last_text_row_center(&self) -> Pixels {
        let after_text = self.layout.line_layouts().last().map_or(0, |line| {
            let start = self.row.text.rfind('\n').map_or(0, |newline| newline + 1);
            wrapped_visual_rows(line).len()
                - editable_visual_rows(line, self.row.text.len() - start).len()
        });
        let line_height = self.layout.line_height();
        self.layout.bounds().bottom() - line_height * (after_text as f32 + 0.5)
    }

    pub fn step_visual_row(
        &self,
        position: usize,
        wrap_end: bool,
        forward: bool,
        target_x: Pixels,
    ) -> Option<(usize, bool)> {
        let byte = self.row.byte(position.checked_sub(self.block_start)?)?;
        let lines = self.layout.line_layouts();
        if lines.is_empty() {
            return None;
        }
        let bounds = self.layout.bounds();
        let local_x = target_x - bounds.left();
        let mut flat = Vec::new();
        let mut line_start_byte = 0usize;
        for (line_idx, line) in lines.iter().enumerate() {
            let vrows = editable_visual_rows(line, self.row.text.len() - line_start_byte);
            let count = vrows.len();
            for vrow in vrows {
                flat.push((line_idx, line_start_byte, count, vrow));
            }
            line_start_byte += line.len() + 1;
        }
        let mut cur_line_idx = lines.len() - 1;
        let mut cur_line_start = 0usize;
        let mut scan = 0usize;
        for (idx, line) in lines.iter().enumerate() {
            let end = scan + line.len();
            if byte <= end {
                cur_line_idx = idx;
                cur_line_start = scan;
                break;
            }
            scan = end + 1;
        }
        let cur_vrows =
            editable_visual_rows(&lines[cur_line_idx], self.row.text.len() - cur_line_start);
        let cur_local = byte
            .saturating_sub(cur_line_start)
            .min(lines[cur_line_idx].len());
        let cur_vrow_ix = visual_row_for_index(&cur_vrows, cur_local, wrap_end);
        let cur_flat_ix = flat
            .iter()
            .position(|(li, _, _, v)| *li == cur_line_idx && v.row_ix == cur_vrow_ix)?;
        let next_flat_ix = if forward {
            cur_flat_ix + 1
        } else {
            cur_flat_ix.checked_sub(1)?
        };
        let (target_li, target_start, row_count, ref target_vrow) = *flat.get(next_flat_ix)?;
        let (local_byte, next_wrap_end) =
            hit_test_visual_row(&lines[target_li], target_vrow, row_count, local_x);
        let global_byte = (target_start + local_byte).min(self.row.text.len());
        Some((
            self.block_start + self.row.position(global_byte),
            next_wrap_end,
        ))
    }

    pub fn visual_line_boundary(
        &self,
        position: usize,
        wrap_end: bool,
        end: bool,
    ) -> Option<(usize, bool)> {
        let byte = self.row.byte(position.checked_sub(self.block_start)?)?;
        let lines = self.layout.line_layouts();
        if lines.is_empty() {
            return None;
        }
        let mut scan = 0usize;
        for (idx, line) in lines.iter().enumerate() {
            let line_end = scan + line.len();
            if byte <= line_end || idx + 1 == lines.len() {
                let local = byte.saturating_sub(scan).min(line.len());
                let vrows = editable_visual_rows(line, self.row.text.len() - scan);
                let row_ix = visual_row_for_index(&vrows, local, wrap_end);
                let vrow = &vrows[row_ix];
                let (target_local, next_wrap_end) = if end {
                    (vrow.bytes.end, row_ix + 1 < vrows.len())
                } else {
                    (vrow.bytes.start, false)
                };
                let global_byte = (scan + target_local).min(self.row.text.len());
                return Some((
                    self.block_start + self.row.position(global_byte),
                    next_wrap_end,
                ));
            }
            scan = line_end + 1;
        }
        None
    }

    pub fn is_on_first_visual_row(&self, position: usize, wrap_end: bool) -> bool {
        let Some(byte) = position
            .checked_sub(self.block_start)
            .and_then(|pos| self.row.byte(pos))
        else {
            return true;
        };
        let lines = self.layout.line_layouts();
        let Some(first) = lines.first() else {
            return true;
        };
        if byte > first.len() {
            return false;
        }
        let vrows = wrapped_visual_rows(first);
        visual_row_for_index(&vrows, byte, wrap_end) == 0
    }

    pub fn visual_x_at(&self, position: usize, wrap_end: bool) -> Option<Pixels> {
        let byte = self.row.byte(position.checked_sub(self.block_start)?)?;
        let lines = self.layout.line_layouts();
        let mut scan = 0usize;
        for (idx, line) in lines.iter().enumerate() {
            let line_end = scan + line.len();
            if byte <= line_end || idx + 1 == lines.len() {
                let local = byte.saturating_sub(scan).min(line.len());
                let vrows = wrapped_visual_rows(line);
                let row_ix = visual_row_for_index(&vrows, local, wrap_end);
                return Some(visual_row_x(line, &vrows[row_ix], local));
            }
            scan = line_end + 1;
        }
        None
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum RowPlace {
    Body,
    Cell { header: bool },
    Title,
}

impl RowPlace {
    pub fn inset(self) -> f32 {
        if matches!(self, Self::Cell { .. }) {
            0.
        } else {
            12.
        }
    }
}

pub fn render_row(
    row: Arc<Row>,
    block_start: usize,
    current: bool,
    place: RowPlace,
    placeholder: Option<SharedString>,
    suffix: Option<String>,
    marked: Option<Range<usize>>,
    grip: Option<(BlockDrag, f32)>,
    window: &mut Window,
    cx: &mut Context<EditorPane>,
) -> gpui::AnyElement {
    let colors = theme(window);
    let title = place == RowPlace::Title;
    let mut base = window.text_style().to_run(0);
    base.color = if row.style.quotes.is_empty() {
        colors.foreground
    } else {
        colors.muted_foreground
    };
    if row.style.done {
        base.color.a *= 0.5;
    }
    if row.kind == "horizontalRule" {
        base.color = gpui::transparent_black();
    }
    if row.style.strike {
        base.strikethrough = Some(StrikethroughStyle {
            thickness: px(1.),
            color: None,
        });
    }
    let rule = row.kind == "horizontalRule";
    let (font_size, line_height) = match row.kind.as_str() {
        _ if rule => (1., 1.),
        _ if title => (28., 35.),
        "heading" => {
            let (font_size, line_height, _) = heading_scale(row.level);
            (font_size, line_height)
        }
        "codeBlock" => (14., 20.),
        _ => (16., 24.),
    };
    let (row, chips) = super::app_link::reserve(row, &base, px(font_size), colors, window, cx);
    let is_right_to_left = |c| {
        matches!(
            c,
            '\u{590}'..='\u{8ff}'
                | '\u{200f}'
                | '\u{fb1d}'..='\u{fdff}'
                | '\u{fe70}'..='\u{fefc}'
                | '\u{10800}'..='\u{10fff}'
                | '\u{1e800}'..='\u{1efff}'
        )
    };
    let right_to_left = row.text.contains(is_right_to_left);
    let starts_right_to_left = row
        .text
        .chars()
        .find(|c| c.is_alphabetic() || *c == '\u{200f}')
        .is_some_and(is_right_to_left);
    let mut runs = Vec::new();
    let mut fills: Vec<(Range<usize>, gpui::Hsla, Pixels)> = Vec::new();
    for span in &row.spans {
        if !chips.is_empty() && span.node.kind() == "appLink" {
            runs.push(TextRun {
                len: span.bytes.len(),
                color: gpui::transparent_black(),
                background_color: None,
                underline: None,
                strikethrough: None,
                ..base.clone()
            });
            continue;
        }
        let mut run = TextRun {
            len: span.bytes.len(),
            ..base.clone()
        };
        let has_mark = |kind: &str| span.marks.iter().any(|mark| mark["type"] == kind);
        let link = has_mark("link");
        let blue_link = link && (right_to_left || has_mark("underline"));
        if link {
            run.color = match (blue_link, is_dark(window)) {
                (false, _) => colors.foreground,
                (true, false) => gpui::rgb(0x2563eb).into(),
                (true, true) => gpui::rgb(0x60a5fa).into(),
            };
            run.font.weight = MEDIUM;
            run.underline = (!starts_right_to_left).then(|| UnderlineStyle {
                thickness: px(1.),
                color: Some(gpui::rgb(0x3b82f6).into()),
                wavy: false,
            });
        }
        let mut fill_mark = |color, radius| match fills.last_mut() {
            Some((range, last, _)) if *last == color && range.end == span.bytes.start => {
                range.end = span.bytes.end
            }
            _ => fills.push((span.bytes.clone(), color, radius)),
        };
        for mark in &span.marks {
            match mark.get("type").and_then(Value::as_str).unwrap_or("") {
                "bold" => run.font.weight = FontWeight::SEMIBOLD,
                "italic" => run.font.style = FontStyle::Italic,
                "code" => {
                    run.font.family = crate::ui::theme::monospace_font(cx);
                    fill_mark(colors.muted, radius::SM);
                }
                "underline" => {
                    run.underline.get_or_insert(UnderlineStyle {
                        thickness: px(1.),
                        color: None,
                        wavy: false,
                    });
                }
                "strike" => {
                    run.strikethrough = Some(StrikethroughStyle {
                        thickness: px(1.),
                        color: None,
                    })
                }
                "highlight" => {
                    fill_mark(gpui::rgb(0xfef08a).into(), radius::XS);
                    if matches!(
                        window.appearance(),
                        gpui::WindowAppearance::Dark | gpui::WindowAppearance::VibrantDark
                    ) {
                        run.color = gpui::rgb(if blue_link { 0x2563eb } else { 0x1c1917 }).into();
                    }
                }
                _ => {}
            }
        }
        if row.kind == "codeBlock" {
            run.font.family = crate::ui::theme::monospace_font(cx);
        }
        if place == (RowPlace::Cell { header: true }) {
            run.font.weight = FontWeight::SEMIBOLD;
        }
        if row.kind == "heading" {
            run.font.weight = if title || run.font.weight == FontWeight::SEMIBOLD {
                FontWeight::BOLD
            } else {
                FontWeight::SEMIBOLD
            };
        }
        runs.push(run);
    }
    let text = if row.text.is_empty() {
        " ".into()
    } else {
        row.text.clone()
    };
    if runs.is_empty() {
        runs.push(TextRun {
            len: text.len(),
            ..base.clone()
        });
    }
    if let Some(marked) = marked
        && !row.text.is_empty()
    {
        let row_start = block_start + row.start;
        let row_end = block_start + row.position(row.text.len());
        if marked.end > row_start && marked.start < row_end {
            let start_pos = marked.start.max(row_start) - block_start;
            let end_pos = marked.end.min(row_end) - block_start;
            if let (Some(start_byte), Some(end_byte)) = (row.byte(start_pos), row.byte(end_pos))
                && start_byte < end_byte
            {
                runs = apply_marked_underline(runs, start_byte..end_byte, colors.foreground);
            }
        }
    }
    let text: SharedString = match &suffix {
        Some(suffix) => {
            base.font.weight = FontWeight::BOLD;
            runs.push(TextRun {
                len: suffix.len(),
                ..base
            });
            format!("{text}{suffix}").into()
        }
        None => text,
    };
    let text = StyledText::new(text).with_runs(runs);
    let layout = text.layout().clone();
    let visible = VisibleLayout {
        row: row.clone(),
        layout: layout.clone(),
        block_start,
    };
    let entity = cx.entity();
    let prepaint_entity = entity.clone();
    let prepaint_layout = visible.clone();
    let find_entity = entity.clone();
    let find_layout = visible.clone();
    let chip_layout = visible.clone();
    let (above, below) = match row.kind.as_str() {
        "codeBlock" => (7., 7.),
        _ if rule => (2., 2.),
        _ if title => (4., 3.),
        _ => (font_size * 0.125, font_size * 0.125),
    };
    let top = row.style.space as f32 + above;
    let (padding_y, padding_x) = if row.kind == "codeBlock" {
        (14., 10.5)
    } else {
        (0., 0.)
    };
    let first_line = top + padding_y;
    let marker_center = first_line + line_height / 2.;
    let inset = place.inset();
    let indent = row.style.indent() as f32;
    let marker_left = inset + indent - 24.;
    let marker_color = colors.foreground.opacity(0.65);
    let number = (!matches!(row.style.marker.as_str(), "" | "•" | "[ ]" | "[x]")).then(|| {
        let edge = font_size * 15. / 16.;
        let overhang = if matches!(place, RowPlace::Cell { .. }) {
            6.
        } else {
            10.
        };
        let room = edge.max(21.) + overhang;
        let split = |count: usize| {
            let marker = &row.style.marker;
            let lines = marker
                .as_bytes()
                .chunks(marker.len().div_ceil(count))
                .map(|line| SharedString::from(String::from_utf8_lossy(line).into_owned()))
                .collect::<Vec<_>>();
            let width = lines
                .iter()
                .map(|line| {
                    let run = window.text_style().to_run(line.len());
                    window
                        .text_system()
                        .shape_line(line.clone(), px(font_size), &[run], None)
                        .width
                        / px(1.)
                })
                .fold(0., f32::max)
                / font_size;
            let limit = if count == 1 {
                ((edge + overhang) / width).max(9.).min(font_size)
            } else {
                ((line_height + above + below) / count as f32).min(9.)
            };
            let size = limit.min(room / width);
            (lines, (edge - width * size).max(-overhang), size)
        };
        (2..=4).fold(split(1), |best, count| {
            if best.2 >= font_size.min(8.) {
                return best;
            }
            let next = split(count);
            if next.2 > best.2 { next } else { best }
        })
    });
    let tick_length = number
        .as_ref()
        .map_or(8., |(_, left, _)| (left + 12.5).clamp(0., 8.));

    let text_stack = div()
        .relative()
        .w_full()
        .min_w_0()
        .child(
            canvas(
                move |_, _, _| (),
                move |_, (), window, app| {
                    paint_mark_fills(&find_layout, &fills, px(font_size), window);
                    if current {
                        let editor = find_entity.read(app);
                        if !editor.comment_anchors.is_empty() {
                            paint_comment_anchors(
                                &find_layout,
                                &editor.comment_anchors,
                                editor.active_comment_id.as_deref(),
                                window,
                            );
                        }
                        if let Some(find) = &editor.find {
                            paint_found(&find_layout, &find.matches, window);
                        }
                        if let Some(changes) = &editor.changes
                            && editor
                                .model
                                .as_ref()
                                .is_some_and(|model| changes.current(model))
                        {
                            paint_changes(&find_layout, &changes.ranges, &changes.removed, window);
                        }
                    }
                },
            )
            .absolute()
            .size_full()
            .top_0()
            .left_0(),
        )
        .child(text)
        .when(!chips.is_empty(), |view| {
            view.child(super::app_link::paint(chip_layout, chips, colors))
        })
        .child(
            canvas(
                move |_, window, app| {
                    if current {
                        prepaint_entity.update(app, |this, _| {
                            this.record_row_layout(prepaint_layout.clone(), window.scale_factor());
                        });
                    }
                },
                move |_, (), window, app| {
                    entity.update(app, |this, cx| {
                        if !current {
                            return;
                        }
                        if let Some(model) = &this.model {
                            paint_selection(
                                &visible,
                                model.selection,
                                this.wrap_end,
                                this.focus.is_focused(window),
                                this.caret.read(cx).visible(window),
                                window,
                                colors.foreground,
                            );
                        }
                        this.record_row_layout(visible, window.scale_factor());
                    });
                },
            )
            .absolute()
            .size_full()
            .top_0()
            .left_0(),
        );

    let semantic_label = |fallback: &'static str| -> SharedString {
        if row.text.trim().is_empty() {
            SharedString::from(fallback)
        } else {
            format!("{}{}", row.text, suffix.as_deref().unwrap_or_default()).into()
        }
    };

    let content = match row.kind.as_str() {
        "codeBlock" => div()
            .id(("editor-code", row.id))
            .role(gpui::Role::Code)
            .aria_label(semantic_label("Code block"))
            .relative()
            .w_full()
            .min_w_0()
            .py(px(padding_y))
            .px(px(padding_x))
            .rounded(radius::XL)
            .bg(colors.muted)
            .child(text_stack)
            .into_any_element(),
        "heading" => div()
            .id(("editor-heading", row.id))
            .a11y_heading(
                semantic_label("Heading"),
                usize::from(row.level.clamp(1, 6)),
            )
            .relative()
            .w_full()
            .min_w_0()
            .child(text_stack)
            .into_any_element(),
        _ if !row.style.quotes.is_empty() => div()
            .id(("editor-quote", row.id))
            .role(gpui::Role::Blockquote)
            .relative()
            .w_full()
            .min_w_0()
            .child(text_stack)
            .into_any_element(),
        _ => text_stack.into_any_element(),
    };

    let outer = div()
        .relative()
        .w_full()
        .min_w_0()
        .min_h(px(line_height))
        .text_size(px(font_size))
        .line_height(px(line_height))
        .pt(px(top))
        .pb(px(below))
        .pl(px(inset + indent))
        .pr(px(inset))
        .when(rule, |view| {
            view.child(
                div()
                    .absolute()
                    .top(px(top))
                    .left(px(inset + indent))
                    .right(px(inset))
                    .h(px(1.))
                    .bg(colors.border),
            )
        })
        .children(row.style.guides.iter().map(|(offset, rail)| {
            let color = colors.foreground.opacity(0.3);
            let tick = marker_center - 0.5;
            div()
                .absolute()
                .left(px(inset + *offset as f32 - 16.5))
                .top_0()
                .bottom_0()
                .w(px(1.))
                .map(|view| match rail {
                    Rail::Line => view.bg(color),
                    Rail::Branch => view.bg(color).child(
                        div()
                            .absolute()
                            .left(px(1.))
                            .top(px(tick))
                            .w(px(tick_length))
                            .h(px(1.))
                            .bg(color),
                    ),
                    Rail::End => view.child(
                        canvas(
                            |_, _, _| (),
                            move |bounds, (), window, _| {
                                paint_rail_end(bounds, px(tick), px(tick_length), color, window)
                            },
                        )
                        .size_full(),
                    ),
                })
        }))
        .children(row.style.quotes.iter().map(|(offset, top)| {
            div()
                .absolute()
                .left(px(inset + *offset as f32))
                .top(px(*top as f32))
                .bottom_0()
                .w(px(3.))
                .bg(colors.border)
        }))
        .when_some(number, |view, (lines, left, size)| {
            let leading = if lines.len() == 1 { line_height } else { size };
            view.child(
                div()
                    .absolute()
                    .left(px(marker_left + left))
                    .top(px(marker_center - lines.len() as f32 * leading / 2.))
                    .flex()
                    .flex_col()
                    .items_end()
                    .whitespace_nowrap()
                    .text_size(px(size))
                    .line_height(px(leading))
                    .text_color(marker_color)
                    .children(lines),
            )
        })
        .when(!row.style.marker.is_empty(), |div| {
            let marker = row.style.marker.clone();
            if matches!(marker.as_str(), "[ ]" | "[x]") {
                let done = marker == "[x]";
                let task = block_start + row.start;
                div.child(
                    gpui::div()
                        .id(("task", row.id))
                        .a11y_checkbox(
                            if row.text.is_empty() {
                                SharedString::from("Task")
                            } else {
                                row.text.clone()
                            },
                            done,
                        )
                        .a11y_press(cx, move |this, _, cx| {
                            if let Some(model) = &mut this.model {
                                let before = model.revision;
                                let result = model.toggle_task(task);
                                this.edited(before, result, cx);
                            }
                        })
                        .absolute()
                        .left(px(marker_left))
                        .top(px(marker_center - font_size / 2.))
                        .size(px(font_size))
                        .rounded(radius::SM)
                        .flex()
                        .items_center()
                        .justify_center()
                        .border(px(1.5))
                        .cursor_pointer()
                        .when_else(
                            done,
                            |view| view.bg(colors.foreground).border_color(colors.foreground),
                            |view| {
                                view.border_color(marker_color)
                                    .hover(|view| view.border_color(colors.foreground))
                            },
                        )
                        .on_mouse_down(
                            gpui::MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                if let Some(model) = &mut this.model {
                                    let before = model.revision;
                                    let result = model.toggle_task(block_start + row.start);
                                    this.edited(before, result, cx);
                                }
                                cx.stop_propagation();
                            }),
                        )
                        .when(done, |view| {
                            view.child(
                                gpui::svg()
                                    .path("editor/TaskCheck.svg")
                                    .absolute()
                                    .top(px(-1.5))
                                    .left(px(-1.5))
                                    .size(px(font_size))
                                    .text_color(colors.background),
                            )
                        }),
                )
            } else if marker == "•" {
                let variant = row.style.bullets.saturating_sub(1) % 3;
                let size = font_size * if variant == 2 { 0.42 } else { 0.5 };
                div.child(
                    gpui::div()
                        .absolute()
                        .left(px(marker_left + font_size * 0.5 - size / 2.))
                        .top(px(marker_center - size / 2.))
                        .size(px(size))
                        .when(variant != 2, |view| view.rounded(radius::FULL))
                        .when_else(
                            variant == 1,
                            |view| view.border(px(1.5)).border_color(marker_color),
                            |view| view.bg(marker_color),
                        ),
                )
            } else {
                div
            }
        })
        .when_some(placeholder, |view, placeholder| {
            view.child(
                div()
                    .absolute()
                    .top(px(first_line))
                    .left(px(inset + indent + padding_x))
                    .text_color(colors.muted_foreground.opacity(0.6))
                    .child(placeholder),
            )
        })
        .child(content)
        .when_some(grip, |view, (drag, reach)| {
            view.child(block_grip(
                drag,
                reach,
                px(first_line),
                px(line_height),
                colors.muted_foreground,
                cx,
            ))
        });

    outer.into_any_element()
}

fn block_grip(
    drag: BlockDrag,
    reach: f32,
    top: Pixels,
    height: Pixels,
    color: gpui::Hsla,
    cx: &Context<EditorPane>,
) -> impl IntoElement {
    let id = drag.id;
    let group = SharedString::from(format!("block-{id}"));
    div()
        .group(group.clone())
        .absolute()
        .top_0()
        .bottom_0()
        .left(px(-reach))
        .right_0()
        .child(
            div()
                .id(("block-grip", id))
                .invisible()
                .group_hover(group, |style| style.visible())
                .absolute()
                .top(top)
                .left_0()
                .h(height)
                .w(px(12. + reach))
                .flex()
                .items_center()
                .justify_center()
                .gap(px(2.))
                .cursor_grab()
                .children((0..2).map(|_| {
                    div().flex().flex_col().gap(px(2.)).children(
                        (0..3).map(|_| div().size(px(2.5)).rounded(radius::FULL).bg(color)),
                    )
                }))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| this.press_block_grip(window, cx)),
                )
                .on_drag(drag, EditorPane::start_block_drag(cx)),
        )
}

pub(crate) fn apply_marked_underline(
    runs: Vec<TextRun>,
    marked: Range<usize>,
    color: gpui::Hsla,
) -> Vec<TextRun> {
    if marked.start >= marked.end {
        return runs;
    }
    let underline = Some(UnderlineStyle {
        thickness: px(1.),
        color: Some(color),
        wavy: false,
    });
    let mut out = Vec::with_capacity(runs.len() + 2);
    let mut offset = 0usize;
    for run in runs {
        let start = offset;
        let end = offset + run.len;
        offset = end;
        if end <= marked.start || start >= marked.end {
            if run.len > 0 {
                out.push(run);
            }
            continue;
        }
        let overlap_start = start.max(marked.start);
        let overlap_end = end.min(marked.end);
        if overlap_start > start {
            out.push(TextRun {
                len: overlap_start - start,
                ..run.clone()
            });
        }
        if overlap_end > overlap_start {
            out.push(TextRun {
                len: overlap_end - overlap_start,
                underline,
                ..run.clone()
            });
        }
        if end > overlap_end {
            out.push(TextRun {
                len: end - overlap_end,
                ..run
            });
        }
    }
    out
}

fn paint_rail_end(
    line: Bounds<Pixels>,
    tick: Pixels,
    length: Pixels,
    color: gpui::Hsla,
    window: &mut Window,
) {
    let line = window.pixel_snap_bounds(line);
    let width = line.size.width;
    let x = line.left() + width / 2.;
    let y = window.pixel_snap(line.top() + tick) + width / 2.;
    let radius = px(2.5);
    let mut path = gpui::PathBuilder::stroke(width);
    path.move_to(point(x, line.top()));
    path.line_to(point(x, y + radius));
    path.arc_to(
        point(radius, radius),
        px(0.),
        true,
        true,
        point(x - radius, y),
    );
    path.line_to(point(line.right() + length, y));
    if let Ok(path) = path.build() {
        window.paint_path(path, color);
    }
}

fn paint_mark_fills(
    layout: &VisibleLayout,
    fills: &[(Range<usize>, gpui::Hsla, Pixels)],
    font_size: Pixels,
    window: &mut Window,
) {
    for (range, color, corner) in fills {
        for line in layout.byte_rects(range.clone()) {
            let height = (font_size * 1.25).min(line.size.height);
            let bounds = Bounds::new(
                point(line.left() - *corner / 2., line.center().y - height / 2.),
                size(line.size.width + *corner, height),
            );
            window.paint_quad(
                fill(bounds, *color).corner_radii(radius::clamped_quad_radii(*corner, bounds.size)),
            );
        }
    }
}

fn paint_comment_anchors(
    layout: &VisibleLayout,
    anchors: &[super::comment_anchors::ResolvedCommentAnchor],
    active_comment_id: Option<&str>,
    window: &mut Window,
) {
    let row_start = layout.block_start + layout.row.start;
    let row_end = layout.block_start + layout.row.position(layout.row.text.len());
    let dark = crate::ui::theme::is_dark(window);
    let inactive_fill = gpui::hsla(43. / 360., 0.96, 0.56, if dark { 0.20 } else { 0.22 });
    let active_fill = gpui::hsla(43. / 360., 0.96, 0.56, if dark { 0.38 } else { 0.42 });
    let inactive_bar = gpui::hsla(
        38. / 360.,
        0.92,
        if dark { 0.62 } else { 0.45 },
        if dark { 0.50 } else { 0.55 },
    );
    let active_bar = gpui::hsla(38. / 360., 0.92, if dark { 0.68 } else { 0.42 }, 0.90);

    for anchor in anchors {
        if anchor.to <= row_start || anchor.from >= row_end {
            continue;
        }
        let is_active = active_comment_id.is_some_and(|id| id == anchor.comment_id.as_ref());
        let bg = if is_active {
            active_fill
        } else {
            inactive_fill
        };
        let bar = if is_active { active_bar } else { inactive_bar };
        for rect in layout.line_rects(anchor.from.max(row_start), anchor.to.min(row_end)) {
            if rect.size.width > px(0.) {
                window.paint_quad(fill(rect, bg));
                window.paint_quad(fill(
                    Bounds::new(
                        point(rect.left(), (rect.bottom() - px(1.5)).max(rect.top())),
                        size(rect.size.width, px(1.5)),
                    ),
                    bar,
                ));
            }
        }
    }
}

fn paint_found(layout: &VisibleLayout, matches: &[Range<usize>], window: &mut Window) {
    let row_start = layout.block_start + layout.row.start;
    let row_end = layout.block_start + layout.row.position(layout.row.text.len());
    let color = super::find::editor_match_color(crate::ui::theme::is_dark(window));
    let first = matches.partition_point(|range| range.end <= row_start);
    for range in &matches[first..] {
        if range.start >= row_end {
            break;
        }
        for rect in layout.line_rects(range.start.max(row_start), range.end.min(row_end)) {
            window.paint_quad(fill(rect, color));
        }
    }
}

fn paint_changes(
    layout: &VisibleLayout,
    ranges: &[Range<usize>],
    removed: &[(usize, bool)],
    window: &mut Window,
) {
    let row_start = layout.block_start + layout.row.start;
    let row_end = layout.block_start + layout.row.position(layout.row.text.len());
    let accent = gpui::Hsla::from(gpui::rgb(0x009fff));
    let dark = crate::ui::theme::is_dark(window);
    let color = accent.opacity(if dark { 0.24 } else { 0.14 });
    for range in ranges {
        if range.end <= row_start || range.start >= row_end {
            continue;
        }
        for rect in layout.line_rects(range.start.max(row_start), range.end.min(row_end)) {
            window.paint_quad(fill(rect, color));
        }
    }
    let bounds = layout.layout.bounds();
    for &(position, below) in removed {
        if position < row_start || position > row_end {
            continue;
        }
        let Some(caret) = layout.caret_bounds(position, false) else {
            continue;
        };
        let top = if below {
            caret.bottom() + px(3.)
        } else {
            caret.top() - px(4.)
        };
        let mut left = bounds.left();
        while left < bounds.right() {
            let width = px(6.).min(bounds.right() - left);
            window.paint_quad(fill(
                Bounds::new(point(left, top), size(width, px(1.5))),
                accent.opacity(if dark { 0.7 } else { 0.55 }),
            ));
            left += px(10.);
        }
    }
}

fn paint_selection(
    layout: &VisibleLayout,
    selection: Selection,
    wrap_end: bool,
    focused: bool,
    caret_visible: bool,
    window: &mut Window,
    caret_color: gpui::Hsla,
) {
    if !focused || (selection.is_empty() && !caret_visible) {
        return;
    }
    let row_start = layout.block_start + layout.row.start;
    let row_end = layout.block_start + layout.row.position(layout.row.text.len());
    let range = selection.range();
    if range.end < row_start || range.start > row_end {
        return;
    }
    if range.is_empty() {
        if let Some(caret) = layout.caret_bounds(range.start, wrap_end) {
            window.paint_quad(fill(caret, caret_color));
        }
        return;
    }
    let start = range.start.max(row_start);
    let end = range.end.min(row_end);
    let color = text_selection(window);
    for rect in layout.line_rects(start, end) {
        window.paint_quad(fill(rect, color));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor::model::EditorModel;
    use serde_json::json;

    #[test]
    fn virtual_rows_preserve_nested_guides_and_unicode_positions() {
        let raw = json!({"type":"doc","content":[
            {"type":"bulletList","content":[
                {"type":"listItem","content":[
                    {"type":"paragraph","content":[{"type":"text","text":"First α"}]}
                ]},
                {"type":"listItem","content":[
                    {"type":"paragraph","content":[{"type":"text","text":"Second 日本"}]},
                    {"type":"bulletList","content":[
                        {"type":"listItem","content":[
                            {"type":"paragraph","content":[{"type":"text","text":"Nested 🚀"}]},
                            {"type":"paragraph","content":[{"type":"text","text":"Continued"}]}
                        ]}
                    ]}
                ]}
            ]}
        ]})
        .to_string();
        let document = Document::parse(raw.clone().into()).unwrap();
        let whole = ProjectedBlock::build(document.root.children.get(0).unwrap().clone());
        assert_eq!(whole.rows.len(), 4);
        for (index, (indent, guides, marker, bullets)) in [
            (24, vec![], "•", 1),
            (24, vec![], "•", 1),
            (48, vec![(24, Rail::End)], "•", 2),
            (48, vec![], "", 2),
        ]
        .into_iter()
        .enumerate()
        {
            let (node, start, style) = block_layout(&document, index).unwrap();
            assert_eq!(style.indent(), indent);
            assert_eq!(style.guides, guides);
            assert_eq!(style.marker, marker);
            assert_eq!(style.bullets, bullets);
            let block = ProjectedBlock::with_layout(node.clone(), style);
            let row = &block.rows[0];
            assert_eq!(row.style, whole.rows[index].style);
            assert_eq!(row.text, whole.rows[index].text);
            assert_eq!(start + row.start, whole.rows[index].start);
            let end = row.position(row.text.len());
            assert_eq!(row.byte(end), Some(row.text.len()));
            assert!(Arc::ptr_eq(
                &document.resolve(start + end).unwrap().node,
                &node
            ));
        }
        assert_eq!(document.serialize().unwrap().as_ref(), raw);
    }

    #[test]
    fn rail_ends_at_the_last_child_and_skips_its_subtree() {
        let item = |text: &str, nested: Vec<Value>| {
            let mut content =
                vec![json!({"type":"paragraph","content":[{"type":"text","text":text}]})];
            content.extend(nested);
            json!({"type":"listItem","content":content})
        };
        let bullets = |items: Vec<Value>| json!({"type":"bulletList","content":items});
        let leaf = |text| item(text, vec![]);
        let document = Document::parse(
            json!({"type":"doc","content":[bullets(vec![
                item("Parent", vec![
                    bullets(vec![item("Middle", vec![bullets(vec![leaf("Below middle")])])]),
                    json!({"type":"orderedList","content":[
                        item("Last", vec![bullets(vec![leaf("Below last")])])
                    ]}),
                ]),
                leaf("Next parent"),
            ])]})
            .to_string()
            .into(),
        )
        .unwrap();
        let guides: Vec<_> = (0..6)
            .map(|index| block_layout(&document, index).unwrap().2.guides)
            .collect();
        assert_eq!(
            guides,
            [
                vec![],
                vec![(24, Rail::Branch)],
                vec![(24, Rail::Line), (48, Rail::End)],
                vec![(24, Rail::End)],
                vec![(48, Rail::End)],
                vec![],
            ]
        );
    }

    #[test]
    fn indentation_changes_cache_context_without_replacing_text_nodes() {
        let document = Document::parse(json!({"type":"doc","content":[
            {"type":"bulletList","content":[
                {"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":"First"}]}]},
                {"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":"Second 🚀"}]}]}
            ]}
        ]}).to_string().into()).unwrap();
        let mut model = EditorModel::new(document);
        let (node, start, initial) = block_layout(&model.document, 1).unwrap();
        let cached = ProjectedBlock::with_layout(node.clone(), initial.clone());
        model.select(Selection::caret(start + 1));
        model.indent_list(false).unwrap();
        let (indented, _, style) = block_layout(&model.document, 1).unwrap();
        assert!(Arc::ptr_eq(&node, &indented));
        assert_ne!(cached.style, style);
        assert_eq!(style.indent(), 48);
        assert_eq!(style.bullets, 2);
        assert_eq!(style.guides, vec![(24, Rail::End)]);
        model.indent_list(true).unwrap();
        let (restored, _, style) = block_layout(&model.document, 1).unwrap();
        assert!(Arc::ptr_eq(&node, &restored));
        assert_eq!(style, initial);
    }

    #[test]
    fn task_and_ordered_markers_follow_the_shipping_schema() {
        let paragraph =
            |text: &str| json!({"type":"paragraph","content":[{"type":"text","text":text}]});
        let document = Document::parse(
            json!({"type":"doc","content":[
                {"type":"taskList","content":[
                    {"type":"taskItem","attrs":{"checked":true},"content":[paragraph("legacy")]},
                    {"type":"taskItem","attrs":{"status":"done","checked":false},"content":[paragraph("done")]},
                    {"type":"taskItem","attrs":{"status":"later","checked":true},"content":[paragraph("fallback")]}
                ]},
                {"type":"orderedList","content":[{"type":"listItem","content":[paragraph("one"),
                    {"type":"orderedList","attrs":{"start":2},"content":[{"type":"listItem","content":[paragraph("two"),
                        {"type":"orderedList","attrs":{"start":4},"content":[{"type":"listItem","content":[paragraph("four")]}]}
                    ]}]}
                ]}]}
            ]})
            .to_string()
            .into(),
        )
        .unwrap();
        let markers: Vec<String> = (0..6)
            .map(|index| block_layout(&document, index).unwrap().2.marker)
            .collect();
        assert_eq!(markers, ["[ ]", "[x]", "[x]", "1.", "b.", "iv."]);
    }

    #[test]
    fn bullet_styles_ignore_quote_and_ordered_list_depth() {
        let document = Document::parse(
            json!({"type":"doc","content":[
                {"type":"blockquote","content":[{"type":"bulletList","content":[
                    {"type":"listItem","content":[
                        {"type":"paragraph","content":[{"type":"text","text":"Bullet"}]},
                        {"type":"orderedList","attrs":{"start":4},"content":[
                            {"type":"listItem","content":[
                                {"type":"paragraph","content":[{"type":"text","text":"Ordered"}]},
                                {"type":"bulletList","content":[{"type":"listItem","content":[
                                    {"type":"paragraph","content":[{"type":"text","text":"Nested"}]}
                                ]}]}
                            ]}
                        ]}
                    ]}
                ]}]}
            ]})
            .to_string()
            .into(),
        )
        .unwrap();
        let (_, _, ordered) = block_layout(&document, 1).unwrap();
        assert_eq!(ordered.marker, "4.");
        let (_, _, nested) = block_layout(&document, 2).unwrap();
        assert_eq!(nested.depth, 4);
        assert_eq!(nested.bullets, 2);
        assert_eq!(nested.indent(), 92);
        assert_eq!(nested.guides, vec![(68, Rail::End)]);
    }
}
