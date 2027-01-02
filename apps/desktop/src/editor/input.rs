use std::ops::Range;

use gpui::{
    App, Bounds, Context, EntityInputHandler, KeyDownEvent, Modifiers, Pixels, Point,
    UTF16Selection, Window, px,
};

use super::{
    EditorPane, clipboard,
    document::EditResult,
    model::{EditorModel, Selection},
};
use crate::{contracts::EditorEvent, i18n, ui::caret::Caret, workspace::resource_list::step_menu};

fn places_or_edits(key: &str, modifiers: Modifiers, cx: &App) -> bool {
    match key {
        "left" | "right" | "up" | "down" | "home" | "end" | "pageup" | "pagedown" | "enter"
        | "backspace" | "delete" | "tab" => true,
        "a" | "v" | "x" | "y" | "z" if modifiers.secondary(cx) => true,
        "a" | "d" | "e" | "h" => cfg!(target_os = "macos") && modifiers.control,
        _ => false,
    }
}

impl EditorPane {
    pub(super) fn key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.still_entering_link(event, cx) {
            cx.stop_propagation();
            return;
        }
        let before = self.revision();
        self.apply_key(event, window, cx);
        self.typed(before, cx);
    }

    fn revision(&self) -> Option<u64> {
        self.model.as_ref().map(|model| model.revision)
    }

    pub(super) fn typed(&self, before: Option<u64>, cx: &mut Context<Self>) {
        if self.revision() != before {
            cx.emit(EditorEvent::Typed);
        }
    }

    fn apply_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        Caret::reset_entity(&self.caret, cx);
        let raw_key = event.keystroke.key.as_str();
        let mut modifiers = event.keystroke.modifiers;
        let composing_key = self.compose_key;
        self.compose_key = raw_key == "multi_key"
            || composing_key
                && event.keystroke.key_char.is_none()
                && (raw_key == "space" || raw_key.chars().count() == 1);

        if raw_key == "escape" && self.block_drag.take().is_some() {
            self.drag_scroll = None;
            cx.stop_active_drag(window);
            cx.stop_propagation();
            cx.notify();
            return;
        }

        if self.resize.is_some() && raw_key == "escape" {
            self.resize = None;
            cx.stop_propagation();
            cx.notify();
            return;
        }

        if let Some(menu) = &self.text_menu {
            match raw_key {
                "escape" | "tab" => self.close_text_menu(),
                "up" | "down" => {
                    let enabled: Vec<_> = self
                        .text_menu_items(self.spell_menu.as_ref(), cx)
                        .iter()
                        .enumerate()
                        .filter_map(|(index, item)| (!item.disabled).then_some(index))
                        .collect();
                    let selected = step_menu(menu.selected, &enabled, raw_key == "down");
                    if let Some(menu) = &mut self.text_menu {
                        if let Some(index) = selected {
                            menu.scroll.scroll_to_item(index);
                        }
                        menu.selected = selected;
                    }
                }
                "enter" => {
                    if let Some(index) = menu.selected {
                        let target = menu.target.clone();
                        self.choose_from_text_menu(&target, index, window, cx);
                    }
                }
                _ => {}
            }
            cx.stop_propagation();
            cx.notify();
            return;
        }

        if self.link_input.is_some() {
            if raw_key == "escape" {
                self.close_link_editor(window, cx);
                cx.stop_propagation();
            }
            return;
        }

        if self.is_attachment_backup_focused(window) {
            return;
        }

        if let Some((start, id)) = self.selected_image {
            match raw_key {
                "escape" => {
                    self.selected_image = None;
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                "backspace" | "delete" if !self.read_only => {
                    self.selected_image = None;
                    if let Some(model) = &mut self.model {
                        let before = model.revision;
                        let result = model.remove_block_atom(start, id);
                        self.edited(before, result, cx);
                    }
                    cx.stop_propagation();
                    return;
                }
                "left" | "up" => {
                    self.selected_image = None;
                    if let Some(model) = &mut self.model {
                        let target = model
                            .atom_path(start, id)
                            .and_then(|path| {
                                super::transform::adjacent_block(&model.document, &path, false)
                            })
                            .unwrap_or_else(|| model.document.first_caret());
                        model.select(Selection::caret(target));
                        self.wrap_end = false;
                        self.preferred_x = None;
                    }
                    self.reveal_caret();
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                "right" | "down" | "enter" => {
                    self.selected_image = None;
                    if let Some(model) = &mut self.model {
                        let target = model
                            .atom_path(start, id)
                            .and_then(|path| {
                                super::transform::adjacent_block(&model.document, &path, true)
                            })
                            .unwrap_or_else(|| model.document.edge_caret(true));
                        model.select(Selection::caret(target));
                        self.wrap_end = false;
                        self.preferred_x = None;
                    }
                    self.reveal_caret();
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                _ if !modifiers.secondary(cx) && !modifiers.control && !modifiers.alt => {
                    self.selected_image = None;
                }
                _ => {}
            }
        }

        if self.model.is_none() && places_or_edits(raw_key, modifiers, cx) {
            self.miss_gesture();
        }

        if raw_key != "escape"
            && let Some(model) = &mut self.model
            && model.lost
        {
            let moves_block = modifiers.alt && !modifiers.secondary(cx);
            match raw_key {
                "left" | "right" | "home" | "end" | "pageup" | "pagedown" => {
                    modifiers.shift = false;
                }
                "up" | "down" if !moves_block => modifiers.shift = false,
                "a" if modifiers.secondary(cx) => {}
                _ => {
                    cx.stop_propagation();
                    return;
                }
            }
            model.lost = false;
        }

        if raw_key == "k" && modifiers.secondary(cx) && !modifiers.shift && !modifiers.alt {
            if !self.read_only {
                self.open_link_editor(window, cx);
            }
            cx.stop_propagation();
            return;
        }

        if let Some(menu) = &mut self.mention {
            match raw_key {
                "up" | "down" => {
                    let len = menu.results.candidates.len();
                    if len > 0 {
                        menu.selected =
                            (menu.selected + if raw_key == "down" { 1 } else { len - 1 }) % len;
                    }
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                "escape" => {
                    self.dismiss_mention();
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                "enter" => {
                    self.commit_mention(cx);
                    cx.stop_propagation();
                    return;
                }
                _ => {}
            }
        }
        if !self.model.as_ref().is_some_and(EditorModel::composing)
            && let Some(menu) = &mut self.slash
            && menu.drawn()
            && !menu.items(i18n::current_locale(cx)).is_empty()
        {
            match raw_key {
                "up" | "down" => {
                    menu.step(raw_key == "down", i18n::current_locale(cx));
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                "escape" => {
                    self.slash_dismissed = Some(menu.start);
                    self.slash = None;
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                "enter" => {
                    self.slash_commit(cx);
                    cx.stop_propagation();
                    return;
                }
                _ => {}
            }
        }
        if self.model.as_ref().is_some_and(EditorModel::composing) {
            if raw_key == "escape" {
                let model = self.model.as_mut().expect("model");
                let before = model.revision;
                model.cancel_composition();
                self.edited(before, Ok(()), cx);
                cx.stop_propagation();
            }
            return;
        }
        if composing_key && raw_key == "escape" {
            cx.stop_propagation();
            return;
        }
        if event.prefer_character_input {
            return;
        }
        if raw_key == "menu" || raw_key == "f10" && modifiers == gpui::Modifiers::shift() {
            self.open_text_menu_at_caret(window, cx);
            cx.stop_propagation();
            return;
        }

        if modifiers.secondary(cx) && !modifiers.alt {
            match raw_key {
                "c" | "x" if !modifiers.shift => {
                    self.copy(raw_key == "x", cx);
                    cx.stop_propagation();
                    return;
                }
                "v" => {
                    if let Some(item) = cx.read_from_clipboard() {
                        if let Some(text) = item.text() {
                            let metadata = if modifiers.shift {
                                None
                            } else {
                                item.metadata().cloned()
                            };
                            self.paste(text, metadata, !modifiers.shift, cx);
                        } else if let Some(gpui::ClipboardEntry::Image(image)) = item
                            .entries()
                            .iter()
                            .find(|entry| matches!(entry, gpui::ClipboardEntry::Image(_)))
                        {
                            self.paste_image(image.clone(), cx);
                            cx.notify();
                        }
                    }
                    cx.stop_propagation();
                    return;
                }
                _ => {}
            }
        }

        let plain = !modifiers.shift && !modifiers.control && !modifiers.alt && !modifiers.platform;
        if self.title.is_none() && plain && raw_key == "up" {
            let at_top = self.model.as_ref().is_some_and(|model| {
                let head = model.normalize_endpoint(model.selection.head, false);
                if !model.is_in_first_block() {
                    return false;
                }
                self.layout_for(head)
                    .is_none_or(|layout| layout.is_on_first_visual_row(head, self.wrap_end))
            });
            if at_top {
                let pixel_x = self
                    .model
                    .as_ref()
                    .and_then(|model| {
                        let head = model.normalize_endpoint(model.selection.head, false);
                        self.layout_for(head)
                            .and_then(|layout| layout.visual_x_at(head, self.wrap_end))
                    })
                    .unwrap_or(px(0.));
                if crate::ui::input::focus_title_at_pixel_width(pixel_x, window, cx) {
                    cx.stop_propagation();
                    return;
                }
            }
        }

        if self.title.is_none() && plain && raw_key == "left" {
            let at_doc_start = self.model.as_ref().is_some_and(|model| {
                model.selection.is_empty() && model.selection.head == model.document.first_caret()
            });
            if at_doc_start && crate::ui::input::focus_title_at_end(window, cx) {
                cx.stop_propagation();
                return;
            }
        }

        if raw_key == "tab"
            && modifiers.shift
            && !modifiers.control
            && !modifiers.alt
            && !modifiers.platform
            && let Some(model) = &self.model
            && !model.is_in_table()
            && !model.is_in_list()
        {
            if self.title.is_none()
                && model.is_in_first_block()
                && crate::ui::input::focus_title_at_end(window, cx)
            {
                cx.stop_propagation();
                return;
            }
            if !self.shift_tab_leaves {
                cx.stop_propagation();
            }
            return;
        }

        let mac_ctrl =
            cfg!(target_os = "macos") && modifiers.control && !modifiers.platform && !modifiers.alt;
        if mac_ctrl && matches!(raw_key, "a" | "e") {
            let end = raw_key == "e";
            if let Some(model) = &mut self.model {
                let head = model.normalize_endpoint(model.selection.head, end);
                if let Ok(resolved) = model.document.resolve(head) {
                    let target = resolved.start
                        + if end {
                            resolved.node.children.units()
                        } else {
                            0
                        };
                    let anchor = if modifiers.shift {
                        model.selection.anchor
                    } else {
                        target
                    };
                    model.select(Selection {
                        anchor,
                        head: target,
                    });
                    self.wrap_end = false;
                    self.preferred_x = None;
                }
            }
            self.reveal_caret();
            cx.stop_propagation();
            cx.notify();
            return;
        }

        let document_boundary = (matches!(raw_key, "home" | "end")
            && (modifiers.control || modifiers.platform))
            || (cfg!(target_os = "macos")
                && modifiers.platform
                && matches!(raw_key, "up" | "down"));
        let key = if cfg!(target_os = "macos") && modifiers.platform {
            match raw_key {
                "left" | "up" => "home",
                "right" | "down" => "end",
                k => k,
            }
        } else {
            raw_key
        };

        let is_vertical = matches!(key, "up" | "down" | "pageup" | "pagedown")
            && !modifiers.alt
            && !document_boundary;
        if !is_vertical {
            self.preferred_x = None;
        }

        if modifiers.alt && !modifiers.secondary(cx) && matches!(raw_key, "up" | "down") {
            let up = raw_key == "up";
            if self.model.as_ref().is_some_and(EditorModel::is_in_list) {
                let model = self.model.as_mut().expect("model");
                let before = model.revision;
                let result = model.move_list_item(up).map(|_| ());
                self.edited(before, result, cx);
                self.reveal_caret();
            } else if !modifiers.shift {
                let first = self.first_movable();
                self.reorder(None, |model| model.move_text_block(up, first), cx);
            }
            cx.stop_propagation();
            return;
        }

        if raw_key == "enter"
            && modifiers.secondary(cx)
            && !modifiers.shift
            && !modifiers.alt
            && let Some(model) = &mut self.model
            && let Some(task) = model.task_at_caret()
        {
            if !event.is_held {
                let before = model.revision;
                let result = model.toggle_task(task);
                self.edited(before, result, cx);
            }
            cx.stop_propagation();
            return;
        }

        let supports_underline = self.supports_mark("underline");
        let Some(model) = &mut self.model else {
            return;
        };
        let before = model.revision;
        let result = match key {
            "b" if modifiers.secondary(cx) && !modifiers.shift && !modifiers.alt => {
                model.toggle_mark("bold")
            }
            "i" if modifiers.secondary(cx) && !modifiers.shift && !modifiers.alt => {
                model.toggle_mark("italic")
            }
            "u" if modifiers.secondary(cx) && !modifiers.shift && !modifiers.alt => {
                if supports_underline {
                    model.toggle_mark("underline")
                } else {
                    Ok(())
                }
            }
            "`" if modifiers.secondary(cx) && !modifiers.shift && !modifiers.alt => {
                model.toggle_mark("code")
            }
            "x" | "s" if modifiers.secondary(cx) && modifiers.shift && !modifiers.alt => {
                model.toggle_mark("strike")
            }
            "h" if modifiers.secondary(cx) && modifiers.shift && !modifiers.alt => {
                model.toggle_mark("highlight")
            }
            "7" if modifiers.secondary(cx) && modifiers.shift && !modifiers.alt => {
                model.toggle_list("orderedList")
            }
            "&" if modifiers.secondary(cx) && !modifiers.alt => model.toggle_list("orderedList"),
            "8" if modifiers.secondary(cx) && modifiers.shift && !modifiers.alt => {
                model.toggle_list("bulletList")
            }
            "*" if modifiers.secondary(cx) && !modifiers.alt => model.toggle_list("bulletList"),
            "9" if modifiers.secondary(cx) && modifiers.shift && !modifiers.alt => {
                model.toggle_list("taskList")
            }
            "(" if modifiers.secondary(cx) && !modifiers.alt => model.toggle_list("taskList"),
            "b" if modifiers.secondary(cx) && modifiers.shift && !modifiers.alt => {
                model.toggle_blockquote()
            }
            "0" if modifiers.secondary(cx) && modifiers.alt => model.set_text(),
            "1" if modifiers.secondary(cx) && modifiers.alt => model.set_block("heading", Some(1)),
            "2" if modifiers.secondary(cx) && modifiers.alt => model.set_block("heading", Some(2)),
            "3" if modifiers.secondary(cx) && modifiers.alt => model.set_block("heading", Some(3)),
            "4" if modifiers.secondary(cx) && modifiers.alt => model.set_block("heading", Some(4)),
            "5" if modifiers.secondary(cx) && modifiers.alt => model.set_block("heading", Some(5)),
            "6" if modifiers.secondary(cx) && modifiers.alt => model.set_block("heading", Some(6)),
            "c" if modifiers.secondary(cx) && modifiers.alt => model.set_block("codeBlock", None),
            "z" if modifiers.secondary(cx) && modifiers.shift => model.redo(),
            "z" if modifiers.secondary(cx) => model.undo(),
            "y" if modifiers.secondary(cx) => model.redo(),
            "a" if modifiers.secondary(cx) => {
                model.select(Selection {
                    anchor: 0,
                    head: model.document.units(),
                });
                self.selected_image = None;
                self.wrap_end = false;
                Ok(())
            }
            "left" | "right" if modifiers.alt || modifiers.control => {
                self.wrap_end = false;
                model.move_word(key == "right", modifiers.shift)
            }
            "left" | "right" => {
                self.wrap_end = false;
                model.move_grapheme(key == "right", modifiers.shift)
            }
            "up" | "down" | "pageup" | "pagedown" => {
                let forward = matches!(key, "down" | "pagedown");
                let page = matches!(key, "pageup" | "pagedown");
                let page_height = self
                    .viewport
                    .map(|viewport| viewport.size.height)
                    .unwrap_or(px(480.));
                let rows = if page {
                    (f32::from(page_height) / 24.).round().max(1.) as usize
                } else {
                    1
                };
                let head = model.normalize_endpoint(
                    model.selection.head,
                    model.selection.head >= model.document.units(),
                );
                let anchor = if modifiers.shift {
                    model.selection.anchor
                } else {
                    head
                };
                let current_layout = self.layouts.values().find(|layout| {
                    let row_start = layout.block_start + layout.row.start;
                    let row_end = layout.block_start + layout.row.position(layout.row.text.len());
                    (row_start..=row_end).contains(&head)
                });
                let caret =
                    current_layout.and_then(|layout| layout.caret_bounds(head, self.wrap_end));
                let target_x = *self
                    .preferred_x
                    .get_or_insert_with(|| caret.map_or(px(0.), |c| c.left()));

                let mut moved = None;
                if !page
                    && let Some(layout) = current_layout
                    && let Some(next) =
                        layout.step_visual_row(head, self.wrap_end, forward, target_x)
                {
                    moved = Some(next);
                }
                if moved.is_none()
                    && let Some(caret) = caret
                {
                    let step = if page { page_height } else { caret.size.height };
                    if page {
                        let target_y = caret.center().y + step * if forward { 1. } else { -1. };
                        let target_point = gpui::point(target_x, target_y);
                        if let Some(layout) = self
                            .layouts
                            .values()
                            .find(|l| l.layout.bounds().contains(&target_point))
                        {
                            moved = Some(layout.position_with_affinity(target_point));
                        }
                    } else if let Some(current_bounds) = current_layout.map(|l| l.layout.bounds()) {
                        let neighbor = if forward {
                            self.layouts
                                .values()
                                .filter(|l| {
                                    l.layout.bounds().top() >= current_bounds.bottom() - px(1.)
                                })
                                .min_by(|a, b| {
                                    f32::from(a.layout.bounds().top())
                                        .total_cmp(&f32::from(b.layout.bounds().top()))
                                })
                        } else {
                            self.layouts
                                .values()
                                .filter(|l| {
                                    l.layout.bounds().bottom() <= current_bounds.top() + px(1.)
                                })
                                .max_by(|a, b| {
                                    f32::from(a.layout.bounds().bottom())
                                        .total_cmp(&f32::from(b.layout.bounds().bottom()))
                                })
                        };
                        if let Some(layout) = neighbor {
                            let b = layout.layout.bounds();
                            let lh = layout.layout.line_height();
                            let sample_y = if forward {
                                b.top() + lh / 2.
                            } else {
                                layout.last_text_row_center().max(b.top())
                            };
                            moved = Some(
                                layout.position_with_affinity(gpui::point(target_x, sample_y)),
                            );
                        }
                    }
                }
                if let Some((position, wrap_end)) = moved {
                    model.select(Selection {
                        anchor: if modifiers.shift { anchor } else { position },
                        head: position,
                    });
                    self.wrap_end = wrap_end;
                    Ok(())
                } else {
                    self.wrap_end = false;
                    model.move_vertical_blocks(forward, rows, modifiers.shift)
                }
            }
            "home" | "end" if document_boundary => {
                let end = key == "end";
                let anchor = if modifiers.shift {
                    model.normalize_endpoint(
                        model.selection.anchor,
                        model.selection.anchor >= model.document.units(),
                    )
                } else {
                    model.document.edge_caret(end)
                };
                let head = model.document.edge_caret(end);
                model.select(Selection { anchor, head });
                self.wrap_end = false;
                Ok(())
            }
            "home" | "end" => {
                let end = key == "end";
                let head = model.normalize_endpoint(
                    model.selection.head,
                    model.selection.head >= model.document.units(),
                );
                let anchor = if modifiers.shift {
                    model.selection.anchor
                } else {
                    head
                };
                model.document.resolve(head).map(|resolved| {
                    let (position, wrap_end) = self
                        .layouts
                        .values()
                        .find_map(|layout| layout.visual_line_boundary(head, self.wrap_end, end))
                        .unwrap_or((
                            resolved.start
                                + if end {
                                    resolved.node.children.units()
                                } else {
                                    0
                                },
                            false,
                        ));
                    model.select(Selection {
                        anchor: if modifiers.shift { anchor } else { position },
                        head: position,
                    });
                    self.wrap_end = wrap_end;
                })
            }
            "h" if mac_ctrl => model.backspace_smart(false),
            "d" if mac_ctrl => model.delete(true),
            "d" if cfg!(target_os = "macos") && modifiers.alt && !modifiers.platform => {
                model.delete_word(true)
            }
            "backspace" | "delete" if cfg!(target_os = "macos") && modifiers.platform => {
                if !model.selection.is_empty() {
                    model.replace(model.selection.range(), "")
                } else {
                    let forward = key == "delete";
                    let head = model.normalize_endpoint(model.selection.head, forward);
                    let target = self
                        .layouts
                        .values()
                        .find_map(|layout| {
                            layout.visual_line_boundary(head, self.wrap_end, forward)
                        })
                        .map(|(pos, _)| pos)
                        .or_else(|| {
                            model.document.resolve(head).ok().map(|res| {
                                res.start
                                    + if forward {
                                        res.node.children.units()
                                    } else {
                                        0
                                    }
                            })
                        })
                        .unwrap_or(head);
                    let range = head.min(target)..head.max(target);
                    if range.is_empty() {
                        if forward {
                            model.delete(true)
                        } else {
                            model.backspace_smart(false)
                        }
                    } else {
                        model.replace(range, "")
                    }
                }
            }
            "backspace" | "delete" if modifiers.alt || modifiers.control => {
                model.delete_word(key == "delete")
            }
            "backspace" => {
                let allow_undo_rule =
                    !modifiers.shift && !modifiers.alt && !modifiers.control && !modifiers.platform;
                model.backspace_smart(allow_undo_rule)
            }
            "delete" => model.delete(true),
            "enter" if !modifiers.shift => {
                self.wrap_end = false;
                model.split_block()
            }
            "enter" => {
                self.wrap_end = false;
                model.insert_inline_atom("hardBreak", Default::default())
            }
            "tab" => {
                if model.is_in_table() {
                    model.table_move(!modifiers.shift)
                } else if model.is_in_list() {
                    let result = model.indent_list(modifiers.shift);
                    if result.is_err()
                        && self.shift_tab_leaves
                        && modifiers == gpui::Modifiers::shift()
                    {
                        return;
                    }
                    result
                } else if !modifiers.control
                    && !modifiers.alt
                    && !modifiers.platform
                    && self.focus_entry_attachment_backup(!modifiers.shift, window, cx)
                {
                    cx.stop_propagation();
                    return;
                } else {
                    Ok(())
                }
            }
            "escape" => {
                self.init.return_focus.focus(window, cx);
                return;
            }
            _ => return,
        };
        self.edited(before, result, cx);
        self.reveal_caret();
        self.update_slash();
        self.update_mention(cx);
        cx.stop_propagation();
    }
}

impl EditorPane {
    pub(super) fn replace_text(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        self.insert_text(range, cx, |model, range| model.type_text(range, text))
    }

    fn insert_text(
        &mut self,
        range: Option<Range<usize>>,
        cx: &mut Context<Self>,
        insert: impl FnOnce(&mut EditorModel, Range<usize>) -> EditResult<()>,
    ) -> bool {
        if self.link_input.is_some() || self.is_place_lost() {
            return false;
        }
        self.close_text_menu();
        self.selected_image = None;
        self.wrap_end = false;
        self.preferred_x = None;
        let Some(model) = &mut self.model else {
            self.miss_gesture();
            return false;
        };
        let before = model.revision;
        let range = range
            .or_else(|| model.marked_range())
            .unwrap_or_else(|| model.selection.range());
        let result = insert(model, range);
        let accepted = result.is_ok();
        if accepted {
            model.commit_composition();
        }
        self.edited(before, result, cx);
        self.update_slash();
        self.update_mention(cx);
        accepted
    }

    pub(super) fn finish_composition(&mut self, cx: &mut Context<Self>) {
        Caret::reset_entity(&self.caret, cx);
        let (model_read_only, revision, document) = {
            let Some(model) = &mut self.model else {
                return;
            };
            let composing = model.composing();
            model.commit_composition();
            if !composing {
                return;
            }
            (model.read_only, model.revision, model.document.clone())
        };
        if self.is_remotely_deleted() || self.read_only || model_read_only {
            if self.is_dirty() {
                self.pending_composition_publish = true;
                if matches!(self.backend(), super::pane::EditorBackend::LocalJournal)
                    && self.journal.is_some()
                {
                    self.record_share_source_edit(cx);
                }
            }
            cx.notify();
            return;
        }
        self.pending_composition_publish = false;
        if self.is_dirty() {
            match self.backend() {
                super::pane::EditorBackend::LocalJournal => {
                    if let Some(journal) = &self.journal {
                        self.record_share_source_edit(cx);
                        journal.publish(revision, document);
                    }
                }
                super::pane::EditorBackend::External => {
                    self.emit_external_change(revision, cx);
                }
            }
        }
        cx.notify();
    }
}

impl EntityInputHandler for EditorPane {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        actual: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let text = clipboard::text_for_range(&self.model.as_ref()?.document, range.clone()).ok()?;
        *actual = Some(range);
        Some(text)
    }
    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let selection = self.model.as_ref()?.selection;
        Some(UTF16Selection {
            range: selection.range(),
            reversed: selection.head < selection.anchor,
        })
    }
    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.model.as_ref()?.marked_range()
    }
    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.finish_composition(cx);
    }
    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let now = cx.background_executor().now();
        if self.text_menu.is_none()
            && self.insert_text(range, cx, |model, range| {
                model.type_text_at(range, text, now)
            })
        {
            cx.emit(EditorEvent::Typed);
        }
    }
    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        selected: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.link_input.is_some() || self.text_menu.is_some() || self.is_place_lost() {
            return;
        }
        self.selected_image = None;
        self.wrap_end = false;
        self.preferred_x = None;
        let Some(model) = &mut self.model else {
            self.miss_gesture();
            return;
        };
        let before = model.revision;
        let end = text.encode_utf16().count();
        let result = model.compose(range, text, selected.unwrap_or(end..end));
        if result.is_ok() && model.revision == before && !model.composing() {
            return;
        }
        self.edited(before, result, cx);
        self.typed(Some(before), cx);
        if self.mention.is_none() {
            self.update_slash();
        }
    }
    fn bounds_for_range(
        &mut self,
        range: Range<usize>,
        _: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let wrap_end = self.wrap_end
            && range.is_empty()
            && self
                .model
                .as_ref()
                .is_some_and(|model| model.selection.head == range.start);
        self.layouts.values().find_map(|layout| {
            if wrap_end {
                layout.caret_bounds(range.start, true)
            } else {
                layout.bounds_for(range.clone())
            }
        })
    }
    fn character_index_for_point(
        &mut self,
        position: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        self.hit(position)
    }
}
