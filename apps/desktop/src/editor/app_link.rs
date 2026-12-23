use std::{collections::HashMap, sync::Arc};

use desktop_runtime::RuntimeHandle;
use gpui::{
    App, BorderStyle, Bounds, Context, CursorStyle, DispatchPhase, FontWeight, Global, Hitbox,
    HitboxBehavior, Hsla, ImgResourceLoader, IntoElement, MouseMoveEvent, Pixels, Point, Resource,
    ShapedLine, Styled, TextAlign, TextRun, TransformationMatrix, Window, canvas, point, px, quad,
    rgb, size,
};
use serde_json::Value;

use super::{
    EditorPane,
    document::NodeRef,
    surface::{Row, Span, VisibleLayout},
};
use crate::ui::theme::{MEDIUM, Theme, radius};

const NO_BREAK_SPACE: &str = "\u{a0}";
const HEIGHT: f32 = 24.;

pub fn display_parts_for_locale(attrs: &Value, locale: &'static str) -> (String, String) {
    let tr = |msgid: &'static str| crate::i18n::t_static(locale, msgid);
    let tf = |msgid: &str, args: &[(&str, &str)]| crate::i18n::tf_for(locale, msgid, args);
    let text = |key: &str| attrs[key].as_str().filter(|value| !value.is_empty());
    let titled = |label: &'static str, template: &str| match text("resourceTitle") {
        Some(title) => tf(template, &[("title", title)]),
        None => tr(label).into(),
    };
    let numbered = |label: &'static str, template: &str| match text("resourceId") {
        Some(id) => tf(template, &[("id", id)]),
        None => tr(label).into(),
    };
    let saved_view = match crate::i18n::t_resolved_for(locale, "Saved view") {
        view if view.locale == crate::i18n::SOURCE_LOCALE => "View",
        view => view.text,
    };
    let workspace = |fallback: &str| text("workspace").unwrap_or(fallback).to_owned();
    let kind = text("kind").unwrap_or_default();
    match text("provider").unwrap_or("github") {
        "github" => {
            let number = attrs["number"].as_u64().unwrap_or_default().to_string();
            let number = number.as_str();
            let sub = text("subId").unwrap_or_default();
            let subline = match kind {
                "issue" => tf("Issue #{number}", &[("number", number)]),
                "pull_request" => tf("PR #{number}", &[("number", number)]),
                "issue_comment" => tf("Comment on #{number}", &[("number", number)]),
                "pull_request_review_comment" => tf("Review on #{number}", &[("number", number)]),
                "discussion" => tf("Discussion #{number}", &[("number", number)]),
                "discussion_comment" => {
                    tf("Comment on Discussion #{number}", &[("number", number)])
                }
                "commit" => tf(
                    "Commit {sha}",
                    &[("sha", &sub.chars().take(7).collect::<String>())],
                ),
                "release" => tf("Release {name}", &[("name", sub)]),
                "action_run" => tf("Run {id}", &[("id", sub)]),
                "workflow" => tf("Workflow {name}", &[("name", sub)]),
                _ => String::new(),
            };
            (
                format!(
                    "{}/{}",
                    text("owner").unwrap_or_default(),
                    text("repo").unwrap_or_default()
                ),
                subline,
            )
        }
        "slack" => {
            let channel = text("channelId").unwrap_or_default();
            let subline = match kind {
                "message" => tf("Message in #{channel}", &[("channel", channel)]),
                "thread" => tf("Thread in #{channel}", &[("channel", channel)]),
                _ => format!("#{channel}"),
            };
            (workspace(""), subline)
        }
        "discord" => (
            "Discord".into(),
            match kind {
                "invite" => tf(
                    "Invite {code}",
                    &[("code", text("inviteCode").unwrap_or_default())],
                ),
                "channel" => tr("Channel").into(),
                _ => tr("Message").into(),
            },
        ),
        "linear" => (
            workspace("Linear"),
            match kind {
                "issue" => numbered("Issue", "Issue {id}"),
                "workspace" => tr("Workspace").into(),
                "document" => titled("Document", "Document: {title}"),
                "initiative" => titled("Initiative", "Initiative: {title}"),
                "project" => titled("Project", "Project: {title}"),
                "route" => titled("Route", "Route: {title}"),
                "team" => titled("Team", "Team: {title}"),
                _ => text("resourceTitle").map_or(saved_view.into(), |title| {
                    tf("View: {title}", &[("title", title)])
                }),
            },
        ),
        "notion" => (
            workspace("Notion"),
            match kind {
                "workspace" => tr("Workspace").into(),
                "database" => titled("Database", "Database: {title}"),
                _ => titled("Page", "Page: {title}"),
            },
        ),
        "google" => {
            let (header, subline) = match kind {
                "document" => ("Google Docs", tr("Document")),
                "spreadsheet" => ("Google Sheets", tr("Spreadsheet")),
                "presentation" => ("Google Slides", tr("Presentation")),
                "form" => ("Google Forms", tr("Form")),
                "folder" => ("Google Drive", tr("Folder")),
                _ => ("Google Drive", tr("File")),
            };
            (header.into(), subline.into())
        }
        "figma" => (
            "Figma".into(),
            match kind {
                "board" => titled("FigJam board", "FigJam board: {title}"),
                "prototype" => titled("Prototype", "Prototype: {title}"),
                "slides" => titled("Slides", "Slides: {title}"),
                _ => titled("Design file", "Design file: {title}"),
            },
        ),
        "atlassian" => match kind {
            "jira_issue" => (
                workspace("Jira"),
                text("resourceId")
                    .map_or(tr("Jira issue").into(), |id| tf("Jira {id}", &[("id", id)])),
            ),
            "confluence_space" => (
                workspace("Confluence"),
                text("resourceId").map_or(tr("Confluence space").into(), |id| {
                    tf("Confluence space {id}", &[("id", id)])
                }),
            ),
            _ => (
                workspace("Confluence"),
                text("resourceTitle").map_or(tr("Confluence page").into(), |title| {
                    tf("Confluence: {title}", &[("title", title)])
                }),
            ),
        },
        provider => {
            let header = match provider {
                "airtable" => "Airtable",
                "asana" => "Asana",
                "calendly" => "Calendly",
                "dropbox" => "Dropbox",
                "loom" => "Loom",
                "miro" => "Miro",
                "trello" => "Trello",
                "zoom" => "Zoom",
                _ => return (text("url").unwrap_or(provider).into(), String::new()),
            };
            let subline = match kind {
                "base" => tr("Base").into(),
                "board" => titled("Board", "Board: {title}"),
                "card" => titled("Card", "Card: {title}"),
                "event" => titled("Event", "Event: {title}"),
                "file" => titled("File", "File: {title}"),
                "folder" => tr("Folder").into(),
                "meeting" => numbered("Meeting", "Meeting {id}"),
                "project" => numbered("Project", "Project {id}"),
                "recording" => tr("Recording").into(),
                "share" => tr("Shared view").into(),
                "table" => tr("Table").into(),
                "task" => numbered("Task", "Task {id}"),
                "video" => tr("Video").into(),
                _ => saved_view.into(),
            };
            (header.into(), subline)
        }
    }
}

