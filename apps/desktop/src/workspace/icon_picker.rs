use std::sync::{Arc, OnceLock};

use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FocusHandle, Focusable, KeyDownEvent,
    KeyUpEvent, Render, Role, ScrollHandle, SharedString, Subscription, Window, div, img,
    prelude::*, px, rgb,
};

use super::{
    catalog_icons::{EMOJI, TEMPLATE_ICONS},
    resource_list::{Glyph, icon, scroll_into_view},
};
use crate::ui::{
    a11y::Accessible,
    components::floating,
    input::{InputEvent, TextInput},
    theme::{Theme, radius, theme},
};

const COLORS: [u32; 9] = [
    0x9ca3af, 0x94a3b8, 0x5b67d8, 0x25b5c9, 0x4ab883, 0xf2bd00, 0xef923d, 0xc99b92, 0xf05257,
];

const FREQUENT: [&str; 22] = [
    "ok_hand",
    "heart",
    "white_check_mark",
    "+1",
    "pray",
    "joy",
    "eyes",
    "slightly_smiling_face",
    "grinning",
    "smile",
    "thinking_face",
    "sweat_smile",
    "warning",
    "confused",
    "x",
    "raised_hands",
    "tada",
    "wink",
    "blush",
    "shrug",
    "wave",
    "question",
];

const CATEGORIES: [(&str, &str); 8] = [
    ("people", "Smileys & People"),
    ("nature", "Animals & Nature"),
    ("foods", "Food & Drink"),
    ("activity", "Activity"),
    ("places", "Travel & Places"),
    ("objects", "Objects"),
    ("symbols", "Symbols"),
    ("flags", "Flags"),
];

struct Emoji {
    category: &'static str,
    id: &'static str,
    native: &'static str,
    name: &'static str,
    search: &'static str,
}

#[derive(Clone, Copy)]
enum Choice {
    Icon(&'static str, &'static str),
    Emoji(&'static Emoji),
}

const COLUMNS: usize = 12;

fn emoji() -> &'static [Emoji] {
    static TABLE: OnceLock<Vec<Emoji>> = OnceLock::new();
    TABLE.get_or_init(|| {
        EMOJI
            .lines()
            .filter_map(|line| {
                let mut fields = line.split('\t');
                Some(Emoji {
                    category: fields.next()?,
                    id: fields.next()?,
                    native: fields.next()?,
                    name: fields.next()?,
                    search: fields.next()?,
                })
            })
            .collect()
    })
}

pub enum IconPickerEvent {
    Changed { icon: Glyph, close: bool },
}

impl EventEmitter<IconPickerEvent> for IconPicker {}

pub struct IconPicker {
    emojis: bool,
    color: u32,
    last_icon: Arc<str>,
    selected: Glyph,
    icon_search: Entity<TextInput>,
    emoji_search: Entity<TextInput>,
    hex: Option<Entity<TextInput>>,
    focus: FocusHandle,
    results: FocusHandle,
    highlighted: usize,
    enter_pressed: bool,
    reveal: bool,
    scroll: ScrollHandle,
    recent: Vec<&'static str>,
    _subscriptions: Vec<Subscription>,
}

