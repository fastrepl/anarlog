use std::{ops::Range, sync::Arc};

use serde_json::{Map, Value, json};

use super::{
    document::{
        Document, EditResult, Node, NodeId, NodeRef, Resolved, concat_inline, split_inline,
    },
    sequence::{Measured, Sequence},
};

pub(super) fn removable(node: &NodeRef) -> EditResult<()> {
    if !node.known() {
        return Err("This selection contains a future node; original content retained".into());
    }
    let mut result = Ok(());
    node.children.visit(&mut |child| {
        if result.is_ok() {
            result = removable(child);
        }
    });
    result
}

pub(super) fn removable_inline(
    children: &Sequence<NodeRef>,
    range: Range<usize>,
) -> EditResult<()> {
    if range.is_empty() {
        return Ok(());
    }
    let through = split_inline(children, range.end)?.0;
    let selected = split_inline(&through, range.start)?.1;
    let mut result = Ok(());
    selected.visit(&mut |node| {
        if result.is_ok() {
            result = removable(node);
        }
    });
    result
}

pub(super) fn adjacent_block(document: &Document, path: &[usize], forward: bool) -> Option<usize> {
    fn edge(node: &NodeRef, path: &mut Vec<usize>, forward: bool) -> Option<(Vec<usize>, usize)> {
        if node.is_textblock() {
            return Some((
                path.clone(),
                if forward { 0 } else { node.children.units() },
            ));
        }
        if !node.known() {
            return None;
        }
        for offset in 0..node.children.len() {
            let index = if forward {
                offset
            } else {
                node.children.len() - 1 - offset
            };
            path.push(index);
            let result = edge(node.children.get(index)?, path, forward);
            path.pop();
            if result.is_some() {
                return result;
            }
        }
        None
    }
    let mut cursor = path.to_vec();
    while let Some(index) = cursor.pop() {
        let parent = document.node(&cursor)?;
        let mut next = if forward {
            index.checked_add(1)
        } else {
            index.checked_sub(1)
        };
        while let Some(index) = next.filter(|index| *index < parent.children.len()) {
            cursor.push(index);
            let result = edge(parent.children.get(index)?, &mut cursor, forward);
            cursor.pop();
            if let Some((path, offset)) = result {
                return document
                    .position_at_path(&path)
                    .map(|start| start + 1 + offset);
            }
            next = if forward {
                index.checked_add(1)
            } else {
                index.checked_sub(1)
            };
        }
    }
    None
}

pub(super) fn replace_across_range(
    document: &Document,
    from: &Resolved,
    to: &Resolved,
    range: Range<usize>,
    children: Sequence<NodeRef>,
) -> EditResult<NodeRef> {
    fn visit(
        node: &NodeRef,
        start: usize,
        range: &Range<usize>,
        from: &Resolved,
        to: &Resolved,
        children: &Sequence<NodeRef>,
    ) -> EditResult<Option<NodeRef>> {
        if node.id == from.node.id {
            return Ok(Some(node.with_children(children.clone())));
        }
        if node.id == to.node.id {
            return Ok(None);
        }
        let end = start + node.units();
        if end <= range.start || start >= range.end {
            return Ok(Some(node.clone()));
        }
        if !node.known() {
            return Err("This selection contains a future node; original content retained".into());
        }
        let is_cell = matches!(node.kind(), "tableCell" | "tableHeader");
        let contains_from = start < from.start && end > from.start + from.node.children.units();
        if node.kind() != "doc" && !contains_from && start >= range.start && end <= range.end {
            if is_cell {
                removable(node)?;
                return Ok(Some(node.with_children(Sequence::one(Node::fresh(
                    "paragraph",
                    Sequence::default(),
                )))));
            }
            if node.kind() != "tableRow" {
                removable(node)?;
                return Ok(None);
            }
        }
        let content_start = start + usize::from(node.kind() != "doc");
        let Some((first, _, _)) = node
            .children
            .locate(range.start.saturating_sub(content_start))
        else {
            return Ok(Some(node.clone()));
        };
        let mut last = first;
        let mut changed = Vec::new();
        while let Some(child) = node.children.get(last) {
            let child_start = content_start + node.children.prefix(last);
            if child_start >= range.end {
                break;
            }
            if let Some(child) = visit(child, child_start, range, from, to, children)? {
                changed.push(child);
            }
            last += 1;
        }
        let mut content = node
            .children
            .splice(first..last, &Sequence::from_items(changed));
        if content.len() == 0 {
            if is_cell {
                return Ok(Some(node.with_children(Sequence::one(Node::fresh(
                    "paragraph",
                    Sequence::default(),
                )))));
            }
            return Ok(None);
        }
        if matches!(node.kind(), "listItem" | "taskItem")
            && content
                .get(0)
                .is_some_and(|child| child.kind() != "paragraph")
        {
            content = Sequence::one(Node::fresh("paragraph", Sequence::default())).concat(&content);
        }
        Ok(Some(node.with_children(content)))
    }
    let range =
        range.start.min(from.start - 1)..range.end.max(to.start + to.node.children.units() + 1);
    visit(&document.root, 0, &range, from, to, &children)?
        .ok_or_else(|| "Replacement would remove the document root".into())
}

