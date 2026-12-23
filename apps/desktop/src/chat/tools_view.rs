use std::{collections::HashMap, sync::Arc};

use desktop_runtime::{ServiceError, SessionId};
use gpui::{
    AnyElement, App, Context, Div, Global, SharedString, Transformation, Window, div, percentage,
    prelude::*, px, rgb,
};
use serde_json::Value;

use super::{
    ChatView, markdown,
    store::{Display, ToolPart},
    view::{icon, spinner, surface},
};
use crate::ui::a11y::Accessible;
use crate::ui::components::{Button, ButtonVariant};
use crate::{
    meeting::{ai_view::AiViewServices, model::failure, tools::Decision},
    ui::theme::{MEDIUM, Theme, radius},
    workspace::{edit_review, navigation::Route, proposals},
};

fn tool_title(name: &str, cx: &gpui::App) -> String {
    let known = match name {
        "list_folders" => Some("List folders"),
        "create_folder" => Some("Create folder"),
        "move_meetings_to_folder" => Some("Move meetings to folder"),
        "get_meeting" => Some("Get meeting"),
        "get_meeting_transcript" => Some("Get meeting transcript"),
        "get_recurring_meeting_history" => Some("Get recurring meeting history"),
        "search_meeting_content" => Some("Search meeting content"),
        "read_folder_material" => Some("Read folder material"),
        "find_related_meetings" => Some("Find related meetings"),
        "search_contacts" => Some("Search contacts"),
        "search_calendar_events" => Some("Search calendar events"),
        "web_search" => Some("Web search"),
        "apply_session_correction" => Some("Apply session correction"),
        "move_meeting_contents" => Some("Move meeting contents"),
        _ => None,
    };
    if let Some(title) = known {
        return crate::i18n::t(title, cx).to_owned();
    }
    let mut text = name.replace('_', " ");
    if let Some(first) = text.get(..1) {
        text.replace_range(..1, &first.to_uppercase());
    }
    text
}

fn local_time(value: &Value) -> Option<String> {
    let at = match value {
        Value::Number(ms) => chrono::DateTime::from_timestamp_millis(ms.as_f64()? as i64)?,
        Value::String(text) => chrono::DateTime::parse_from_rfc3339(text)
            .ok()?
            .with_timezone(&chrono::Utc),
        _ => return None,
    };
    (at.timestamp_millis() != 0).then(|| {
        at.with_timezone(&chrono::Local)
            .format("%-m/%-d/%Y, %-I:%M:%S %p")
            .to_string()
    })
}