impl IconPicker {
    pub fn new(selected: Glyph, cx: &mut Context<Self>) -> Self {
        let icon_placeholder = crate::i18n::t("Search icons...", cx);
        let emoji_placeholder = crate::i18n::t("Search emoji...", cx);
        let search = |placeholder: &'static str, cx: &mut Context<Self>| {
            let input = cx.new(|cx| TextInput::new(placeholder, cx).inline().label(placeholder));
            input.focus_handle(cx).tab_stop(true);
            input
        };
        let icon_search = search(icon_placeholder, cx);
        let emoji_search = search(emoji_placeholder, cx);
        let subscriptions = [&icon_search, &emoji_search]
            .map(|input| {
                cx.subscribe(input, |this, _, event, cx| {
                    if matches!(event, InputEvent::Changed) {
                        this.reset_results();
                    }
                    cx.notify();
                })
            })
            .into();
        let (color, last_icon) = match &selected {
            Glyph::Icon { key, color } => (*color, key.clone()),
            Glyph::Emoji(_) => (0x9ca3af, "notebook-tabs".into()),
        };
        Self {
            emojis: matches!(selected, Glyph::Emoji(_)),
            color,
            last_icon,
            selected,
            icon_search,
            emoji_search,
            hex: None,
            focus: cx.focus_handle(),
            results: cx.focus_handle().tab_stop(true),
            highlighted: 0,
            enter_pressed: false,
            reveal: false,
            scroll: ScrollHandle::new(),
            recent: Vec::new(),
            _subscriptions: subscriptions,
        }
    }

    pub fn focus_search(&self, window: &mut Window, cx: &mut Context<Self>) {
        let search = if self.emojis {
            &self.emoji_search
        } else {
            &self.icon_search
        };
        search.focus_handle(cx).focus(window, cx);
    }

    pub fn composing(&self, window: &Window, cx: &App) -> bool {
        [&self.icon_search, &self.emoji_search]
            .into_iter()
            .chain(&self.hex)
            .any(|input| {
                input.focus_handle(cx).is_focused(window) && input.read(cx).buffer.marked.is_some()
            })
    }

    fn change(&mut self, icon: Glyph, close: bool, cx: &mut Context<Self>) {
        self.selected = icon.clone();
        cx.emit(IconPickerEvent::Changed { icon, close });
        cx.notify();
    }

    fn icons(&self, cx: &App) -> Vec<&'static (&'static str, &'static str)> {
        let query = self.icon_search.read(cx).buffer.text.trim().to_lowercase();
        TEMPLATE_ICONS
            .iter()
            .filter(|(key, _)| query.is_empty() || key.replace('-', " ").contains(&query))
            .collect()
    }

    fn emoji_sections(&self, cx: &App) -> Vec<(&'static str, Vec<&'static Emoji>)> {
        let query = self.emoji_search.read(cx).buffer.text.trim().to_lowercase();
        let table = emoji();
        let mut sections = Vec::new();
        if query.is_empty() {
            let mut ids = self.recent.clone();
            for id in FREQUENT {
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
            let frequent = ids
                .into_iter()
                .filter_map(|id| table.iter().find(|emoji| emoji.id == id))
                .collect::<Vec<_>>();
            sections.push(("Frequently used", frequent));
        }
        for (category, label) in CATEGORIES {
            let items = table
                .iter()
                .filter(|emoji| {
                    emoji.category == category
                        && (query.is_empty() || emoji.search.contains(&query))
                })
                .collect::<Vec<_>>();
            if !items.is_empty() {
                sections.push((label, items));
            }
        }
        sections
    }

    fn choose(&mut self, choice: Choice, cx: &mut Context<Self>) {
        let glyph = match choice {
            Choice::Icon(key, _) => {
                self.last_icon = key.into();
                Glyph::Icon {
                    key: key.into(),
                    color: self.color,
                }
            }
            Choice::Emoji(emoji) => {
                self.recent.retain(|recent| *recent != emoji.id);
                self.recent.insert(0, emoji.id);
                self.recent.truncate(24);
                Glyph::Emoji(emoji.native.into())
            }
        };
        self.change(glyph, true, cx);
    }

    fn choices(&self, cx: &App) -> Vec<Vec<Choice>> {
        if self.emojis {
            self.emoji_sections(cx)
                .into_iter()
                .map(|(_, items)| items.into_iter().map(Choice::Emoji).collect())
                .collect()
        } else {
            let icons = self.icons(cx).into_iter();
            vec![icons.map(|(key, name)| Choice::Icon(key, name)).collect()]
        }
    }

    fn enter_results(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.key == "down" && !event.keystroke.modifiers.modified() {
            self.results.focus(window, cx);
            self.highlight(0, cx);
        }
    }

    fn results_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.enter_pressed = false;
        if event.keystroke.modifiers.modified() {
            return;
        }
        let sections = self.choices(cx);
        let choices = sections.concat();
        let rows = sections
            .iter()
            .flat_map(|section| section.chunks(COLUMNS))
            .scan(0, |start, row| {
                let range = *start..*start + row.len();
                *start = range.end;
                Some(range)
            })
            .collect::<Vec<_>>();
        let current = self.highlighted;
        let row = rows
            .iter()
            .position(|row| row.contains(&current))
            .unwrap_or_default();
        let in_row = |target: usize| {
            let target = rows.get(target)?;
            Some((target.start + current - rows[row].start).min(target.end - 1))
        };
        match event.keystroke.key.as_str() {
            "up" if row == 0 => {
                self.focus_search(window, cx);
                cx.stop_propagation();
            }
            "up" => self.highlight(in_row(row - 1).unwrap_or(current), cx),
            "down" => self.highlight(in_row(row + 1).unwrap_or(current), cx),
            "left" => self.highlight(current.saturating_sub(1), cx),
            "right" if current + 1 < choices.len() => self.highlight(current + 1, cx),
            "enter" => {
                cx.stop_propagation();
                self.enter_pressed = true;
            }
            _ => {}
        }
    }

    fn results_key_up(&mut self, event: &KeyUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.key == "enter"
            && std::mem::take(&mut self.enter_pressed)
            && let Some(choice) = self.choices(cx).concat().get(self.highlighted)
        {
            self.choose(*choice, cx);
        }
    }

    fn reset_results(&mut self) {
        self.highlighted = 0;
        self.scroll.set_offset(gpui::Point::default());
    }

    fn highlight(&mut self, index: usize, cx: &mut Context<Self>) {
        self.highlighted = index;
        self.reveal = true;
        cx.stop_propagation();
        cx.notify();
    }

    fn cell(
        &self,
        index: usize,
        choice: Choice,
        colors: Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let highlighted = self.highlighted == index && self.results.is_focused(window);
        let (label, selected, glyph) = match choice {
            Choice::Icon(key, name) => (
                key.replace('-', " "),
                matches!(&self.selected, Glyph::Icon { key: current, .. } if **current == *key),
                icon(name, 18., rgb(self.color).into()).into_any_element(),
            ),
            Choice::Emoji(emoji) => (
                emoji.name.into(),
                matches!(&self.selected, Glyph::Emoji(current) if **current == *emoji.native),
                emoji.native.into_any_element(),
            ),
        };
        let view = cx.weak_entity();
        div()
            .id(("choice", index))
            .a11y_option(label, selected)
            .relative()
            .size(px(28.))
            .rounded(radius::FULL)
            .flex()
            .items_center()
            .justify_center()
            .text_lg()
            .cursor_pointer()
            .border_1()
            .border_color(gpui::transparent_black())
            .when(selected, |view| view.bg(colors.accent))
            .hover(|style| style.bg(colors.accent))
            .when(highlighted, |cell| {
                cell.bg(colors.accent)
                    .border_color(colors.ring)
                    .aria_active_descendant()
            })
            .when(highlighted && self.reveal, |cell| {
                cell.child(scroll_into_view(self.scroll.clone(), move |cx| {
                    let _ = view.update(cx, |this, cx| {
                        this.reveal = false;
                        cx.notify();
                    });
                }))
            })
            .on_click(cx.listener(move |this, _, _, cx| this.choose(choice, cx)))
            .child(glyph)
    }

    fn select_color(&mut self, color: u32, cx: &mut Context<Self>) {
        self.color = color;
        let icon = Glyph::Icon {
            key: self.last_icon.clone(),
            color,
        };
        self.change(icon, false, cx);
    }

    fn toggle_custom(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.hex.take().is_some() {
            cx.notify();
            return;
        }
        let color = self.color;
        let hex = cx.new(|cx| {
            let mut input = TextInput::new("", cx).inline().label("HEX");
            input.set_text(format!("#{color:06X}"), cx);
            input
        });
        self._subscriptions
            .push(cx.subscribe(&hex, |this, input, event, cx| {
                if matches!(event, InputEvent::Changed) {
                    let text = input.read(cx).buffer.text.clone();
                    let digits = text.trim().trim_start_matches('#');
                    if digits.len() == 6
                        && let Ok(color) = u32::from_str_radix(digits, 16)
                    {
                        this.select_color(color, cx);
                    }
                }
            }));
        hex.focus_handle(cx).tab_stop(true).focus(window, cx);
        self.hex = Some(hex);
        cx.notify();
    }

    fn search_field(input: &Entity<TextInput>, colors: Theme, cx: &mut Context<Self>) -> gpui::Div {
        let has_text = !input.read(cx).buffer.text.is_empty();
        let clear = input.clone();
        let label = crate::i18n::t_resolved("Clear search", cx);
        div()
            .capture_key_down(cx.listener(Self::enter_results))
            .h(px(48.))
            .px_4()
            .flex()
            .items_center()
            .gap_2()
            .border_b_1()
            .border_color(colors.border)
            .child(icon("Search01Icon", 16., colors.muted_foreground))
            .child(div().flex_1().min_w_0().text_sm().child(input.clone()))
            .when(has_text, |row| {
                row.child(
                    div()
                        .id("picker-clear")
                        .a11y_button(label.text)
                        .a11y_language(label.locale)
                        .tab_index(0)
                        .focus_visible(|style| style.bg(colors.accent))
                        .p_1()
                        .rounded(radius::FULL)
                        .cursor_pointer()
                        .hover(|style| style.bg(colors.accent))
                        .on_click(cx.listener(move |_, _, window, cx| {
                            clear.update(cx, |input, cx| input.set_text(String::new(), cx));
                            clear.focus_handle(cx).focus(window, cx);
                        }))
                        .child(icon("XIcon", 14., colors.muted_foreground)),
                )
            })
    }

    fn render_icons(&self, colors: Theme, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let icons = self.icons(cx);
        let none = icons.is_empty();
        let color = self.color;
        let custom = crate::i18n::t_resolved("Choose custom color", cx);
        div()
            .child(
                div()
                    .px_4()
                    .py_3()
                    .border_b_1()
                    .border_color(colors.border)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .children(COLORS.iter().map(|swatch| {
                                let swatch = *swatch;
                                div()
                                    .id(SharedString::from(format!("color-{swatch:06x}")))
                                    .a11y_radio(format!("#{swatch:06X}"), color == swatch)
                                    .tab_index(0)
                                    .border_2()
                                    .border_color(gpui::transparent_black())
                                    .focus_visible(|style| style.border_color(colors.ring))
                                    .size(px(28.))
                                    .rounded(radius::FULL)
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .bg(rgb(swatch))
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.hex = None;
                                        this.select_color(swatch, cx);
                                    }))
                                    .when(color == swatch, |view| {
                                        view.child(icon("CheckIcon", 16., rgb(0xffffff).into()))
                                    })
                            }))
                            .child(div().w(px(1.)).h(px(28.)).bg(colors.border))
                            .child(
                                div()
                                    .id("custom-color")
                                    .a11y_button(custom.text)
                                    .a11y_language(custom.locale)
                                    .aria_expanded(self.hex.is_some())
                                    .tab_index(0)
                                    .focus_visible(|style| {
                                        style.border_2().border_color(colors.ring)
                                    })
                                    .size(px(28.))
                                    .rounded(radius::FULL)
                                    .overflow_hidden()
                                    .cursor_pointer()
                                    .when(self.hex.is_some(), |view| {
                                        view.border_2().border_color(colors.primary)
                                    })
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.toggle_custom(window, cx)
                                    }))
                                    .child(img("catalog/ColorWheel.svg").size_full()),
                            ),
                    )
                    .when_some(self.hex.clone(), |view, hex| {
                        view.child(
                            div()
                                .mt_3()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(div().size(px(24.)).rounded(radius::FULL).bg(rgb(color)))
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(crate::ui::theme::MEDIUM)
                                        .text_color(colors.muted_foreground)
                                        .child("HEX"),
                                )
                                .child(div().flex_1().min_w_0().text_sm().child(hex)),
                        )
                    }),
            )
            .child(Self::search_field(&self.icon_search, colors, cx))
            .child(
                div()
                    .id("picker-icons")
                    .a11y_group(Role::ListBox, crate::i18n::t("Icons", cx))
                    .track_focus(&self.results)
                    .on_key_down(cx.listener(Self::results_key))
                    .on_key_up(cx.listener(Self::results_key_up))
                    .track_scroll(&self.scroll)
                    .max_h(px(360.))
                    .overflow_y_scroll()
                    .p_3()
                    .child(div().grid().grid_cols(COLUMNS as u16).gap_1().children(
                        icons.into_iter().enumerate().map(|(index, (key, name))| {
                            self.cell(index, Choice::Icon(key, name), colors, window, cx)
                        }),
                    ))
                    .when(none, |view| {
                        view.child(empty(crate::i18n::t("No icons found", cx), colors))
                    }),
            )
            .into_any_element()
    }

    fn render_emojis(&self, colors: Theme, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let sections = self.emoji_sections(cx);
        let found = sections
            .iter()
            .any(|(label, _)| *label != "Frequently used");
        let mut index = 0;
        div()
            .child(Self::search_field(&self.emoji_search, colors, cx))
            .child(
                div()
                    .id("picker-emoji")
                    .a11y_group(Role::ListBox, crate::i18n::t("Emojis", cx))
                    .track_focus(&self.results)
                    .on_key_down(cx.listener(Self::results_key))
                    .on_key_up(cx.listener(Self::results_key_up))
                    .track_scroll(&self.scroll)
                    .max_h(px(480.))
                    .overflow_y_scroll()
                    .px_4()
                    .py_3()
                    .children(
                        sections
                            .into_iter()
                            .enumerate()
                            .map(|(section, (label, items))| {
                                div()
                                    .when(section > 0, |view| view.mt_4())
                                    .child(
                                        div()
                                            .mb(px(6.))
                                            .text_sm()
                                            .line_height(px(20.))
                                            .font(crate::ui::theme::heading_font())
                                            .text_color(colors.muted_foreground)
                                            .child(crate::i18n::t(label, cx)),
                                    )
                                    .child(div().grid().grid_cols(COLUMNS as u16).gap_1().children(
                                        items.into_iter().map(|emoji| {
                                            index += 1;
                                            let choice = Choice::Emoji(emoji);
                                            self.cell(index - 1, choice, colors, window, cx)
                                        }),
                                    ))
                            }),
                    )
                    .when(!found, |view| {
                        view.child(empty(crate::i18n::t("No emoji found", cx), colors))
                    }),
            )
            .into_any_element()
    }
}

