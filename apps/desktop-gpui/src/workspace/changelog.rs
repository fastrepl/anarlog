//! Shipping's changelog tab (`changelog/{index,data,source}.tsx`): "What's new in X?", the
//! release notes styled like `@anlg/changelog`, external links and a close button.

use std::{ops::Range, sync::Arc};

use anlg_http::ANARLOG_USER_AGENT;
use futures::future::BoxFuture;
use gpui::{
    AnyElement, App, ClipboardItem, Context, FocusHandle, Focusable, FontStyle, FontWeight,
    HighlightStyle, Hsla, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    Render, SharedString, StrikethroughStyle, StyledText, UnderlineStyle, WeakEntity, Window, div,
    prelude::*, px, rgb, rgba,
};

use super::shell::WorkspaceView;
use crate::{
    chat::markdown::{self, Block, CODE_PAD, Inline},
    ui::{
        a11y::Accessible,
        selectable_text::{self, CodePillStyle, SelectionRender, TextSelection, code_pill_style},
        theme::{Theme, monospace_font, radius, theme},
    },
};

/// The newest `packages/changelog/content/desktop/<version>.md`, bundled by `build.rs`.
pub const BUNDLED_VERSION: &str = env!("ANLG_CHANGELOG_VERSION");
const BUNDLED: &str = include_str!(concat!(env!("OUT_DIR"), "/changelog.md"));

/// The release this build is: `APP_VERSION`, which the bundle and updater report and shipping
/// records as last seen, else `VITE_APP_VERSION`, else the newest bundled notes, as shipping's
/// changelog plugin picks `latestVersion`.
pub fn current_version() -> &'static str {
    release_version(option_env!("APP_VERSION"), option_env!("VITE_APP_VERSION"))
}

fn release_version(app: Option<&'static str>, vite: Option<&'static str>) -> &'static str {
    [app, vite]
        .into_iter()
        .flatten()
        .find(|version| !version.is_empty())
        .unwrap_or(BUNDLED_VERSION)
}

/// Release notes for a version that is not bundled: the raw file or GitHub release body,
/// `None` when there is none. Tests pass a fixture; the app fetches `url`.
pub type Fetch = Arc<dyn Fn(String) -> BoxFuture<'static, Option<String>> + Send + Sync>;

