use std::sync::Arc;

use desktop_runtime::{CancellationToken, Result, RuntimeHandle};
use gpui::{
    Context, Entity, EventEmitter, KeyDownEvent, Pixels, Render, ScrollHandle, SharedString,
    Subscription, Window, div, prelude::*, px,
};

use super::{
    calendar_rules::SeriesRules,
    mutations::failure,
    templates::{self, Library, Template},
};
use crate::ui::{
    a11y::Accessible,
    components::floating,
    input::{InputEvent, TextInput},
    theme::{Theme, radius, theme},
};

const LIST_PADDING: Pixels = px(8.);
const ICON_GAP: Pixels = px(8.);
const INLINE_ICON_INSET: Pixels = px(11.);
const INLINE_ICON_GAP: Pixels = px(7.);

pub fn resolve_series_template<'a>(
    rules: &SeriesRules,
    library: &'a Library,
    series: &str,
) -> Option<&'a Template> {
    let template_id = rules.template(series)?;
    library
        .templates
        .iter()
        .find(|template| &template.id == template_id)
}

pub fn load(runtime: &RuntimeHandle) -> Result<desktop_runtime::Reply<Arc<Library>>> {
    runtime.read(CancellationToken::new(), |services| async move {
        let rows = services
            .executor
            .execute(templates::LIBRARY_SQL.into(), vec![])
            .await
            .map_err(failure)?;
        Ok(Arc::new(templates::decode_library(&rows)))
    })
}

pub enum SeriesTemplatePickerEvent {
    Choose(Option<Arc<str>>),
    SeeAll,
    Dismiss,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Row {
    DefaultAuto,
    Template(Arc<str>),
}

pub struct SeriesTemplatePicker {
    runtime: RuntimeHandle,
    search: Entity<TextInput>,
    library: Arc<Library>,
    loaded: bool,
    current: Option<Arc<str>>,
    highlighted: Option<Row>,
    error: Option<String>,
    radius: Pixels,
    inline: bool,
    list: ScrollHandle,
    _search: Subscription,
    _locale_subscription: Subscription,
}

impl EventEmitter<SeriesTemplatePickerEvent> for SeriesTemplatePicker {}

impl SeriesTemplatePicker {
    pub fn new(runtime: RuntimeHandle, radius: Pixels, cx: &mut Context<Self>) -> Self {
        let placeholder = crate::i18n::t("Search templates...", cx);
        let search = cx.new(|cx| TextInput::new(placeholder, cx).inline());
        let subscription = cx.subscribe(&search, |this, _, event, cx| {
            if let InputEvent::Submitted = event {
                if let Some(row) = this.selected(cx) {
                    this.choose(row, cx);
                }
            } else {
                cx.notify();
            }
        });
        let locale_subscription = cx.observe_global::<crate::i18n::LocaleState>(|this, cx| {
            let placeholder = crate::i18n::t("Search templates...", cx);
            this.search.update(cx, |input, cx| {
                input.set_placeholder(placeholder);
                cx.notify();
            });
            cx.notify();
        });
        Self {
            runtime,
            search,
            library: Arc::default(),
            loaded: false,
            current: None,
            highlighted: None,
            error: None,
            radius,
            inline: false,
            list: ScrollHandle::new(),
            _search: subscription,
            _locale_subscription: locale_subscription,
        }
    }

    pub fn inline(mut self) -> Self {
        self.inline = true;
        self
    }