pub(super) fn replace_preserving_table(
    document: &Document,
    range: Range<usize>,
    from: &Resolved,
    preserve_from: bool,
    text: &str,
    from_fields: &Arc<Map<String, Value>>,
) -> EditResult<(NodeRef, Option<(NodeId, usize)>)> {
    fn inserted_for(text: &str, fields: &Arc<Map<String, Value>>) -> Sequence<NodeRef> {
        if text.is_empty() {
            Sequence::default()
        } else {
            Sequence::one(Node::text_node(text, fields.clone()))
        }
    }

    fn fresh_cell_paragraph(
        text: &str,
        plain_fields: &Arc<Map<String, Value>>,
        caret_target: &mut Option<(NodeId, usize)>,
    ) -> NodeRef {
        if caret_target.is_none() {
            let para = Node::fresh("paragraph", inserted_for(text, plain_fields));
            *caret_target = Some((para.id, 0));
            para
        } else {
            Node::fresh("paragraph", Sequence::default())
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn visit(
        node: &NodeRef,
        start: usize,
        range: &Range<usize>,
        from: &Resolved,
        preserve_from: bool,
        text: &str,
        from_fields: &Arc<Map<String, Value>>,
        plain_fields: &Arc<Map<String, Value>>,
        caret_target: &mut Option<(NodeId, usize)>,
    ) -> EditResult<Option<NodeRef>> {
        let end = start + node.units();
        if end <= range.start || start >= range.end {
            return Ok(Some(node.clone()));
        }
        if !node.known() {
            return Err("This selection contains a future node; original content retained".into());
        }
        let is_cell = matches!(node.kind(), "tableCell" | "tableHeader");
        let contains_from = preserve_from && from.start >= start && from.start < end;
        if node.kind() != "doc" && start >= range.start && end <= range.end {
            if is_cell {
                removable(node)?;
                let para = fresh_cell_paragraph(text, plain_fields, caret_target);
                return Ok(Some(node.with_children(Sequence::one(para))));
            }
            if node.kind() != "tableRow" && !contains_from {
                removable(node)?;
                return Ok(None);
            }
        }
        if node.is_textblock() {
            let content_start = start + 1;
            let from_off = range
                .start
                .saturating_sub(content_start)
                .min(node.children.units());
            let to_off = range
                .end
                .saturating_sub(content_start)
                .min(node.children.units());
            removable_inline(&node.children, from_off..to_off)?;
            let (left, _) = split_inline(&node.children, from_off)?;
            let (_, right) = split_inline(&node.children, to_off)?;
            let inserted = if caret_target.is_none() {
                *caret_target = Some((node.id, left.units()));
                let fields = if node.id == from.node.id && node.kind() != "codeBlock" {
                    from_fields
                } else {
                    plain_fields
                };
                inserted_for(text, fields)
            } else {
                Sequence::default()
            };
            let children = concat_inline(&concat_inline(&left, &inserted), &right);
            return Ok(Some(node.with_children(children)));
        }
        let content_start = start + usize::from(node.kind() != "doc");
        let Some((first, _, _)) = node
            .children
            .locate(range.start.saturating_sub(content_start))
        else {
            return Ok(Some(node.clone()));
        };
        let mut last = first;
        let mut changed = Vec::new();
        while let Some(child) = node.children.get(last) {
            let child_start = content_start + node.children.prefix(last);
            if child_start >= range.end {
                break;
            }
            if let Some(child) = visit(
                child,
                child_start,
                range,
                from,
                preserve_from,
                text,
                from_fields,
                plain_fields,
                caret_target,
            )? {
                changed.push(child);
            }
            last += 1;
        }
        let mut content = node
            .children
            .splice(first..last, &Sequence::from_items(changed));
        if content.len() == 0 {
            if is_cell || node.kind() == "doc" {
                let para = fresh_cell_paragraph(text, plain_fields, caret_target);
                return Ok(Some(node.with_children(Sequence::one(para))));
            }
            return Ok(None);
        }
        if matches!(node.kind(), "listItem" | "taskItem")
            && content
                .get(0)
                .is_some_and(|child| child.kind() != "paragraph")
        {
            content = Sequence::one(Node::fresh("paragraph", Sequence::default())).concat(&content);
        }
        Ok(Some(node.with_children(content)))
    }

    let plain_fields = Arc::new(Map::from_iter([("type".into(), json!("text"))]));
    let mut caret_target = None;
    let root = visit(
        &document.root,
        0,
        &range,
        from,
        preserve_from,
        text,
        from_fields,
        &plain_fields,
        &mut caret_target,
    )?
    .ok_or_else(|| "Replacement would remove the document root".to_owned())?;
    Ok((root, caret_target))
}

pub(super) fn selected_blocks(
    document: &Document,
    range: Range<usize>,
) -> EditResult<Vec<Resolved>> {
    fn visit(
        node: &NodeRef,
        start: usize,
        path: &mut Vec<usize>,
        range: &Range<usize>,
        output: &mut Vec<Resolved>,
    ) -> EditResult<()> {
        if start + node.units() <= range.start || start > range.end {
            return Ok(());
        }
        if !node.known() {
            return Err("This selection contains a future node; original content retained".into());
        }
        if node.is_textblock() {
            output.push(Resolved {
                path: path.clone(),
                node: node.clone(),
                start: start + 1,
                offset: range
                    .start
                    .saturating_sub(start + 1)
                    .min(node.children.units()),
            });
            return Ok(());
        }
        let content_start = start + usize::from(node.kind() != "doc");
        if let Some((mut index, _, _)) = node
            .children
            .locate(range.start.saturating_sub(content_start))
        {
            while let Some(child) = node.children.get(index) {
                let child_start = content_start + node.children.prefix(index);
                if child_start > range.end {
                    break;
                }
                path.push(index);
                visit(child, child_start, path, range, output)?;
                path.pop();
                index += 1;
            }
        }
        Ok(())
    }
    let mut blocks = Vec::new();
    visit(&document.root, 0, &mut Vec::new(), &range, &mut blocks)?;
    Ok(blocks)
}

pub(super) fn copy_range(
    document: &Document,
    range: Range<usize>,
) -> EditResult<Sequence<NodeRef>> {
    fn slice(node: &NodeRef, start: usize, range: &Range<usize>) -> EditResult<Option<NodeRef>> {
        if start + node.units() <= range.start || start >= range.end {
            return Ok(None);
        }
        if range.start <= start && range.end >= start + node.units() {
            return Ok(Some(node.clone()));
        }
        if node.is_textblock() {
            let a = range.start.saturating_sub(start + 1);
            let b = range
                .end
                .saturating_sub(start + 1)
                .min(node.children.units());
            let through = split_inline(&node.children, b)?.0;
            return Ok(Some(node.with_children(split_inline(&through, a)?.1)));
        }
        if !node.known() || node.is_atom() {
            return Err("Cannot partially copy an opaque node".into());
        }
        let mut content = Vec::new();
        for index in 0..node.children.len() {
            let child = node.children.get(index).expect("child");
            let child_start =
                start + usize::from(node.kind() != "doc") + node.children.prefix(index);
            if child_start >= range.end {
                break;
            }
            if let Some(child) = slice(child, child_start, range)? {
                content.push(child);
            }
        }
        Ok(Some(node.with_children(Sequence::from_items(content))))
    }
    Ok(slice(&document.root, 0, &range)?
        .ok_or("Empty selection")?
        .children
        .clone())
}