fn semver(version: &str) -> bool {
    let parts: Vec<&str> = version.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

/// `changelog/source.ts`.
pub fn url(version: &str) -> Option<String> {
    if let Some((release, build)) = version.split_once("-nightly.")
        && semver(release)
        && !build.is_empty()
        && build.bytes().all(|b| b.is_ascii_digit())
    {
        return Some(format!(
            "https://api.github.com/repos/fastrepl/anarlog/releases/tags/desktop_nightly_v{version}"
        ));
    }
    semver(version).then(|| {
        format!(
            "https://raw.githubusercontent.com/fastrepl/anarlog/main/packages/changelog/content/desktop/{version}.md"
        )
    })
}

/// Fetches `url(version)` on the runtime's service executor.
pub fn http(runtime: desktop_runtime::RuntimeHandle) -> Fetch {
    Arc::new(move |version: String| {
        let reply = runtime.service(move |services| async move {
            let Some(url) = url(&version) else {
                return Ok(None);
            };
            let fetch = async {
                let response = reqwest::Client::new()
                    .get(url)
                    .header("User-Agent", ANARLOG_USER_AGENT)
                    .send()
                    .await
                    .ok()
                    .filter(|response| response.status().is_success())?;
                if version.contains("-nightly.") {
                    let release: serde_json::Value = response.json().await.unwrap_or_default();
                    return release["body"].as_str().map(str::to_owned);
                }
                response.text().await.ok()
            };
            tokio::select! {
                _ = services.shutdown_requested.cancelled() => Err(desktop_runtime::ServiceError::Cancelled),
                body = fetch => Ok(body),
            }
        });
        Box::pin(async move {
            match reply {
                Ok(reply) => reply.receive().await.ok().flatten(),
                Err(_) => None,
            }
        })
    })
}

/// `processContent`: the notes without their frontmatter.
pub fn body(raw: &str) -> &str {
    let trimmed = raw.trim();
    let Some(rest) = trimmed.strip_prefix("---") else {
        return trimmed;
    };
    let rest = rest.trim_start_matches([' ', '\t']);
    let Some(rest) = rest.strip_prefix('\n') else {
        return trimmed;
    };
    match rest.find("\n---") {
        Some(end)
            if rest[end + 4..]
                .trim_start_matches([' ', '\t'])
                .starts_with('\n') =>
        {
            rest[end + 4..].trim()
        }
        _ => trimmed,
    }
}

enum Piece {
    Markdown(Vec<Block>),
    Banner {
        title: Option<String>,
        variant: String,
        blocks: Vec<Block>,
    },
}

fn attribute(tag: &str, name: &str) -> Option<String> {
    let start = tag.find(&format!("{name}=\""))? + name.len() + 2;
    let end = tag[start..].find('"')? + start;
    Some(tag[start..end].to_owned())
}

/// Markdown with `@anlg/changelog`'s `<banner title variant>` blocks split out.
fn pieces(content: &str) -> Vec<Piece> {
    let mut pieces = Vec::new();
    let mut rest = content;
    while let Some(start) = rest.find("<banner") {
        let Some(open_end) = rest[start..].find('>').map(|end| start + end) else {
            break;
        };
        let Some(close) = rest[open_end..].find("</banner>").map(|end| open_end + end) else {
            break;
        };
        pieces.push(Piece::Markdown(markdown::parse(&rest[..start])));
        let tag = &rest[start..open_end];
        pieces.push(Piece::Banner {
            title: attribute(tag, "title"),
            variant: attribute(tag, "variant").unwrap_or_else(|| "default".into()),
            blocks: markdown::parse(rest[open_end + 1..close].trim()),
        });
        rest = &rest[close + "</banner>".len()..];
    }
    pieces.push(Piece::Markdown(markdown::parse(rest)));
    pieces
}

enum Content {
    Loading,
    Ready(Option<Arc<Vec<Piece>>>),
}

pub struct ChangelogView {
    version: SharedString,
    content: Content,
    workspace: WeakEntity<WorkspaceView>,
    focus: FocusHandle,
    selection: TextSelection,
}

impl ChangelogView {
    pub fn new(
        version: SharedString,
        fetch: Fetch,
        workspace: WeakEntity<WorkspaceView>,
        cx: &mut Context<Self>,
    ) -> Self {
        let content = if version.as_ref() == BUNDLED_VERSION && !BUNDLED.trim().is_empty() {
            Content::Ready(Some(Arc::new(pieces(body(BUNDLED)))))
        } else {
            let request = fetch(version.to_string());
            cx.spawn(async move |this, cx| {
                let raw = request.await;
                let _ = this.update(cx, |this, cx| {
                    this.content = Content::Ready(
                        raw.filter(|raw| !body(raw).is_empty())
                            .map(|raw| Arc::new(pieces(body(&raw)))),
                    );
                    this.selection.reset();
                    cx.notify();
                });
            })
            .detach();
            Content::Loading
        };
        Self {
            version,
            content,
            workspace,
            focus: cx.focus_handle(),
            selection: TextSelection::new(),
        }
    }

    fn key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let modifiers = event.keystroke.modifiers;
        let key = event.keystroke.key.as_str();
        if modifiers.secondary(cx) && !modifiers.alt && !modifiers.shift {
            match key {
                "c" => {
                    if let Some(text) = self.selection.selected_text() {
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                        cx.stop_propagation();
                    }
                    return;
                }
                "a" => {
                    if self.selection.select_all() {
                        cx.stop_propagation();
                        cx.notify();
                    }
                    return;
                }
                _ => {}
            }
        }
        if key == "escape" && !modifiers.modified() && self.selection.clear() {
            cx.stop_propagation();
            cx.notify();
        }
    }

    #[cfg(test)]
    fn loaded(&self) -> Option<bool> {
        match &self.content {
            Content::Loading => None,
            Content::Ready(content) => Some(content.is_some()),
        }
    }
}

impl Focusable for ChangelogView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

struct Palette {
    colors: Theme,
    dark: bool,
    mono: SharedString,
    selection: SelectionRender,
    code_pill: CodePillStyle,
}

impl Palette {
    /// `text-[#374151] dark:text-[#e7e5e4]`.
    fn strong(&self) -> Hsla {
        if self.dark {
            rgb(0xe7e5e4).into()
        } else {
            rgb(0x374151).into()
        }
    }

    /// `text-blue-600 dark:text-blue-400`.
    fn link(&self) -> Hsla {
        if self.dark {
            rgb(0x51a2ff).into()
        } else {
            rgb(0x155dfc).into()
        }
    }
}

fn plain_text(text: &str, id: String, palette: &Palette) -> AnyElement {
    let element_id = SharedString::from(id);
    let shared = SharedString::from(text.to_owned());
    let element = selectable_text::element(
        element_id.clone(),
        shared.clone(),
        StyledText::new(shared.clone()),
        Some(&palette.selection),
        None,
        Vec::new(),
    );
    div()
        .id(element_id)
        .min_w_0()
        .when(!shared.is_empty(), |el| el.a11y_text(shared))
        .child(element)
        .into_any_element()
}

struct StyledRuns {
    highlights: Vec<(Range<usize>, HighlightStyle)>,
    mono: Vec<(Range<usize>, SharedString)>,
}