fn empty(message: &'static str, colors: Theme) -> gpui::Div {
    div()
        .py_8()
        .text_center()
        .text_sm()
        .text_color(colors.muted_foreground)
        .child(message)
}

impl Focusable for IconPicker {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for IconPicker {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = theme(window);
        let tab = |label: &'static str, emojis: bool, active: bool, cx: &mut Context<Self>| {
            div()
                .id(label)
                .a11y_tab(crate::i18n::t(label, cx), active)
                .tab_index(0)
                .focus_visible(|style| style.bg(colors.accent))
                .relative()
                .h_full()
                .pt_1()
                .flex()
                .items_center()
                .text_sm()
                .font_weight(crate::ui::theme::MEDIUM)
                .cursor_pointer()
                .text_color(if active {
                    colors.foreground
                } else {
                    colors.muted_foreground
                })
                .hover(|style| style.text_color(colors.foreground))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.emojis = emojis;
                    this.reset_results();
                    cx.notify();
                }))
                .child(crate::i18n::t(label, cx))
                .when(active, |view| {
                    view.child(
                        div()
                            .absolute()
                            .bottom_0()
                            .left_0()
                            .right_0()
                            .h(px(2.))
                            .bg(colors.primary),
                    )
                })
        };
        let content = if self.emojis {
            self.render_emojis(colors, window, cx)
        } else {
            self.render_icons(colors, window, cx)
        };
        floating::ring(colors)
            .track_focus(&self.focus)
            .w(px(420.))
            .child(
                floating::panel(colors)
                    .overflow_hidden()
                    .child(
                        div()
                            .h(px(48.))
                            .px_4()
                            .flex()
                            .items_end()
                            .gap_6()
                            .border_b_1()
                            .border_color(colors.border)
                            .id("picker-tabs")
                            .role(Role::TabList)
                            .child(tab("Icons", false, !self.emojis, cx))
                            .child(tab("Emojis", true, self.emojis, cx)),
                    )
                    .child(content),
            )
    }
}