fn search_input(input: &Value, locale: &str) -> (Option<String>, Vec<String>) {
    let query = input["query"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_owned();
    let mut details = vec![if query.is_empty() {
        crate::i18n::t_static(locale, "Query: none").to_owned()
    } else {
        crate::i18n::tf_for(locale, "Query: {query}", &[("query", &query)])
    }];
    let created = &input["filters"]["created_at"];
    match created["kind"].as_str() {
        Some("relative") => details.push(crate::i18n::tf_for(
            locale,
            "Date: recent {days} day(s), including today",
            &[("days", &created["recent_days"].to_string())],
        )),
        Some("absolute") => {
            let bounds = ["gte", "lte", "gt", "lt", "eq"]
                .iter()
                .filter_map(|key| local_time(&created[*key]).map(|at| format!("{key} {at}")))
                .collect::<Vec<_>>();
            if !bounds.is_empty() {
                details.push(crate::i18n::tf_for(
                    locale,
                    "Date: {range}",
                    &[("range", &bounds.join(", "))],
                ));
            }
        }
        _ => {}
    }
    if let Some(limit) = input["limit"].as_i64() {
        details.push(crate::i18n::tf_for(
            locale,
            "Limit: {limit}",
            &[("limit", &limit.to_string())],
        ));
    }
    if input.is_null() {
        return (None, Vec::new());
    }
    ((!query.is_empty()).then_some(query), details)
}

fn search_results(output: &Value, untitled: &str) -> Vec<(String, String, String, Value)> {
    output["results"]
        .as_array()
        .or_else(|| output["meetings"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|result| {
            let id = result["id"].as_str()?.to_owned();
            let started = result["started_at"]
                .as_str()
                .filter(|at| !at.is_empty())
                .map(|at| Value::String(at.into()));
            Some((
                id,
                result["title"].as_str().unwrap_or(untitled).to_owned(),
                result["excerpt"].as_str().unwrap_or_default().to_owned(),
                started.unwrap_or_else(|| result["created_at"].clone()),
            ))
        })
        .collect()
}

fn unknown_error_text(cx: &gpui::App) -> String {
    let resolved = crate::i18n::t_resolved("unknown error", cx);
    if resolved.locale == crate::i18n::SOURCE_LOCALE {
        "Unknown error".to_owned()
    } else {
        resolved.text.to_owned()
    }
}

fn search_tool(name: &str) -> bool {
    matches!(
        name,
        "list_meetings" | "search_meetings" | "search_sessions"
    )
}

fn pretty(output: &Value) -> Option<String> {
    match output {
        Value::Null => None,
        Value::String(text) => Some(text.clone()),
        Value::Object(object) if object.contains_key("contextText") => {
            let mut rest = object.clone();
            rest.remove("contextText");
            serde_json::to_string_pretty(&rest).ok()
        }
        value => serde_json::to_string_pretty(value).ok(),
    }
}

impl ChatView {
    pub(super) fn activity(
        &self,
        id: &str,
        parts: &[Display],
        streaming: bool,
        colors: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let parts = parts
            .iter()
            .filter(|part| match part {
                Display::Reasoning(text) => !text.trim().is_empty(),
                Display::Tool(tool) => !tool.edit(),
                Display::Text(_) => false,
            })
            .collect::<Vec<_>>();
        if parts.is_empty() {
            return None;
        }
        let open = self.expanded.contains(id);
        let running = streaming
            || parts
                .iter()
                .any(|part| matches!(part, Display::Tool(tool) if tool.running()));
        let toggle = id.to_owned();
        let muted = colors.muted_foreground;
        let activity_label = crate::i18n::t_resolved("Activity", cx);
        Some(
            div()
                .my_2()
                .px_2()
                .py_1()
                .rounded(radius::LG)
                .border_1()
                .border_color(colors.border)
                .child(
                    div()
                        .id(SharedString::from(format!("chat-activity-{id}")))
                        .a11y_button(activity_label.text)
                        .a11y_language(activity_label.locale)
                        .aria_expanded(open)
                        .flex()
                        .items_center()
                        .gap_2()
                        .cursor_pointer()
                        .text_xs()
                        .line_height(px(16.))
                        .text_color(muted)
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.toggle_activity(&toggle, cx)),
                        )
                        .child(if running {
                            spinner("chat-activity-spinner", 12., muted).into_any_element()
                        } else {
                            icon("chat/BrainIcon.svg", 12., muted).into_any_element()
                        })
                        .child(
                            div()
                                .flex_1()
                                .truncate()
                                .when(open, |view| view.font_weight(MEDIUM))
                                .child(activity_label.text),
                        )
                        .child(
                            icon("chat/ArrowRight01Icon.svg", 12., muted).when(open, |icon| {
                                icon.with_transformation(Transformation::rotate(percentage(0.25)))
                            }),
                        ),
                )
                .when(open, |view| {
                    let last = parts.len() - 1;
                    view.child(
                        div()
                            .mt_1()
                            .px_1()
                            .pt_2()
                            .border_t_1()
                            .border_color(colors.border)
                            .flex()
                            .flex_col()
                            .children(parts.into_iter().enumerate().map(|(index, part)| {
                                let row = match part {
                                    Display::Reasoning(text) => div()
                                        .flex()
                                        .items_start()
                                        .gap_2()
                                        .child(if streaming && index == last {
                                            spinner("chat-reasoning-spinner", 12., muted)
                                                .into_any_element()
                                        } else {
                                            icon("chat/BrainIcon.svg", 12., muted)
                                                .mt(px(2.))
                                                .into_any_element()
                                        })
                                        .child(
                                            div()
                                                .min_w_0()
                                                .flex_1()
                                                .text_xs()
                                                .line_height(px(16.))
                                                .text_color(muted)
                                                .child(SharedString::from(text.clone())),
                                        ),
                                    Display::Tool(tool) if search_tool(&tool.name) => {
                                        self.search_row(tool, colors, window, cx)
                                    }
                                    Display::Tool(tool) => self.generic_row(tool, colors, cx),
                                    Display::Text(_) => div(),
                                };
                                row.when(index > 0, |row| row.mt(px(6.)))
                            })),
                    )
                })
                .into_any_element(),
        )
    }

    fn flat_title(
        &self,
        id: &str,
        path: &'static str,
        title: String,
        running: bool,
        colors: &Theme,
    ) -> Div {
        let muted = colors.muted_foreground;
        div()
            .flex()
            .items_center()
            .gap_2()
            .text_xs()
            .line_height(px(16.))
            .text_color(muted)
            .child(if running {
                spinner(
                    SharedString::from(format!("chat-tool-spinner-{id}")),
                    12.,
                    muted,
                )
                .into_any_element()
            } else {
                icon(path, 12., muted).into_any_element()
            })
            .child(div().min_w_0().flex_1().truncate().child(title))
    }

    fn generic_row(&self, tool: &ToolPart, colors: &Theme, cx: &gpui::App) -> Div {
        let name = tool_title(&tool.name, cx);
        if tool.running() {
            return div().child(self.flat_title(
                &tool.id,
                "chat/Wrench01Icon.svg",
                crate::i18n::tf("Running {name}…", &[("name", &name)], cx),
                true,
                colors,
            ));
        }
        let title = if tool.failed() {
            crate::i18n::tf("{name} failed", &[("name", &name)], cx)
        } else {
            name
        };
        let muted = colors.muted_foreground;
        let inputs = tool
            .input
            .as_object()
            .map(|input| {
                input
                    .iter()
                    .map(|(key, value)| {
                        let value = value
                            .as_str()
                            .map(str::to_owned)
                            .unwrap_or_else(|| value.to_string());
                        div()
                            .flex()
                            .flex_wrap()
                            .child(div().font_weight(MEDIUM).child(format!("{key}: ")))
                            .child(value)
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let output = tool.done().then(|| pretty(&tool.output)).flatten();
        div()
            .child(self.flat_title(&tool.id, "chat/Wrench01Icon.svg", title, false, colors))
            .child(
                div()
                    .mt_1()
                    .pl_5()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .text_xs()
                    .line_height(px(16.))
                    .text_color(muted)
                    .when(!inputs.is_empty(), |view| {
                        view.child(div().flex().flex_col().gap_1().children(inputs))
                    })
                    .when(tool.failed(), |view| {
                        view.child(
                            div().text_color(rgb(0xef4444)).child(
                                tool.error.clone().unwrap_or_else(|| unknown_error_text(cx)),
                            ),
                        )
                    })
                    .children(output.map(|output| div().child(output))),
            )
    }

    fn search_row(
        &self,
        tool: &ToolPart,
        colors: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let (query, details) = search_input(&tool.input, crate::i18n::current_locale(cx));
        let title = match (tool.state.as_str(), query.as_deref()) {
            ("input-streaming", _) => crate::i18n::t("Preparing search...", cx).to_owned(),
            ("input-available", Some(query)) => {
                crate::i18n::tf("Searching for: {query}", &[("query", query)], cx)
            }
            ("input-available", None) => crate::i18n::t("Searching for: meetings", cx).to_owned(),
            ("output-available", Some(query)) => {
                crate::i18n::tf("Searched for: {query}", &[("query", query)], cx)
            }
            ("output-available", None) => crate::i18n::t("Searched for: meetings", cx).to_owned(),
            ("output-error", Some(query)) => {
                crate::i18n::tf("Search failed: {query}", &[("query", query)], cx)
            }
            ("output-error", None) if !tool.input.is_null() => {
                crate::i18n::t("Search failed: meetings", cx).to_owned()
            }
            ("output-error", None) => crate::i18n::t("Search failed", cx).to_owned(),
            _ => crate::i18n::t("Search", cx).to_owned(),
        };
        let muted = colors.muted_foreground;
        let detail_lines = (!details.is_empty()).then(|| {
            div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .text_size(px(11.))
                .line_height(px(16.5))
                .text_color(muted)
                .children(details.iter().map(|detail| div().child(detail.clone())))
        });
        let body = match tool.state.as_str() {
            "output-available" => {
                let results = search_results(&tool.output, crate::i18n::t("Untitled", cx));
                let content = div().flex().flex_col().gap_2().children(detail_lines);
                Some(if results.is_empty() {
                    content.child(
                        div()
                            .py_2()
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_xs()
                            .line_height(px(16.))
                            .text_color(muted)
                            .child(crate::i18n::t("No results found", cx)),
                    )
                } else {
                    content.child(self.carousel(&tool.id, results, colors, window, cx))
                })
            }
            "output-error" => Some(
                div()
                    .text_sm()
                    .line_height(px(20.))
                    .text_color(rgb(0xef4444))
                    .child(crate::i18n::tf(
                        "Error: {error}",
                        &[("error", tool.error.as_deref().unwrap_or_default())],
                        cx,
                    )),
            ),
            _ => detail_lines,
        };
        div()
            .child(self.flat_title(
                &tool.id,
                "chat/Search01Icon.svg",
                title,
                tool.running(),
                colors,
            ))
            .children(body.map(|body| div().mt_1().pl_5().child(body)))
    }

    fn carousel(
        &self,
        id: &str,
        results: Vec<(String, String, String, Value)>,
        colors: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let width = f32::from(window.viewport_size().width);
        let per_view = if width >= 1024. {
            3
        } else if width >= 640. {
            2
        } else {
            1
        };
        let max_start = results.len().saturating_sub(per_view);
        let start = self.carousels.get(id).copied().unwrap_or(0).min(max_start);
        let muted = colors.muted_foreground;
        let arrow = |path: &'static str, left: bool, target: usize| {
            let key = id.to_owned();
            let label = crate::i18n::t_resolved(
                if left {
                    "Previous results"
                } else {
                    "Next results"
                },
                cx,
            );
            div()
                .id(SharedString::from(format!(
                    "chat-carousel-{}-{id}",
                    if left { "previous" } else { "next" }
                )))
                .a11y_button(label.text)
                .a11y_language(label.locale)
                .absolute()
                .top_0()
                .bottom_0()
                .when(left, |view| view.left(px(-16.)))
                .when(!left, |view| view.right(px(-16.)))
                .flex()
                .items_center()
                .child(
                    div()
                        .size_6()
                        .rounded(radius::FULL)
                        .flex()
                        .items_center()
                        .justify_center()
                        .border_1()
                        .border_color(colors.input)
                        .bg(colors.muted)
                        .shadow_xs()
                        .cursor_pointer()
                        .hover(|style| style.bg(colors.accent))
                        .child(icon(path, 16., colors.foreground)),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.carousels.insert(key.clone(), target);
                    cx.notify();
                }))
        };
        div()
            .relative()
            .mx(px(-4.))
            .child(
                div()
                    .overflow_hidden()
                    .child(div().flex().ml(px(-8.)).children(
                        results.into_iter().skip(start).take(per_view).map(
                            |(session, title, excerpt, created)| {
                                let date = local_time(&created);
                                let open = session.clone();
                                div()
                                    .flex_basis(gpui::relative(1. / per_view as f32))
                                    .flex_shrink_0()
                                    .min_w_0()
                                    .pl_1()
                                    .child(
                                        div()
                                            .id(SharedString::from(format!(
                                                "chat-search-result-{session}"
                                            )))
                                            .a11y_button(match &date {
                                                Some(date) => format!("{title}, {date}"),
                                                None => title.to_string(),
                                            })
                                            .aria_description(excerpt.to_string())
                                            .h_full()
                                            .rounded(radius::LG)
                                            .border_1()
                                            .border_color(colors.border)
                                            .bg(colors.muted)
                                            .shadow_xs()
                                            .px_2()
                                            .py(px(2.))
                                            .cursor_pointer()
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                crate::telemetry::track(
                                                    "search_result_opened",
                                                    &[
                                                        (
                                                            "entry_point",
                                                            serde_json::json!("chat_search"),
                                                        ),
                                                        (
                                                            "result_type",
                                                            serde_json::json!("session"),
                                                        ),
                                                    ],
                                                );
                                                let route =
                                                    Route::Session(desktop_runtime::SessionId(
                                                        open.as_str().into(),
                                                    ));
                                                this.open_route(route, cx);
                                            }))
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_col()
                                                    .gap_1()
                                                    .text_xs()
                                                    .line_height(px(16.))
                                                    .child(
                                                        div().truncate().font_weight(MEDIUM).child(
                                                            if title.is_empty() {
                                                                crate::i18n::t("Untitled", cx)
                                                                    .to_owned()
                                                            } else {
                                                                title
                                                            },
                                                        ),
                                                    )
                                                    .children(date.map(|date| {
                                                        div()
                                                            .text_size(px(11.))
                                                            .line_height(px(16.5))
                                                            .text_color(muted)
                                                            .child(date)
                                                    }))
                                                    .child(
                                                        div()
                                                            .text_color(muted)
                                                            .line_clamp(3)
                                                            .child(if excerpt.is_empty() {
                                                                crate::i18n::t(
                                                                    "No excerpt available",
                                                                    cx,
                                                                )
                                                                .to_owned()
                                                            } else {
                                                                excerpt
                                                            }),
                                                    ),
                                            ),
                                    )
                            },
                        ),
                    )),
            )
            .when(start > 0, |view| {
                view.child(arrow("chat/ArrowLeft02Icon.svg", true, start - 1))
            })
            .when(start < max_start, |view| {
                view.child(arrow("chat/ArrowRight02Icon.svg", false, start + 1))
            })
    }

    pub(super) fn edit_card(
        &self,
        tool: &ToolPart,
        style: &markdown::Style,
        colors: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let memo = tool.name == "edit_memo";
        let status = tool.output["status"].as_str().filter(|_| tool.done());
        let (running, failed) = (tool.running(), tool.failed());
        let id: Arc<str> = tool.id.as_str().into();
        if self.shows_receipt(tool, cx) {
            return self.applied_receipt(id, memo, colors, window, cx);
        }
        let pending = cx
            .try_global::<AiViewServices>()
            .is_some_and(|services| services.approvals.is_pending(&tool.id))
            && !self.deciding.contains_key(&id);
        let label = crate::i18n::t(
            match (memo, running, failed, status) {
                (true, true, ..) if pending => "Edit memo — review tab opened",
                (false, true, ..) if pending => "Edit summary — review tab opened",
                (true, _, true, _) => "Memo edit failed",
                (false, _, true, _) => "Summary edit failed",
                (true, _, _, Some("applied")) => "Memo updated",
                (false, _, _, Some("applied")) => "Summary updated",
                (true, _, _, Some("declined")) => "Memo edit declined",
                (false, _, _, Some("declined")) => "Summary edit declined",
                (true, ..) => "Edit memo",
                (false, ..) => "Edit summary",
            },
            cx,
        );
        let red = |value: u32| -> gpui::Hsla { rgb(value).into() };
        let icon_color = if failed {
            red(0xef4444)
        } else if status == Some("applied") {
            rgb(0x10b981).into()
        } else {
            colors.muted_foreground
        };
        let content = tool.input["content"].as_str().unwrap_or_default();
        let footer_error = |text: String| {
            div()
                .flex()
                .items_center()
                .gap_2()
                .border_t_1()
                .border_color(rgb(0xfecaca))
                .bg(rgb(0xfef2f2))
                .px(px(14.))
                .py(px(10.))
                .child(icon("chat/CancelCircleIcon.svg", 16., red(0xef4444)))
                .child(
                    div()
                        .text_size(px(13.))
                        .line_height(px(19.5))
                        .text_color(rgb(0xdc2626))
                        .child(text),
                )
        };
        let error = (status == Some("error")).then(|| {
            tool.output["message"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| unknown_error_text(cx))
        });
        let candidates = tool.output["candidates"]
            .as_array()
            .filter(|candidates| !memo && !candidates.is_empty())
            .cloned();
        let preview_style = markdown::Style {
            colors: Theme {
                foreground: colors.muted_foreground,
                ..style.colors
            },
            ..style.clone()
        };
        div()
            .my(px(10.))
            .overflow_hidden()
            .rounded(radius::LG)
            .border_1()
            .border_color(if failed {
                rgb(0xfecaca).into()
            } else {
                colors.border.opacity(0.8)
            })
            .bg(surface(window))
            .shadow_sm()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .px(px(14.))
                    .py_2()
                    .text_size(px(13.))
                    .line_height(px(19.5))
                    .map(|header| {
                        if failed {
                            header.bg(rgb(0xfef2f2)).text_color(rgb(0xb91c1c))
                        } else {
                            header
                                .bg(colors.muted.opacity(0.8))
                                .text_color(colors.muted_foreground)
                        }
                    })
                    .child(if running {
                        spinner(
                            SharedString::from(format!("chat-edit-spinner-{}", tool.id)),
                            16.,
                            colors.muted_foreground,
                        )
                        .into_any_element()
                    } else {
                        icon("chat/PencilIcon.svg", 16., icon_color).into_any_element()
                    })
                    .child(div().font(crate::ui::theme::heading_font()).child(label)),
            )
            .when(!content.is_empty(), |card| {
                let blocks = markdown::parse(content);
                card.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(10.))
                        .px(px(14.))
                        .py(px(10.))
                        .child(
                            div()
                                .overflow_hidden()
                                .rounded(radius::MD)
                                .border_1()
                                .border_color(colors.border.opacity(0.8))
                                .bg(colors.card)
                                .child(
                                    div()
                                        .id(SharedString::from(format!(
                                            "chat-edit-preview-{}",
                                            tool.id
                                        )))
                                        .max_h(px(256.))
                                        .overflow_y_scroll()
                                        .px_3()
                                        .py(px(10.))
                                        .text_color(colors.muted_foreground)
                                        .child(markdown::render_preview(
                                            &blocks,
                                            &preview_style,
                                            &format!("chat-edit-md-{}", tool.id),
                                        )),
                                ),
                        ),
                )
            })
            .when(failed, |card| {
                card.child(footer_error(
                    tool.error.clone().unwrap_or_else(|| unknown_error_text(cx)),
                ))
            })
            .when_some(error, |card, error| {
                card.child(footer_error(error))
                    .when_some(candidates, |card, candidates| {
                        card.child(
                            div().px(px(14.)).pb(px(10.)).child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .rounded(radius::MD)
                                    .border_1()
                                    .border_color(colors.border)
                                    .bg(colors.muted)
                                    .p_2()
                                    .text_size(px(12.))
                                    .line_height(px(16.))
                                    .text_color(colors.muted_foreground)
                                    .children(candidates.iter().map(|candidate| {
                                        format!(
                                            "{} ({})",
                                            candidate["title"].as_str().unwrap_or_default(),
                                            candidate["enhancedNoteId"]
                                                .as_str()
                                                .unwrap_or_default()
                                        )
                                    })),
                            ),
                        )
                    })
            })
            .when(pending, |card| {
                let (decline, apply) = (id.clone(), id.clone());
                card.child(
                    div()
                        .flex()
                        .justify_end()
                        .gap_2()
                        .border_t_1()
                        .border_color(colors.border.opacity(0.8))
                        .px(px(14.))
                        .py(px(10.))
                        .child(
                            Button::new(
                                format!("chat-edit-decline-{id}"),
                                ButtonVariant::Outline,
                                colors,
                            )
                            .text_color(colors.foreground)
                            .label(crate::i18n::t("Decline", cx))
                            .on_click(cx.listener(
                                move |this, _, _, cx| this.review_edit(decline.clone(), false, cx),
                            )),
                        )
                        .child(
                            Button::new(
                                format!("chat-edit-apply-{id}"),
                                ButtonVariant::Primary,
                                colors,
                            )
                            .label(if memo {
                                crate::i18n::t("Apply to memo", cx)
                            } else {
                                crate::i18n::t("Apply to summary", cx)
                            })
                            .on_click(cx.listener(
                                move |this, _, _, cx| this.review_edit(apply.clone(), true, cx),
                            )),
                        ),
                )
            })
            .into_any_element()
    }

    pub(super) fn shows_receipt(&self, tool: &ToolPart, cx: &App) -> bool {
        let id = tool.id.as_str();
        (tool.done() && tool.output["status"].as_str() == Some("applied"))
            || self.deciding.get(id) == Some(&true)
            || cx
                .try_global::<AppliedEdits>()
                .is_some_and(|edits| edits.0.contains_key(id))
    }

    fn applied_receipt(
        &self,
        id: Arc<str>,
        memo: bool,
        colors: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let edit = cx
            .try_global::<AppliedEdits>()
            .and_then(|edits| edits.0.get(&id));
        let reverted = edit.is_some_and(|edit| edit.reverted);
        let undoable = !reverted
            && edit
                .and_then(|edit| edit.undo.as_ref())
                .is_some_and(|undo| {
                    self.takes_summary_edit(&undo.after.session_id.0, &undo.after.id.0, cx)
                });
        let updating = self.deciding.contains_key(&id) || self.undoing.contains(&id);
        let open = !reverted
            && edit
                .and_then(|edit| self.changes_editor(&edit.session, &edit.summary, cx))
                .is_some_and(|editor| editor.read(cx).showing_changes() == Some(&id));
        let narrow = self.narrow(window);
        let info: gpui::Hsla = rgb(INFO).into();
        let muted = colors.muted_foreground;
        let toggle_label = if open {
            crate::i18n::t("Hide changes", cx)
        } else {
            crate::i18n::t("Show changes", cx)
        };
        let actions = if reverted {
            div()
                .flex_shrink_0()
                .h(px(20.))
                .px_2()
                .flex()
                .items_center()
                .rounded(radius::FULL)
                .bg(colors.secondary)
                .text_color(muted)
                .child(crate::i18n::t("Reverted", cx))
                .into_any_element()
        } else if updating {
            spinner(
                SharedString::from(format!("chat-edit-receipt-spinner-{id}")),
                14.,
                muted,
            )
            .into_any_element()
        } else {
            let (toggle, undo) = (id.clone(), id.clone());
            div()
                .flex()
                .flex_shrink_0()
                .items_center()
                .gap(px(2.))
                .when(!memo, |row| {
                    row.child(
                        Button::new(
                            SharedString::from(format!("chat-edit-changes-{id}")),
                            ButtonVariant::Ghost,
                            colors,
                        )
                        .h(px(24.))
                        .when(narrow, |button| button.w(px(24.)).px_0())
                        .map(|button| {
                            if open {
                                button.bg(info.opacity(0.15)).text_color(info)
                            } else {
                                button.bg(colors.secondary).text_color(colors.foreground)
                            }
                        })
                        .map(|button| {
                            if narrow {
                                button.a11y_button(toggle_label).child(icon(
                                    "chat/EyeIcon.svg",
                                    14.,
                                    if open { info } else { colors.foreground },
                                ))
                            } else {
                                button.label(toggle_label)
                            }
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_changes(toggle.clone(), cx)
                        })),
                    )
                })
                .when(undoable, |row| {
                    row.child(
                        Button::new(
                            SharedString::from(format!("chat-edit-undo-{id}")),
                            ButtonVariant::Ghost,
                            colors,
                        )
                        .size(px(24.))
                        .px_0()
                        .a11y_button(crate::i18n::t("Undo", cx))
                        .child(icon("chat/ArrowTurnBackwardIcon.svg", 14., muted))
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.undo_edit(undo.clone(), cx)),
                        ),
                    )
                })
                .into_any_element()
        };
        let row = div()
            .flex()
            .items_center()
            .gap(px(if narrow { 6. } else { 24. }))
            .pl(px(12.))
            .pr(px(6.))
            .py(px(5.))
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(icon("chat/PencilIcon.svg", 14., info))
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(info)
                            .child(crate::i18n::t("Updated", cx)),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .font_weight(MEDIUM)
                            .text_color(colors.foreground)
                            .child(if memo {
                                crate::i18n::t("Memo", cx)
                            } else {
                                crate::i18n::t("Summary", cx)
                            }),
                    ),
            )
            .child(actions);
        div()
            .id(SharedString::from(format!("chat-edit-receipt-{id}")))
            .my(px(10.))
            .flex()
            .child(
                div()
                    .min_w_0()
                    .max_w_full()
                    .overflow_hidden()
                    .rounded(radius::FULL)
                    .border_1()
                    .border_color(colors.border.opacity(0.8))
                    .bg(surface(window))
                    .shadow_xs()
                    .text_xs()
                    .line_height(px(16.))
                    .child(row),
            )
            .into_any_element()
    }

    pub(super) fn edit_proposed(&mut self, id: Arc<str>, cx: &mut Context<Self>) -> bool {
        let Some(approvals) = cx
            .try_global::<AiViewServices>()
            .map(|services| services.approvals.clone())
        else {
            return false;
        };
        if !approvals.get(&id).is_some_and(|edit| edit.direct) {
            return false;
        }
        let Some(edit) = approvals.claim(&id) else {
            return false;
        };
        let Some(proposal) = edit.summary_proposal() else {
            approvals.settle(&id, Decision::Failed);
            return true;
        };
        let takes = self.takes_summary_edit(&edit.session_id, &proposal.target_id, cx);
        self.deciding.insert(id.clone(), true);
        let runtime = self.runtime.clone();
        let workspace = self.workspace.clone();
        cx.spawn(async move |this, cx| {
            let applied = if !takes {
                Err(None)
            } else {
                match crate::meeting::correction::shared(&runtime, &edit.session_id).await {
                    Ok(false)
                        if this
                            .read_with(cx, |this, cx| {
                                this.takes_summary_edit(&edit.session_id, &proposal.target_id, cx)
                            })
                            .unwrap_or(false) =>
                    {
                        proposals::apply_direct(
                            &runtime,
                            proposal,
                            &edit.base_updated_at,
                            &edit.base_body,
                        )
                        .await
                        .map_err(Some)
                    }
                    Ok(false) => Err(None),
                    Ok(true) => Err(None),
                    Err(error) => Err(Some(error)),
                }
            };
            let failure = match applied {
                Ok(undo) => {
                    cx.update(|cx| {
                        cx.default_global::<AppliedEdits>()
                            .0
                            .entry(id.clone())
                            .or_insert_with(|| AppliedEdit {
                                session: edit.session_id.clone(),
                                summary: undo.after.id.0.clone(),
                                before: (undo.before.body.clone(), undo.before.body_format.clone()),
                                after: (undo.after.body.clone(), undo.after.body_format.clone()),
                                undo: Some(undo),
                                reverted: false,
                            });
                        cx.refresh_windows();
                    });
                    approvals.settle(&id, Decision::Applied);
                    let _ = this.update(cx, |this, cx| {
                        this.deciding.remove(&id);
                        cx.notify();
                    });
                    return;
                }
                Err(error) => error,
            };
            let Some(proposal) = edit.summary_proposal() else {
                return;
            };
            let persisted =
                proposals::persist_pending(&runtime, proposal, &edit.base_updated_at).await;
            let reviewing = match &persisted {
                Ok(()) => approvals.release(&id),
                Err(_) => {
                    approvals.settle(&id, Decision::Failed);
                    false
                }
            };
            let _ = this.update(cx, |this, cx| {
                this.deciding.remove(&id);
                if let Some(error) = failure.or(persisted.err()) {
                    this.show_toast(
                        super::voice::Tone::Error,
                        crate::i18n::service_error(&error, cx),
                        cx,
                    );
                }
                cx.notify();
            });
            if reviewing {
                cx.update(|cx| open_review(&workspace, id, cx));
            }
        })
        .detach();
        cx.notify();
        true
    }

    pub(super) fn summary_edit_target(&self, cx: &App) -> Option<Arc<str>> {
        let session = self.context.as_ref()?.0.clone();
        let summary = self.shown_summary(cx)?;
        self.takes_summary_edit(&session, &summary, cx)
            .then_some(summary)
    }

    pub(super) fn narrow(&self, window: &Window) -> bool {
        let docked = self.docked_width(window);
        let width = if docked > 0. {
            docked
        } else {
            f32::from(self.panel_bounds.get().size.width)
        };
        width < NARROW_PANEL
    }

    fn takes_summary_edit(&self, session: &str, summary: &str, cx: &App) -> bool {
        let shown = self
            .context
            .as_ref()
            .is_some_and(|context| context.0.as_ref() == session)
            && self.route == Route::Session(SessionId(session.into()))
            && self.shown_summary(cx).as_deref() == Some(summary);
        let takes = match &self.note {
            Some(note) => note
                .read_with(cx, |note, cx| note.takes_summary_edit(session, cx))
                .unwrap_or(false),
            None => self
                .workspace
                .read_with(cx, |workspace, cx| {
                    workspace.takes_summary_edit(session, cx)
                })
                .unwrap_or(false),
        };
        let busy_elsewhere = self
            .workspace
            .upgrade()
            .map(|workspace| workspace.read(cx).note().clone())
            .into_iter()
            .chain(cx.windows().into_iter().filter_map(|window| {
                window
                    .downcast::<crate::note_window::NoteWindow>()
                    .and_then(|window| window.read(cx).ok().map(|view| view.note()))
            }))
            .any(|note| note.read(cx).summary_busy(session, cx));
        shown && takes && !busy_elsewhere
    }

    pub(super) fn review_edit(&mut self, id: Arc<str>, approved: bool, cx: &mut Context<Self>) {
        if self.deciding.contains_key(&id) {
            return;
        }
        self.deciding.insert(id.clone(), approved);
        let task = edit_review::decide(
            self.runtime.clone(),
            self.workspace.clone(),
            id.clone(),
            approved,
            cx,
        );
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.deciding.remove(&id);
                match result {
                    Ok(_) | Err(ServiceError::Cancelled) => {}
                    Err(error) => this.show_toast(
                        super::voice::Tone::Error,
                        crate::i18n::service_error(&error, cx),
                        cx,
                    ),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn undo_edit(&mut self, id: Arc<str>, cx: &mut Context<Self>) {
        let Some(applied) = cx
            .try_global::<AppliedEdits>()
            .and_then(|edits| edits.0.get(&id))
            .filter(|edit| !edit.reverted)
            .and_then(|edit| edit.undo.clone())
        else {
            return;
        };
        let session = applied.after.session_id.0.clone();
        if !self.takes_summary_edit(&session, &applied.after.id.0, cx)
            || !self.undoing.insert(id.clone())
        {
            return;
        }
        let runtime = self.runtime.clone();
        cx.spawn(async move |this, cx| {
            let result = match crate::meeting::correction::shared(&runtime, &session).await {
                Ok(false)
                    if this
                        .read_with(cx, |this, cx| {
                            this.takes_summary_edit(&session, &applied.after.id.0, cx)
                        })
                        .unwrap_or(false) =>
                {
                    proposals::revert(&runtime, &applied).await
                }
                Ok(false) => Err(failure(HIDDEN_UNDO)),
                Ok(true) => Err(failure(SHARED_UNDO)),
                Err(error) => Err(error),
            };
            if result.is_ok() {
                cx.update(|cx| {
                    if let Some(edit) = cx.default_global::<AppliedEdits>().0.get_mut(&id) {
                        edit.reverted = true;
                    }
                    cx.refresh_windows();
                });
            }
            let _ = this.update(cx, |this, cx| {
                this.undoing.remove(&id);
                if let Err(error) = result {
                    this.show_toast(
                        super::voice::Tone::Error,
                        crate::i18n::service_error(&error, cx),
                        cx,
                    );
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn toggle_changes(&mut self, id: Arc<str>, cx: &mut Context<Self>) {
        let edit = cx
            .try_global::<AppliedEdits>()
            .and_then(|edits| edits.0.get(&id))
            .map(|edit| {
                (
                    edit.session.clone(),
                    edit.summary.clone(),
                    edit.before.clone(),
                    edit.after.clone(),
                )
            });
        let Some((session, summary, before, after)) = edit else {
            let runtime = self.runtime.clone();
            cx.spawn(async move |this, cx| {
                let result = proposals::load(&runtime, id.clone()).await;
                let _ = this.update(cx, |this, cx| match result {
                    Ok(Some(proposal)) if proposal.kind.as_ref() == proposals::SUMMARY => {
                        let markdown = |text: &str| -> Option<Version> {
                            let body = anlg_tiptap::md_to_tiptap_json(text).ok()?.to_string();
                            Some((body.into(), "prosemirror_json".into()))
                        };
                        if let (Some(before), Some(after)) =
                            (markdown(&proposal.current), markdown(&proposal.proposed))
                        {
                            cx.default_global::<AppliedEdits>()
                                .0
                                .entry(id.clone())
                                .or_insert_with(|| AppliedEdit {
                                    session: proposal.session_id.clone(),
                                    summary: proposal.target_id.clone(),
                                    before,
                                    after,
                                    undo: None,
                                    reverted: false,
                                });
                            this.toggle_changes(id, cx);
                        } else {
                            this.changes_unavailable(cx);
                        }
                    }
                    Ok(_) => this.changes_unavailable(cx),
                    Err(error) => this.show_toast(
                        super::voice::Tone::Error,
                        crate::i18n::service_error(&error, cx),
                        cx,
                    ),
                });
            })
            .detach();
            return;
        };
        let Some(editor) = self.changes_editor(&session, &summary, cx) else {
            self.show_toast(
                super::voice::Tone::Error,
                crate::i18n::t_resolved("Open this summary to see its changes.", cx),
                cx,
            );
            return;
        };
        if editor.read(cx).showing_changes() == Some(&id) {
            editor.update(cx, |editor, cx| editor.hide_changes(cx));
            cx.notify();
            return;
        }
        if !editor.read(cx).shows_version(&after.0, &after.1) {
            self.show_toast(
                super::voice::Tone::Error,
                crate::i18n::t_resolved(
                    "The summary changed after this edit, so its changes can't be shown. Its version history keeps earlier versions.",
                    cx,
                ),
                cx,
            );
            return;
        }
        let shown = editor.update(cx, |editor, cx| {
            editor.show_changes(id, (&before.0, &before.1), (&after.0, &after.1), cx)
        });
        match shown {
            Some(true) => {}
            Some(false) => {
                let message =
                    crate::i18n::t_resolved("This edit has no visible changes to show.", cx);
                let toast = crate::application::toasts::Toast::info(message.text)
                    .id(message.text)
                    .locale(message.locale);
                match &self.toasts {
                    Some(stack) => crate::application::toasts::show_in(stack, toast, cx),
                    None => crate::application::toasts::show(toast, cx),
                }
            }
            None => self.changes_unavailable(cx),
        }
        cx.notify();
    }

    fn changes_unavailable(&mut self, cx: &mut Context<Self>) {
        self.show_toast(
            super::voice::Tone::Error,
            crate::i18n::t_resolved("These changes are no longer available.", cx),
            cx,
        );
    }

    fn changes_editor(
        &self,
        session: &str,
        summary: &str,
        cx: &App,
    ) -> Option<gpui::Entity<crate::editor::EditorPane>> {
        let shown = self
            .context
            .as_ref()
            .is_some_and(|context| context.0.as_ref() == session)
            && self.route == Route::Session(SessionId(session.into()))
            && self.shown_summary(cx).as_deref() == Some(summary);
        if !shown {
            return None;
        }
        let note = match &self.note {
            Some(note) => note.upgrade()?,
            None => self.workspace.upgrade()?.read(cx).note().clone(),
        };
        note.read(cx).summary_editor_for(summary)
    }
}

pub(super) fn open_review(
    workspace: &gpui::WeakEntity<crate::workspace::WorkspaceView>,
    id: Arc<str>,
    cx: &mut App,
) {
    edit_review::bump(cx);
    let _ = workspace.update(cx, |workspace, cx| {
        workspace.open_route(Route::Edit(id), true, cx)
    });
}

const HIDDEN_UNDO: &str = "Open this summary to undo this change.";
const SHARED_UNDO: &str = "This note is shared, so this change can't be undone from chat. Its version history keeps earlier versions.";
const INFO: u32 = 0x009fff;
const NARROW_PANEL: f32 = 360.;

type Version = (Arc<str>, Arc<str>);

pub(super) struct AppliedEdit {
    session: Arc<str>,
    summary: Arc<str>,
    before: Version,
    after: Version,
    pub(super) undo: Option<proposals::Applied>,
    pub(super) reverted: bool,
}

#[derive(Default)]
pub(super) struct AppliedEdits(pub(super) HashMap<Arc<str>, AppliedEdit>);

impl Global for AppliedEdits {}