fn styled_runs(
    inline: &Inline,
    dark: bool,
    strong: Hsla,
    link: Hsla,
    mono_family: &SharedString,
) -> StyledRuns {
    let highlights = inline
        .spans
        .iter()
        .flat_map(|span| {
            // Keep inline-code padding in the proportional sans font so monospace shaping never
            // inflates thin spaces into full character cells.
            let pad = if span.code {
                CODE_PAD.len().min(span.range.len() / 2)
            } else {
                0
            };
            let (start, end) = (span.range.start, span.range.end);
            let mut style = HighlightStyle::default();
            if span.bold {
                style.font_weight = Some(FontWeight::SEMIBOLD);
                style.color = Some(strong);
            }
            if span.italic {
                style.font_style = Some(FontStyle::Italic);
            }
            if span.strike {
                style.strikethrough = Some(StrikethroughStyle {
                    thickness: px(1.),
                    color: None,
                });
            }
            if span.code {
                style.color = Some(if dark {
                    rgb(0xe7e5e4).into()
                } else {
                    gpui::black()
                });
            }
            if span.link.is_some() {
                style.color = Some(link);
                style.underline = Some(UnderlineStyle {
                    thickness: px(1.),
                    color: Some(if dark {
                        rgba(0x2b7fff80).into()
                    } else {
                        rgba(0x51a2ff66).into()
                    }),
                    wavy: false,
                });
            }
            if pad > 0 {
                vec![
                    (start..start + pad, HighlightStyle::default()),
                    (start + pad..end - pad, style),
                    (end - pad..end, HighlightStyle::default()),
                ]
            } else {
                vec![(span.range.clone(), style)]
            }
        })
        .collect::<Vec<_>>();
    let mono = inline
        .spans
        .iter()
        .filter(|span| span.code)
        .map(|span| {
            let pad = CODE_PAD.len().min(span.range.len() / 2);
            (
                span.range.start + pad..span.range.end - pad,
                mono_family.clone(),
            )
        })
        .collect::<Vec<_>>();
    StyledRuns { highlights, mono }
}

fn styled(inline: &Inline, id: String, base: Hsla, palette: &Palette) -> AnyElement {
    let StyledRuns { highlights, mono } = styled_runs(
        inline,
        palette.dark,
        palette.strong(),
        palette.link(),
        &palette.mono,
    );
    let code_ranges: Vec<Range<usize>> = inline
        .spans
        .iter()
        .filter(|span| span.code)
        .map(|span| span.range.clone())
        .collect();
    let links: Vec<(Range<usize>, SharedString)> = inline
        .spans
        .iter()
        .filter_map(|span| Some((span.range.clone(), SharedString::from(span.link.clone()?))))
        .collect();
    let shared = SharedString::from(inline.text.clone());
    let text = StyledText::new(shared.clone())
        .with_highlights(highlights)
        .with_font_family_overrides(mono);
    let code = (!code_ranges.is_empty()).then(|| selectable_text::CodeSpans {
        ranges: code_ranges,
        pad_ranges: inline.pad_ranges(),
        pill: palette.code_pill,
    });
    let element_id = SharedString::from(id);
    let accessible_text = SharedString::from(inline.plain_text());
    let element = selectable_text::element(
        element_id.clone(),
        shared,
        text,
        Some(&palette.selection),
        code,
        links,
    );
    div()
        .id(element_id)
        .min_w_0()
        .when(!accessible_text.is_empty(), |el| {
            el.a11y_text(accessible_text)
        })
        .text_color(base)
        .child(element)
        .into_any_element()
}

/// One block with the component classes of `@anlg/changelog` (`mb-1` blocks, `mt-4` headings).
fn block(item: &Block, id: &str, palette: &Palette) -> AnyElement {
    let foreground = palette.colors.foreground;
    match item {
        Block::Paragraph(inline) => div()
            .line_height(px(20.))
            .child(styled(inline, id.into(), foreground, palette))
            .into_any_element(),
        Block::Heading(level, inline) => {
            let (size, line) = match level {
                1 => (16., 24.),
                6 => (12., 16.),
                _ => (14., 20.),
            };
            div()
                .min_h(px(24.))
                .text_size(px(size))
                .line_height(px(line))
                .font_weight(FontWeight::SEMIBOLD)
                .child(styled(inline, id.into(), palette.strong(), palette))
                .into_any_element()
        }
        Block::List {
            ordered,
            start,
            items,
        } => div()
            .flex()
            .flex_col()
            .gap_1()
            // List items inherit the body's 1.5 line height.
            .line_height(px(24.))
            .children(items.iter().enumerate().map(|(index, item)| {
                let marker = if *ordered {
                    format!("{}.", *start + index as u64)
                } else {
                    "•".into()
                };
                div()
                    .flex()
                    .child(
                        div()
                            .w(px(24.))
                            .flex_shrink_0()
                            .flex()
                            .justify_end()
                            .pr(px(7.))
                            .child(marker),
                    )
                    .child(div().flex_1().min_w_0().flex().flex_col().gap_1().children(
                        item.blocks.iter().enumerate().map(|(child, nested)| {
                            let id = format!("{id}-{index}-{child}");
                            match nested {
                                // A tight list item's text inherits the body line height.
                                Block::Paragraph(inline) => styled(inline, id, foreground, palette),
                                nested => block(nested, &id, palette),
                            }
                        }),
                    ))
            }))
            .into_any_element(),
        Block::Quote(blocks) => div()
            .pl_2()
            .border_l(px(3.))
            .border_color(if palette.dark {
                Hsla::from(rgb(0xa8a29e))
            } else {
                gpui::black()
            })
            .flex()
            .flex_col()
            .gap_1()
            .children(
                blocks
                    .iter()
                    .enumerate()
                    .map(|(index, nested)| block(nested, &format!("{id}-{index}"), palette)),
            )
            .into_any_element(),
        Block::Code { code, .. } => div()
            .p_3()
            .rounded(radius::LG)
            .border_1()
            .border_color(palette.colors.border)
            .font_family(palette.mono.clone())
            .text_size(px(13.6))
            .child(plain_text(code, format!("{id}-code"), palette))
            .into_any_element(),
        Block::Rule => div().h(px(1.)).bg(palette.colors.border).into_any_element(),
        Block::Table { header, rows } => div()
            .flex()
            .flex_col()
            .text_sm()
            .children(
                std::iter::once(header)
                    .chain(rows)
                    .enumerate()
                    .map(|(row, cells)| {
                        div().flex().gap_4().children(cells.iter().enumerate().map(
                            |(cell, inline)| {
                                div().flex_1().child(styled(
                                    inline,
                                    format!("{id}-{row}-{cell}"),
                                    foreground,
                                    palette,
                                ))
                            },
                        ))
                    }),
            )
            .into_any_element(),
    }
}