pub fn label(attrs: &Value) -> String {
    label_for_locale(attrs, crate::i18n::SOURCE_LOCALE)
}

pub fn label_for_locale(attrs: &Value, locale: &'static str) -> String {
    let (header, subline) = display_parts_for_locale(attrs, locale);
    format!("{header} {subline}")
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Mark {
    Checkbox,
    Muted(&'static str),
    Text(&'static str),
    Brand(&'static str, u32),
    Color(&'static str),
}

fn mark(attrs: &Value) -> Mark {
    let kind = attrs["kind"].as_str().unwrap_or_default();
    match attrs["provider"].as_str().unwrap_or("github") {
        "github" if matches!(kind, "issue" | "pull_request") => Mark::Checkbox,
        "github" => Mark::Muted("editor/GithubLogo.svg"),
        "linear" => Mark::Muted("editor/LinearLogo.svg"),
        "notion" => Mark::Muted("editor/NotionLogo.svg"),
        "google" => Mark::Text("editor/GoogleLogo.svg"),
        "figma" => Mark::Text("editor/FigmaLogo.svg"),
        "discord" => Mark::Brand("editor/DiscordLogo.svg", 0x5865f2),
        "loom" => Mark::Brand("editor/LoomLogo.svg", 0x625df5),
        "dropbox" => Mark::Brand("editor/DropboxLogo.svg", 0x0061ff),
        "slack" => Mark::Color("editor/SlackLogo.svg"),
        "atlassian" => Mark::Color("editor/AtlassianLogo.svg"),
        "asana" => Mark::Color("editor/AsanaLogo.svg"),
        "trello" => Mark::Color("editor/TrelloLogo.svg"),
        "airtable" => Mark::Color("editor/AirtableLogo.svg"),
        "miro" => Mark::Color("editor/MiroLogo.svg"),
        "zoom" => Mark::Color("editor/ZoomLogo.svg"),
        "calendly" => Mark::Color("editor/CalendlyLogo.svg"),
        _ => Mark::Muted("editor/GithubLogo.svg"),
    }
}

fn attrs(node: &NodeRef) -> &Value {
    node.fields.get("attrs").unwrap_or(&Value::Null)
}

fn issue_path(node: &NodeRef) -> Option<String> {
    let attrs = attrs(node);
    if node.kind() != "appLink"
        || attrs["provider"] != "github"
        || !matches!(attrs["kind"].as_str(), Some("issue" | "pull_request"))
    {
        return None;
    }
    Some(format!(
        "/repos/{}/{}/issues/{}",
        attrs["owner"].as_str().filter(|owner| !owner.is_empty())?,
        attrs["repo"].as_str().filter(|repo| !repo.is_empty())?,
        attrs["number"].as_u64().filter(|number| *number > 0)?
    ))
}

#[derive(Default)]
struct GithubStates(HashMap<String, Option<bool>>);

impl Global for GithubStates {}

pub fn load_states<'a>(
    rows: impl IntoIterator<Item = &'a Arc<Row>>,
    runtime: &RuntimeHandle,
    cx: &mut Context<EditorPane>,
) {
    for path in rows
        .into_iter()
        .flat_map(|row| &row.spans)
        .filter_map(|span| issue_path(&span.node))
    {
        let states = &mut cx.default_global::<GithubStates>().0;
        if states.contains_key(&path) {
            continue;
        }
        states.insert(path.clone(), None);
        let github = crate::workspace::task::github(runtime, cx);
        cx.spawn(async move |pane, cx| {
            let done = github.get(path.clone()).await.ok().map(|issue| {
                issue["state"] == "closed" || !issue["pull_request"]["merged_at"].is_null()
            });
            let _ = pane.update(cx, |_, cx| {
                cx.default_global::<GithubStates>().0.insert(path, done);
                cx.notify();
            });
        })
        .detach();
    }
}

fn done(node: &NodeRef, cx: &App) -> bool {
    issue_path(node)
        .and_then(|path| cx.try_global::<GithubStates>()?.0.get(&path).copied())
        .flatten()
        .unwrap_or(false)
}

pub struct Chip {
    position: usize,
    units: usize,
    mark: Mark,
    done: bool,
    header: ShapedLine,
    subline: ShapedLine,
}

pub fn reserve(
    row: Arc<Row>,
    run: &TextRun,
    font_size: Pixels,
    colors: Theme,
    window: &Window,
    cx: &App,
) -> (Arc<Row>, Vec<Chip>) {
    if !row.spans.iter().any(|span| span.node.kind() == "appLink") {
        return (row, Vec::new());
    }
    let text_system = window.text_system().clone();
    let shape = |text: String, size: Pixels, weight: FontWeight, color: Hsla| {
        let mut font = run.font.clone();
        font.weight = weight;
        let len = text.len();
        text_system.shape_line(
            text.into(),
            size,
            &[TextRun {
                len,
                font,
                color,
                background_color: None,
                underline: None,
                strikethrough: None,
            }],
            None,
        )
    };
    let space = shape(
        NO_BREAK_SPACE.into(),
        font_size,
        run.font.weight,
        colors.foreground,
    )
    .width
    .max(px(1.));
    let mut text = String::new();
    let mut spans = Vec::with_capacity(row.spans.len());
    let mut chips = Vec::new();
    for span in &row.spans {
        let start = text.len();
        if span.node.kind() == "appLink" {
            let attrs = attrs(&span.node);
            let (header, subline) =
                display_parts_for_locale(attrs, crate::i18n::current_locale(cx));
            let chip = Chip {
                position: span.position,
                units: span.units,
                mark: mark(attrs),
                done: done(&span.node, cx),
                header: shape(header, px(14.), MEDIUM, colors.foreground),
                subline: shape(
                    subline,
                    px(12.),
                    FontWeight::NORMAL,
                    colors.muted_foreground,
                ),
            };
            let count = (f32::from(chip.width()) / f32::from(space)).round().max(1.) as usize;
            text.push_str(&NO_BREAK_SPACE.repeat(count));
            chips.push(chip);
        } else {
            text.push_str(&row.text[span.bytes.clone()]);
        }
        spans.push(Span {
            bytes: start..text.len(),
            ..span.clone()
        });
    }
    let row = Row {
        text: text.into(),
        spans,
        ..(*row).clone()
    };
    (Arc::new(row), chips)
}

impl Chip {
    fn width(&self) -> Pixels {
        let mark = if self.mark == Mark::Checkbox {
            20.
        } else {
            14.
        };
        px(2. + 16. + mark + 6. + 6.) + self.header.width + self.subline.width
    }
}

fn bounds(layout: &VisibleLayout, position: usize, units: usize) -> Option<Bounds<Pixels>> {
    let start = layout.block_start + layout.row.start + position;
    let line = layout.bounds_for(start..start + units)?;
    let height = px(HEIGHT);
    Some(Bounds::new(
        point(
            line.left(),
            line.top() + (layout.layout.line_height() - height) / 2.,
        ),
        size(line.size.width, height),
    ))
}

pub fn chip_at<'a>(
    layouts: impl IntoIterator<Item = &'a VisibleLayout>,
    point: Point<Pixels>,
) -> Option<usize> {
    layouts.into_iter().find_map(|layout| {
        layout
            .row
            .spans
            .iter()
            .filter(|span| span.node.kind() == "appLink")
            .find(|span| {
                bounds(layout, span.position, span.units)
                    .is_some_and(|bounds| bounds.contains(&point))
            })
            .map(|span| layout.block_start + layout.row.start + span.position)
    })
}

pub fn paint(layout: VisibleLayout, chips: Vec<Chip>, colors: Theme) -> impl IntoElement {
    canvas(
        move |_, window, _| {
            chips
                .into_iter()
                .filter_map(|chip| {
                    let bounds = bounds(&layout, chip.position, chip.units)?;
                    Some((window.insert_hitbox(bounds, HitboxBehavior::Normal), chip))
                })
                .collect::<Vec<_>>()
        },
        move |_, chips, window, cx| {
            for (hitbox, chip) in chips {
                paint_chip(&hitbox, &chip, colors, window, cx);
            }
        },
    )
    .absolute()
    .size_full()
    .top_0()
    .left_0()
}

fn paint_chip(hitbox: &Hitbox, chip: &Chip, colors: Theme, window: &mut Window, cx: &mut App) {
    let hovered = hitbox.is_hovered(window);
    window.set_cursor_style(CursorStyle::PointingHand, hitbox);
    window.on_mouse_event({
        let hitbox = hitbox.clone();
        move |_: &MouseMoveEvent, phase, window, _| {
            if phase == DispatchPhase::Bubble && hitbox.is_hovered(window) != hovered {
                window.refresh();
            }
        }
    });
    let bounds = hitbox.bounds;
    window.paint_quad(
        quad(
            bounds,
            radius::clamped_quad_radii(radius::FULL, bounds.size),
            if hovered {
                colors.accent
            } else {
                colors.muted.opacity(0.35)
            },
            px(1.),
            colors.border.opacity(0.6),
            BorderStyle::Solid,
        )
        .corner_smoothing(radius::SMOOTHING),
    );
    let middle = bounds.center().y;
    let mut x = bounds.left() + px(9.);
    let square = |x: Pixels, side: f32| {
        Bounds::new(point(x, middle - px(side / 2.)), size(px(side), px(side)))
    };
    match chip.mark {
        Mark::Checkbox => {
            let (fill, border) = if chip.done {
                (colors.muted_foreground, colors.muted_foreground)
            } else {
                (colors.card, colors.border)
            };
            let checkbox = square(x, 20.);
            window.paint_quad(
                quad(
                    checkbox,
                    radius::clamped_quad_radii(radius::SM, checkbox.size),
                    fill,
                    px(2.),
                    border,
                    BorderStyle::Solid,
                )
                .corner_smoothing(radius::SMOOTHING),
            );
            if chip.done {
                let _ = window.paint_svg(
                    square(x + px(3.), 14.),
                    "editor/CheckIcon.svg".into(),
                    None,
                    TransformationMatrix::unit(),
                    colors.primary_foreground,
                    cx,
                );
            }
            x += px(20.);
        }
        Mark::Muted(path) | Mark::Text(path) | Mark::Brand(path, _) => {
            let color = match chip.mark {
                Mark::Brand(_, color) => rgb(color).into(),
                Mark::Text(_) => colors.foreground,
                _ => colors.muted_foreground,
            };
            let _ = window.paint_svg(
                square(x, 14.),
                path.into(),
                None,
                TransformationMatrix::unit(),
                color,
                cx,
            );
            x += px(14.);
        }
        Mark::Color(path) => {
            if let Some(Ok(image)) =
                window.use_asset::<ImgResourceLoader>(&Resource::Embedded(path.into()), cx)
            {
                let target = square(x, 14.);
                let _ = window.paint_image(target, target, Default::default(), image, 0, false);
            }
            x += px(14.);
        }
    }
    x += px(6.);
    let baseline = |line: &ShapedLine, height: Pixels| {
        (height - line.ascent - line.descent) / 2. + line.ascent
    };
    let top = middle - px(7.);
    let header_baseline = top + baseline(&chip.header, px(14.));
    let _ = chip
        .header
        .paint(point(x, top), px(14.), TextAlign::Left, None, window, cx);
    x += chip.header.width + px(6.);
    let _ = chip.subline.paint(
        point(x, header_baseline - baseline(&chip.subline, px(12.))),
        px(12.),
        TextAlign::Left,
        None,
        window,
        cx,
    );
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::display_parts_for_locale;

    #[test]
    fn link_chip_sublines_follow_the_display_locale_instead_of_english() {
        let attrs = json!({"provider": "zoom", "kind": "recording"});
        let (header, subline) = display_parts_for_locale(&attrs, "zh");
        assert_eq!(header, "Zoom");
        assert_ne!(subline, "Recording");
        assert_eq!(subline, crate::i18n::t_static("zh", "Recording"));
    }

    #[test]
    fn saved_view_chips_do_not_borrow_the_view_menu_translation() {
        let attrs = json!({"provider": "linear", "kind": "view", "workspace": "Acme"});
        assert_eq!(display_parts_for_locale(&attrs, "en").1, "View");
        let menu = crate::i18n::t_static("de", "View");
        assert_ne!(menu, "View");
        assert_ne!(display_parts_for_locale(&attrs, "de").1, menu);
    }
}