    pub fn open(
        &mut self,
        current: Option<Arc<str>>,
        cached: Option<Arc<Library>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.highlighted = None;
        self.current = current;
        self.error = None;
        if let Some(library) = cached {
            self.library = library;
            self.loaded = true;
        }
        self.search
            .update(cx, |input, cx| input.set_text(String::new(), cx));
        cx.focus_view(&self.search, window);
        let reply = load(&self.runtime);
        cx.spawn(async move |this, cx| {
            let result = async { reply?.receive().await }.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(library) => {
                        this.library = library;
                        this.loaded = true;
                    }
                    Err(error) => this.error = Some(format!("Could not load templates: {error}")),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn active_template_id(&self) -> Option<&Arc<str>> {
        let id = self.current.as_ref()?;
        self.library
            .templates
            .iter()
            .any(|template| &template.id == id)
            .then_some(id)
    }

    fn rows(&self, cx: &gpui::App) -> Vec<Row> {
        let typed = self.search.read(cx).buffer.text.trim();
        let query = typed.to_lowercase();
        let default_label = crate::i18n::t("Default (Auto)", cx);
        let mut rows = Vec::new();
        if matches_default(typed, default_label, crate::i18n::current_locale(cx)) {
            rows.push(Row::DefaultAuto);
        }
        let matches = |template: &Template| {
            query.is_empty()
                || [&template.title, &template.description, &template.category]
                    .iter()
                    .any(|text| text.to_lowercase().contains(&query))
                || template
                    .targets
                    .iter()
                    .any(|target| target.to_lowercase().contains(&query))
        };
        let mut favorites: Vec<&Template> = self
            .library
            .templates
            .iter()
            .filter(|template| template.pinned && matches(template))
            .collect();
        favorites.sort_by(|a, b| {
            a.pin_order
                .unwrap_or(i64::MAX)
                .cmp(&b.pin_order.unwrap_or(i64::MAX))
                .then_with(|| a.title.cmp(&b.title))
        });
        let mut others: Vec<&Template> = self
            .library
            .templates
            .iter()
            .filter(|template| !template.pinned && matches(template))
            .collect();
        others.sort_by_key(|template| template.title.to_lowercase());
        rows.extend(
            favorites
                .into_iter()
                .chain(others)
                .map(|template| Row::Template(template.id.clone())),
        );
        rows
    }

    fn selected(&self, cx: &gpui::App) -> Option<Row> {
        let rows = self.rows(cx);
        self.highlighted
            .clone()
            .filter(|row| rows.contains(row))
            .or_else(|| rows.first().cloned())
    }

    fn step(&mut self, forward: bool, cx: &mut Context<Self>) {
        let rows = self.rows(cx);
        let Some(selected) = self.selected(cx) else {
            return;
        };
        let index = rows.iter().position(|row| *row == selected).unwrap_or(0);
        let next = if forward {
            (index + 1).min(rows.len().saturating_sub(1))
        } else {
            index.saturating_sub(1)
        };
        self.highlighted = rows.get(next).cloned();
        self.list
            .scroll_to_item(next + usize::from(self.error.is_some()));
        cx.notify();
    }

    fn choose(&mut self, row: Row, cx: &mut Context<Self>) {
        let chosen = match row {
            Row::DefaultAuto => None,
            Row::Template(id) => Some(id),
        };
        cx.emit(SeriesTemplatePickerEvent::Choose(chosen));
    }

    fn key(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        match event.keystroke.key.as_str() {
            "up" => self.step(false, cx),
            "down" => self.step(true, cx),
            "escape" => return cx.emit(SeriesTemplatePickerEvent::Dismiss),
            _ => return,
        }
        cx.stop_propagation();
    }

    fn row(
        &self,
        row: &Row,
        selected: bool,
        active: Option<&Arc<str>>,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let (id, glyph, label, a11y_locale, favorite, checked) = match row {
            Row::DefaultAuto => {
                let resolved = crate::i18n::t_resolved("Default (Auto)", cx);
                (
                    SharedString::from("series-template-picker:auto"),
                    icon("editor/SparklesIcon.svg", 16., colors.muted_foreground)
                        .into_any_element(),
                    SharedString::new_static(resolved.text),
                    Some(resolved.locale),
                    false,
                    active.is_none(),
                )
            }
            Row::Template(template_id) => {
                let template = self
                    .library
                    .templates
                    .iter()
                    .find(|candidate| &candidate.id == template_id)?;
                let title = template.localized_display_title(cx);
                (
                    SharedString::from(format!("series-template-picker:{template_id}")),
                    template.icon.render(16.),
                    SharedString::from(title.to_owned()),
                    None,
                    template.pinned,
                    active.is_some_and(|current| current == template_id),
                )
            }
        };
        let hovered = row.clone();
        let chosen = row.clone();
        let a11y_chosen = row.clone();
        let item = div()
            .id(id)
            .a11y_menu_check(label.clone(), checked)
            .when_some(a11y_locale, |item, locale| item.a11y_language(locale))
            .a11y_press(cx, move |this, _, cx| this.choose(a11y_chosen.clone(), cx))
            .w_full()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(ICON_GAP)
            .px_3()
            .when(self.inline, |item| {
                item.pl(INLINE_ICON_INSET - LIST_PADDING)
            })
            .py(px(6.))
            .rounded(radius::nested(self.radius, floating::BORDER + LIST_PADDING))
            .text_sm()
            .line_height(px(20.))
            .text_color(colors.foreground)
            .cursor_pointer()
            .when(selected, |item| item.bg(colors.accent))
            .on_hover(cx.listener(move |this, hovering: &bool, _, cx| {
                if *hovering {
                    this.highlighted = Some(hovered.clone());
                    cx.notify();
                }
            }))
            .on_click(cx.listener(move |this, _, _, cx| this.choose(chosen.clone(), cx)))
            .child(glyph)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .when(self.inline, |label| label.ml(INLINE_ICON_GAP - ICON_GAP))
                    .truncate()
                    .child(label),
            )
            .when(favorite, |item| {
                item.child(icon("editor/HeartIcon.svg", 14., colors.alert_foreground))
            })
            .when(checked, |item| {
                item.child(icon("workspace/CheckIcon.svg", 16., colors.foreground))
            });
        Some(item.into_any_element())
    }
}

impl Render for SeriesTemplatePicker {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = theme(window);
        let rows = self.rows(cx);
        let selected = self.selected(cx);
        let active = self.active_template_id().cloned();
        let has_search = !self.search.read(cx).buffer.text.is_empty();
        let clear_search = crate::i18n::t_resolved("Clear search", cx);
        let see_all = crate::i18n::t_resolved("See all templates", cx);
        let inline = self.inline;
        div()
            .id("series-template-picker")
            .flex()
            .flex_col()
            .capture_key_down(cx.listener(Self::key))
            .child(
                if inline {
                    div().border_b_1().border_color(colors.border)
                } else {
                    floating::panel(colors).rounded(self.radius)
                }
                .flex()
                .flex_col()
                .overflow_hidden()
                .child(
                    div()
                        .h(px(32.))
                        .px(px(10.))
                        .when(inline, |bar| bar.pl(INLINE_ICON_INSET))
                        .flex()
                        .items_center()
                        .border_b_1()
                        .border_color(colors.border)
                        .child(
                            icon("Search01Icon.svg", 16., colors.foreground)
                                .mr(if inline { INLINE_ICON_GAP } else { ICON_GAP })
                                .opacity(0.5),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_sm()
                                .child(self.search.clone()),
                        )
                        .when(has_search, |bar| {
                            bar.child(
                                div()
                                    .id("series-template-picker-clear")
                                    .a11y_button(clear_search.text)
                                    .a11y_language(clear_search.locale)
                                    .p(px(2.))
                                    .rounded(radius::FULL)
                                    .cursor_pointer()
                                    .hover(move |style| style.bg(colors.accent))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.search.update(cx, |input, cx| {
                                            input.set_text(String::new(), cx)
                                        });
                                    }))
                                    .child(icon("editor/XIcon.svg", 12., colors.muted_foreground)),
                            )
                        }),
                )
                .child(
                    div()
                        .id("series-template-picker-list")
                        .track_scroll(&self.list)
                        .max_h(px(if inline { 184. } else { 260. }))
                        .overflow_y_scroll()
                        .p(LIST_PADDING)
                        .flex()
                        .flex_col()
                        .when_some(self.error.clone(), |list, error| {
                            list.child(
                                div()
                                    .px(px(10.))
                                    .py_2()
                                    .text_sm()
                                    .text_color(colors.muted_foreground)
                                    .child(error),
                            )
                        })
                        .when(self.loaded && rows.is_empty(), |list| {
                            list.child(
                                div()
                                    .px(px(10.))
                                    .py_2()
                                    .text_sm()
                                    .text_color(colors.muted_foreground)
                                    .child(crate::i18n::t("No templates found.", cx)),
                            )
                        })
                        .children(
                            rows.iter()
                                .filter_map(|row| {
                                    self.row(
                                        row,
                                        selected.as_ref() == Some(row),
                                        active.as_ref(),
                                        colors,
                                        cx,
                                    )
                                })
                                .collect::<Vec<_>>(),
                        ),
                ),
            )
            .child(
                div()
                    .id("series-template-picker-all")
                    .a11y_button(see_all.text)
                    .a11y_language(see_all.locale)
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap_1()
                    .px_3()
                    .py(px(6.))
                    .rounded_b(self.radius)
                    .text_xs()
                    .line_height(px(16.))
                    .font_weight(crate::ui::theme::MEDIUM)
                    .text_color(colors.muted_foreground)
                    .cursor_pointer()
                    .hover(move |style| style.bg(colors.accent).text_color(colors.foreground))
                    .child(see_all.text)
                    .child(icon(
                        "workspace/ArrowRight01Icon.svg",
                        14.,
                        colors.muted_foreground,
                    ))
                    .on_click(
                        cx.listener(|_, _, _, cx| cx.emit(SeriesTemplatePickerEvent::SeeAll)),
                    ),
            )
    }
}

fn matches_default(query: &str, label: &str, locale: &str) -> bool {
    "default (auto)".contains(&query.to_lowercase())
        || crate::i18n::label_folds(locale)
            .iter()
            .any(|fold| fold(label).contains(&fold(query)))
}

fn icon(path: &'static str, size: f32, color: gpui::Hsla) -> gpui::Svg {
    gpui::svg()
        .path(path)
        .size(px(size))
        .flex_shrink_0()
        .text_color(color)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_row_is_found_by_its_turkish_label_in_capitals() {
        for (query, label, locale, found) in [
            ("VARSAYILAN", "Varsayılan (Auto)", "tr", true),
            ("varsayılan", "Varsayılan (Auto)", "tr", true),
            ("DEFAULT", "Varsayılan (Auto)", "tr", true),
            ("ilkin", "İlkin (Avto)", "az", true),
            ("", "Varsayılan (Auto)", "tr", true),
            ("VARSAYIM", "Varsayılan (Auto)", "tr", false),
            ("VARSAYILAN", "Varsayılan (Auto)", "de", false),
        ] {
            assert_eq!(
                matches_default(query, label, locale),
                found,
                "{query} in {locale}"
            );
        }
    }
}