/// Top-level blocks stacked with collapsed CSS margins: 4px after each block, 16px above a
/// heading that is not first.
fn blocks(blocks: &[Block], id: &str, palette: &Palette) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .children(blocks.iter().enumerate().map(|(index, item)| {
            let top = match (index, item) {
                (0, _) => 0.,
                (_, Block::Heading(..)) => 16.,
                _ => 4.,
            };
            div()
                .mt(px(top))
                .child(block(item, &format!("{id}-{index}"), palette))
        }))
}

fn banner(
    title: Option<&str>,
    variant: &str,
    content: &[Block],
    id: &str,
    palette: &Palette,
) -> gpui::Div {
    let dark = palette.dark;
    let (border, background, text): (Hsla, Hsla, Hsla) = match variant {
        "warning" if dark => (
            rgb(0x973c00).into(),
            rgba(0x46190166).into(),
            rgb(0xfef3c6).into(),
        ),
        "warning" => (
            rgb(0xffd230).into(),
            rgb(0xfffbeb).into(),
            rgb(0x7b3306).into(),
        ),
        "info" if dark => (
            rgb(0x193cb8).into(),
            rgba(0x16245666).into(),
            rgb(0xdbeafe).into(),
        ),
        "info" => (
            rgb(0x8ec5ff).into(),
            rgb(0xeff6ff).into(),
            rgb(0x1c398e).into(),
        ),
        _ => (
            palette.colors.border,
            palette.colors.muted,
            palette.colors.foreground,
        ),
    };
    div()
        .px_5()
        .pt_4()
        .pb_4()
        .rounded(radius::LG)
        .border_1()
        .border_color(border)
        .bg(background)
        .text_color(text)
        .when_some(title, |view, title| {
            view.child(
                div()
                    .mb_1()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(plain_text(title, format!("{id}-title"), palette)),
            )
        })
        .child(div().text_sm().child(blocks(content, id, palette)))
}

impl Render for ChangelogView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if matches!(self.content, Content::Ready(Some(_))) {
            self.selection.prepare_render();
        } else {
            self.selection.reset();
        }
        let colors = theme(window);
        let dark = crate::ui::theme::is_dark(window);
        let palette = Palette {
            colors,
            dark,
            mono: monospace_font(cx),
            selection: self.selection.render(),
            code_pill: code_pill_style(&colors, dark),
        };
        let notice = |text: &'static str| {
            div()
                .text_color(colors.muted_foreground)
                .line_height(px(24.))
                .child(text)
                .into_any_element()
        };
        let body = match &self.content {
            Content::Loading => notice(crate::i18n::t("Loading...", cx)),
            Content::Ready(None) => notice(crate::i18n::t(
                "No changelog available for this version.",
                cx,
            )),
            Content::Ready(Some(pieces)) => div()
                .flex()
                .flex_col()
                .children(pieces.iter().enumerate().map(|(index, piece)| {
                    let id = format!("changelog-{index}");
                    match piece {
                        Piece::Markdown(content) => blocks(content, &id, &palette),
                        Piece::Banner {
                            title,
                            variant,
                            blocks: content,
                        } => div().mb_2().child(banner(
                            title.as_deref(),
                            variant,
                            content,
                            &id,
                            &palette,
                        )),
                    }
                }))
                .into_any_element(),
        };
        let workspace = self.workspace.clone();
        div()
            .size_full()
            .flex()
            .flex_col()
            .text_base()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key_down))
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, window, cx| {
                if event.pressed_button != Some(MouseButton::Left) {
                    if this.selection.finish_drag() {
                        cx.notify();
                    }
                } else if this.selection.drag(event.position, window) {
                    cx.notify();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, event: &MouseUpEvent, window, cx| {
                    let dragged = this.selection.finish_drag();
                    if !dragged
                        && let Some(url) = this.selection.take_clicked_link(event.position, window)
                    {
                        this.selection.schedule_activation(cx, move |_, cx| {
                            cx.open_url(&url);
                        });
                    }
                    cx.notify();
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.selection.finish_drag();
                    this.selection.clear_pending_click();
                    cx.notify();
                }),
            )
            .child({
                let title_bar = workspace
                    .upgrade()
                    .and_then(|workspace| workspace.read(cx).title_bar());
                let in_title_bar = title_bar.is_some();
                let header = div()
                    .pr_1()
                    .pl_3()
                    .when_else(
                        in_title_bar,
                        |header| header.flex_1().min_w_0().h_full(),
                        |header| header.flex_shrink_0(),
                    )
                    .child(
                        div()
                            .relative()
                            .when_else(in_title_bar, |row| row.h_full(), |row| row.h_12())
                            .w_full()
                            .flex()
                            .items_center()
                            .child(
                                div()
                                    .absolute()
                                    .top_0()
                                    .bottom_0()
                                    .left_0()
                                    .right(px(70.))
                                    .flex()
                                    .items_center()
                                    .child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .text_xl()
                                            .line_height(px(28.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(colors.foreground)
                                            .child(crate::i18n::tf(
                                                "What's new in {version}?",
                                                &[("version", self.version.as_ref())],
                                                cx,
                                            )),
                                    ),
                            )
                            // Spans the heading too, so double-clicking it zooms.
                            .when(in_title_bar, |row| {
                                row.child(crate::platform::windows::title_area())
                            })
                            .child(
                                div()
                                    .id("changelog-close")
                                    .ml_auto()
                                    .size_7()
                                    .rounded(radius::FULL)
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .text_color(colors.muted_foreground)
                                    .hover(|style| style.bg(colors.accent))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.selection.cancel_pending_activation();
                                        let _ = workspace.update(cx, |workspace, cx| {
                                            workspace.close_current(cx)
                                        });
                                    }))
                                    .child(
                                        gpui::svg()
                                            .path("product/XIcon.svg")
                                            .size(px(16.))
                                            .text_color(colors.muted_foreground),
                                    ),
                            ),
                    );
                match &title_bar {
                    Some(leading) => {
                        super::sidebar::title_bar(leading, header, cx).into_any_element()
                    }
                    None => header.into_any_element(),
                }
            })
            .child(
                div().mt_2().flex_1().min_h_0().overflow_hidden().child(
                    div()
                        .id("changelog-body")
                        .size_full()
                        .overflow_y_scroll()
                        .px_3()
                        .pb_4()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, event: &MouseDownEvent, window, cx| {
                                this.focus.focus(window, cx);
                                this.selection.press(
                                    event.position,
                                    event.click_count,
                                    event.modifiers.shift,
                                    window,
                                );
                                cx.notify();
                            }),
                        )
                        .child(body),
                ),
            )
            .child(self.selection.paint_boundary())
    }
}

impl WorkspaceView {
    /// The changelog tab's view, kept while the tab renders.
    pub(super) fn changelog(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::Entity<ChangelogView> {
        let fetch = http(self.runtime.clone());
        let workspace = cx.weak_entity();
        window.use_keyed_state("changelog", cx, move |_, cx| {
            ChangelogView::new(current_version().into(), fetch, workspace, cx)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changelog_sources_match_shipping() {
        assert_eq!(
            url("1.4.35").as_deref(),
            Some(
                "https://raw.githubusercontent.com/fastrepl/anarlog/main/packages/changelog/content/desktop/1.4.35.md"
            )
        );
        assert!(
            url("1.4.36-nightly.2")
                .unwrap()
                .ends_with("desktop_nightly_v1.4.36-nightly.2")
        );
        assert_eq!(url("1.4"), None);
        assert_eq!(url("dev"), None);
        let raw = "---\ndate: \"2026-11-16\"\nsummary: \"x\"\n---\n\n- First\n";
        assert_eq!(body(raw), "- First");
        assert_eq!(body("---\ndate: x\n---"), "---\ndate: x\n---");
        assert_eq!(body("- No frontmatter\n"), "- No frontmatter");
    }

    /// A build made with only `APP_VERSION`, as `packaging/bundle.py` documents, records the
    /// version its bundle reports.
    #[test]
    fn the_release_version_is_the_one_the_bundle_reports() {
        assert_eq!(release_version(Some("1.5.0"), None), "1.5.0");
        assert_eq!(release_version(Some(""), Some("1.5.0")), "1.5.0");
        assert_eq!(release_version(None, None), BUNDLED_VERSION);
    }

    #[gpui::test]
    fn unbundled_versions_load_through_the_fetch_adapter(cx: &mut gpui::TestAppContext) {
        let fetch: Fetch = Arc::new(|version: String| {
            Box::pin(async move {
                (version == "1.0.0").then(|| "---\ndate: \"2026-01-01\"\n---\n\n- Fixture".into())
            })
        });
        let found = cx.new(|cx| {
            ChangelogView::new("1.0.0".into(), fetch.clone(), WeakEntity::new_invalid(), cx)
        });
        let missing =
            cx.new(|cx| ChangelogView::new("0.0.1".into(), fetch, WeakEntity::new_invalid(), cx));
        cx.run_until_parked();
        assert_eq!(found.read_with(cx, |view, _| view.loaded()), Some(true));
        assert_eq!(missing.read_with(cx, |view, _| view.loaded()), Some(false));
    }

    fn open_changelog<'a>(
        cx: &'a mut gpui::TestAppContext,
        markdown: &'static str,
    ) -> (gpui::Entity<ChangelogView>, &'a mut gpui::VisualTestContext) {
        cx.update(crate::ui::theme::UiFonts::init);
        let fetch: Fetch = Arc::new(move |_| Box::pin(async move { Some(markdown.to_owned()) }));
        let (view, cx) = cx.add_window_view(|_, cx| {
            ChangelogView::new("9.9.9".into(), fetch, WeakEntity::new_invalid(), cx)
        });
        cx.simulate_resize(gpui::size(px(720.), px(480.)));
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
        (view, cx)
    }

    #[gpui::test]
    fn changelog_inline_code_paints_pill_without_widening_pad_and_copies_raw_code(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = open_changelog(
            cx,
            "---\ndate: \"2026-11-30\"\n---\n\n- Upgrade **Soniox 6** (`stt-rt-v6` live) for 10\u{2009}000 users and (`managed_settings.json`).\n",
        );
        cx.simulate_resize(gpui::size(px(1200.), px(480.)));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let painted = view.read_with(cx, |view, _| {
            view.selection
                .current_painted()
                .borrow()
                .iter()
                .find(|painted| painted.text.contains("stt-rt-v6"))
                .cloned()
                .expect("painted bullet containing inline code")
        });

        let code_start = painted.text.find("stt-rt-v6").unwrap();
        let code_end = code_start + "stt-rt-v6".len();
        let pad_start = code_start - CODE_PAD.len();
        let pad_end = code_end + CODE_PAD.len();

        // Monospace font override applies only to the inner code text, keeping CODE_PAD in its
        // own proportional-font runs so monospace cells never inflate surrounding whitespace.
        let blocks = markdown::parse(
            "- Upgrade **Soniox 6** (`stt-rt-v6` live) for 10\u{2009}000 users and (`managed_settings.json`).\n",
        );
        let Block::List { items, .. } = &blocks[0] else {
            panic!("expected bullet list");
        };
        let Block::Paragraph(inline) = &items[0].blocks[0] else {
            panic!("expected bullet paragraph");
        };
        let mono_family = SharedString::from("Mono");
        let StyledRuns { highlights, mono } = styled_runs(
            inline,
            false,
            rgb(0x374151).into(),
            rgb(0x155dfc).into(),
            &mono_family,
        );
        assert_eq!(
            mono.iter()
                .map(|(range, _)| &inline.text[range.clone()])
                .collect::<Vec<_>>(),
            vec!["stt-rt-v6", "managed_settings.json"]
        );
        assert!(
            highlights
                .iter()
                .any(|(range, _)| *range == (pad_start..code_start))
        );
        assert!(
            highlights
                .iter()
                .any(|(range, _)| *range == (code_start..code_end))
        );
        assert!(
            highlights
                .iter()
                .any(|(range, _)| *range == (code_end..pad_end))
        );
        assert!(
            mono.iter()
                .all(|(range, _)| !range.contains(&pad_start) && !range.contains(&code_end))
        );

        // Verify the rendered GPUI scene quads directly against the laid-out code token rects.
        // GPUI splits each rounded bordered quad into four border/corner strip quads sharing the
        // same outer `bounds`, so deduplicate by bounds to inspect each painted pill.
        let bullet_bounds = painted.layout.bounds();
        let (scale, quads) = cx.update(|window, _| (window.scale_factor(), window.painted_quads()));
        let mut pills: Vec<gpui::Bounds<gpui::Pixels>> = Vec::new();
        for quad in quads {
            if quad.corner_radii.top_left.as_f32() <= 0. || quad.border_widths.top.as_f32() <= 0. {
                continue;
            }
            let rect = gpui::Bounds::new(
                gpui::point(
                    px(quad.bounds.origin.x.as_f32() / scale),
                    px(quad.bounds.origin.y.as_f32() / scale),
                ),
                gpui::size(
                    px(quad.bounds.size.width.as_f32() / scale),
                    px(quad.bounds.size.height.as_f32() / scale),
                ),
            );
            if !rect.intersect(&bullet_bounds).is_empty() && !pills.contains(&rect) {
                pills.push(rect);
            }
        }
        pills.sort_by(|a, b| f32::from(a.origin.x).total_cmp(&f32::from(b.origin.x)));
        assert_eq!(
            pills.len(),
            2,
            "expected one painted pill per inline code span"
        );

        let line_height = painted.layout.line_height();
        for (pill, token) in pills.iter().zip(["stt-rt-v6", "managed_settings.json"]) {
            let token_start = painted.text.find(token).unwrap();
            let token_end = token_start + token.len();
            let code_rect =
                selectable_text::layout_byte_rects(&painted.layout, token_start..token_end, false)
                    [0];
            let open_paren_rect = selectable_text::layout_byte_rects(
                &painted.layout,
                token_start - CODE_PAD.len() - 1..token_start - CODE_PAD.len(),
                false,
            )[0];
            assert!(pill.size.width > code_rect.size.width);
            assert!(pill.left() < code_rect.left());
            assert!(pill.right() > code_rect.right());
            assert!(
                pill.left() >= open_paren_rect.right() - px(0.5),
                "pill must not overlap preceding character"
            );
            assert!(pill.size.height > px(0.));
            assert!(pill.size.height < code_rect.size.height);
            assert!(pill.size.height <= line_height);
            assert!(pill.top() >= code_rect.top());
            assert!(pill.bottom() <= code_rect.bottom());
        }

        // Dragging across literal thin-space text and inline code preserves literal `\u{2009}`
        // while stripping synthetic inline-code padding.
        let copy_start = painted.text.find("10\u{2009}000").unwrap();
        let copy_end = painted.text.find("managed_settings.json").unwrap()
            + "managed_settings.json".len()
            + CODE_PAD.len()
            + 1;
        let span_rects =
            selectable_text::layout_byte_rects(&painted.layout, copy_start..copy_end, false);
        let first_rect = span_rects.first().unwrap();
        let last_rect = span_rects.last().unwrap();
        let drag_start = gpui::point(first_rect.left() + px(0.5), first_rect.center().y);
        let drag_end = gpui::point(last_rect.right() - px(0.5), last_rect.center().y);
        cx.simulate_mouse_down(drag_start, MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_move(drag_end, MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_up(drag_end, MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_keystrokes("secondary-c");
        let copied = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .expect("copied inline code and thin space");
        assert_eq!(copied, "10\u{2009}000 users and (managed_settings.json)");
    }

    #[gpui::test]
    fn changelog_drag_selection_copies_across_blocks_while_plain_link_click_opens_url(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = open_changelog(
            cx,
            "---\ndate: \"2026-11-30\"\n---\n\n## Release highlights\n\nRead the [release guide](https://anarlog.so/docs) for details.\n\n```\ncargo test\n```\n\n<banner title=\"Heads up\" variant=\"info\">Restart after updating.</banner>\n",
        );
        let painted = view.read_with(cx, |view, _| {
            view.selection.current_painted().borrow().clone()
        });
        let heading = painted
            .iter()
            .find(|p| p.text.as_ref() == "Release highlights")
            .expect("heading painted");
        let paragraph = painted
            .iter()
            .find(|p| p.text.contains("release guide"))
            .expect("paragraph painted");

        // Cross-block drag starting on the heading and ending inside the link copies text
        // without opening the link.
        let link_start = paragraph.text.find("release guide").unwrap();
        let link_end = link_start + "release guide".len();
        let heading_rect =
            selectable_text::layout_byte_rects(&heading.layout, 0..heading.text.len(), false)[0];
        let link_rect =
            selectable_text::layout_byte_rects(&paragraph.layout, link_start..link_end, false)[0];
        let start = gpui::point(heading_rect.left() + px(1.), heading_rect.center().y);
        let end = gpui::point(link_rect.right() - px(1.), link_rect.center().y);

        cx.simulate_mouse_down(start, MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_move(end, MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_up(end, MouseButton::Left, gpui::Modifiers::none());
        cx.executor()
            .advance_clock(selectable_text::platform_double_click_interval());
        cx.run_until_parked();
        assert_eq!(cx.opened_url(), None);

        cx.simulate_keystrokes("secondary-c");
        let copied = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .expect("copied cross-block selection");
        assert_eq!(copied, "Release highlights\nRead the release guide");

        // Dragging within the link itself selects text and does not open the URL.
        let link_left = gpui::point(link_rect.left() + px(1.), link_rect.center().y);
        let link_right = gpui::point(link_rect.right() - px(1.), link_rect.center().y);
        cx.simulate_mouse_down(link_left, MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_move(link_right, MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_up(link_right, MouseButton::Left, gpui::Modifiers::none());
        cx.executor()
            .advance_clock(selectable_text::platform_double_click_interval());
        cx.run_until_parked();
        assert_eq!(cx.opened_url(), None);

        // Full native two-click sequence (`count 1` down+up then `count 2` down+up) on a link word
        // selects the word without opening the URL.
        let word_pt = selectable_text::layout_byte_rects(
            &paragraph.layout,
            link_start..link_start + "release".len(),
            false,
        )[0]
        .center();
        cx.simulate_event(MouseDownEvent {
            position: word_pt,
            modifiers: gpui::Modifiers::none(),
            button: MouseButton::Left,
            click_count: 1,
            first_mouse: false,
        });
        cx.simulate_event(MouseUpEvent {
            position: word_pt,
            modifiers: gpui::Modifiers::none(),
            button: MouseButton::Left,
            click_count: 1,
        });
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(50));
        cx.run_until_parked();
        cx.simulate_event(MouseDownEvent {
            position: word_pt,
            modifiers: gpui::Modifiers::none(),
            button: MouseButton::Left,
            click_count: 2,
            first_mouse: false,
        });
        cx.simulate_event(MouseUpEvent {
            position: word_pt,
            modifiers: gpui::Modifiers::none(),
            button: MouseButton::Left,
            click_count: 2,
        });
        cx.executor()
            .advance_clock(selectable_text::platform_double_click_interval());
        cx.run_until_parked();
        assert_eq!(cx.opened_url(), None);
        cx.simulate_keystrokes("secondary-c");
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("release".into())
        );

        // Full native triple-click sequence selects the entire paragraph without opening the URL.
        for count in 1..=3 {
            cx.simulate_event(MouseDownEvent {
                position: word_pt,
                modifiers: gpui::Modifiers::none(),
                button: MouseButton::Left,
                click_count: count,
                first_mouse: false,
            });
            cx.simulate_event(MouseUpEvent {
                position: word_pt,
                modifiers: gpui::Modifiers::none(),
                button: MouseButton::Left,
                click_count: count,
            });
            if count < 3 {
                cx.executor()
                    .advance_clock(std::time::Duration::from_millis(40));
                cx.run_until_parked();
            }
        }
        cx.executor()
            .advance_clock(selectable_text::platform_double_click_interval());
        cx.run_until_parked();
        assert_eq!(cx.opened_url(), None);
        cx.simulate_keystrokes("secondary-c");
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("Read the release guide for details.".into())
        );

        // Plain single-click on the link opens the URL once the double-click window elapses.
        let link_center = link_rect.center();
        cx.simulate_mouse_down(link_center, MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_up(link_center, MouseButton::Left, gpui::Modifiers::none());
        assert_eq!(cx.opened_url(), None);
        cx.executor()
            .advance_clock(selectable_text::platform_double_click_interval());
        cx.run_until_parked();
        assert_eq!(cx.opened_url().as_deref(), Some("https://anarlog.so/docs"));

        // Select-all copies every block including code blocks and banners; Escape clears it so
        // Copy leaves the clipboard unchanged.
        cx.simulate_keystrokes("secondary-a");
        cx.simulate_keystrokes("secondary-c");
        let all = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .expect("copied full changelog");
        assert!(all.contains("Release highlights"), "{all}");
        assert!(all.contains("cargo test"), "{all}");
        assert!(all.contains("Heads up"), "{all}");
        assert!(all.contains("Restart after updating."), "{all}");

        cx.simulate_keystrokes("escape");
        cx.update(|_, cx| cx.write_to_clipboard(ClipboardItem::new_string("sentinel".into())));
        cx.simulate_keystrokes("secondary-c");
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("sentinel".into())
        );
    }

    #[test]
    fn changelog_linked_paragraph_exposes_accessible_text_without_code_padding() {
        let markdown = "---\ndate: \"2026-11-30\"\n---\n\n## Release highlights\n\nRead the [release guide](https://anarlog.so/docs) for `stt-rt-v6` and 10\u{2009}000 users.\n\n```\ncargo test\n```\n\n<banner title=\"Heads up\" variant=\"info\">Restart after updating.</banner>\n";
        let fetch: Fetch = Arc::new(move |_| Box::pin(async move { Some(markdown.to_owned()) }));
        let window = crate::ui::a11y::TestA11yWindow::open(
            gpui::size(px(720.), px(480.)),
            |_| {},
            move |_, cx| ChangelogView::new("9.9.9".into(), fetch, WeakEntity::new_invalid(), cx),
        );
        window.platform.dispatcher.run_until_parked();
        let tree = window.draw_tree();
        let labels: Vec<&str> = tree
            .root()
            .items(gpui::Role::Label)
            .into_iter()
            .filter_map(|node| node.value())
            .collect();
        let expected_paragraph = "Read the release guide for stt-rt-v6 and 10\u{2009}000 users.";
        assert!(
            labels.contains(&expected_paragraph),
            "expected linked paragraph in accessibility tree:\n{}",
            tree.outline()
        );
        assert!(
            labels.contains(&"Release highlights"),
            "expected heading text in accessibility tree:\n{}",
            tree.outline()
        );
        assert!(
            labels.contains(&"cargo test"),
            "expected code block text in accessibility tree:\n{}",
            tree.outline()
        );
        assert!(
            labels.contains(&"Heads up"),
            "expected banner title in accessibility tree:\n{}",
            tree.outline()
        );
        assert!(
            labels.contains(&"Restart after updating."),
            "expected banner body in accessibility tree:\n{}",
            tree.outline()
        );
    }
}
