use std::{collections::HashMap, ops::Range, path::PathBuf, sync::Arc};

use chrono::{DateTime, Local};
use desktop_runtime::{CancellationToken, SessionId};
use gpui::{
    Context, ElementId, FontWeight, HighlightStyle, InteractiveText, ObjectFit, Render,
    SharedString, StyledText, Task, UnderlineStyle, WeakEntity, Window, canvas, div, image_cache,
    img, prelude::*, px, retain_all,
};
use serde_json::{Value, json};
use tokio_util::sync::DropGuard;

use crate::{
    editor::AttachmentService,
    meeting::schedule::{
        apps::MeetingChatDirection,
        records::{self, ChatRecord, ScreenRecord},
    },
    ui::theme::{MEDIUM, Theme, radius, theme},
};

const SCREEN_SQL: &str = "SELECT id, body,
        CASE WHEN LAG(id) OVER (ORDER BY sort_order, created_at, id) IS NULL
        THEN (SELECT hex(folder_path) FROM sessions WHERE id = session_id) END AS folder FROM (
        SELECT id, session_id, body, created_at, sort_order FROM session_documents
        WHERE session_id = ? AND kind = 'meeting_screen' AND deleted_at IS NULL
        ORDER BY sort_order DESC, created_at DESC, id DESC LIMIT 1000)
    ORDER BY sort_order, created_at, id";

pub struct MeetingRecords {
    chat: Vec<ChatRecord>,
    screens: Vec<ScreenRecord>,
    folder: Value,
    sources: HashMap<String, Arc<PathBuf>>,
    requested: HashMap<String, DropGuard>,
    attachments: AttachmentService,
    session: SessionId,
    _watches: [Task<()>; 2],
    _sync_subscription: gpui::Subscription,
}

impl MeetingRecords {
    pub fn new(
        runtime: desktop_runtime::RuntimeHandle,
        attachments: AttachmentService,
        session: SessionId,
        cx: &mut Context<Self>,
    ) -> Self {
        let sync_subscription = cx
            .observe_global::<crate::product::cloud::attachments::AttachmentsSynced>(|this, cx| {
                this.requested.clear();
                cx.notify();
            });
        let watches = [
            Self::follow(&runtime, SCREEN_SQL, &session, Self::replace_screens, cx),
            Self::follow(
                &runtime,
                records::CHAT_SQL,
                &session,
                Self::replace_chat,
                cx,
            ),
        ];
        Self {
            chat: Vec::new(),
            screens: Vec::new(),
            folder: Value::Null,
            sources: HashMap::new(),
            requested: HashMap::new(),
            attachments,
            session,
            _watches: watches,
            _sync_subscription: sync_subscription,
        }
    }

    fn follow(
        runtime: &desktop_runtime::RuntimeHandle,
        sql: &'static str,
        session: &SessionId,
        replace: fn(&mut Self, &[Value], &mut Context<Self>),
        cx: &mut Context<Self>,
    ) -> Task<()> {
        let reply = runtime.follow_query(sql.into(), vec![json!(session)]);
        cx.spawn(async move |this, cx| {
            let Ok(mut watch) = async { reply?.receive().await }.await else {
                return;
            };
            loop {
                if watch.terminal_error().is_some() || watch.errors.try_recv().is_ok() {
                    break;
                }
                let rows = watch.snapshots.borrow_and_update().rows.clone();
                if this
                    .update(cx, |this, cx| replace(this, &rows, cx))
                    .is_err()
                    || watch.snapshots.changed().await.is_err()
                {
                    break;
                }
            }
            let _ = watch.unsubscribe().await;
        })
    }

    fn replace_screens(&mut self, rows: &[Value], cx: &mut Context<Self>) {
        let screens = records::parse_screens(rows);
        let folder = rows
            .first()
            .map_or(Value::Null, |row| row["folder"].clone());
        if screens != self.screens || folder != self.folder {
            self.screens = screens;
            self.folder = folder;
            self.requested.clear();
            cx.notify();
        }
    }

    fn replace_chat(&mut self, rows: &[Value], cx: &mut Context<Self>) {
        let chat = records::parse_chat(rows);
        if chat != self.chat {
            self.chat = chat;
            cx.notify();
        }
    }

    fn resolve(&mut self, id: String, in_view: bool, cx: &mut Context<Self>) {
        if !in_view {
            self.requested.remove(&id);
            return;
        }
        if self.requested.contains_key(&id) {
            return;
        }
        let cancel = CancellationToken::new();
        self.requested
            .insert(id.clone(), cancel.clone().drop_guard());
        let attachments = self.attachments.clone();
        let session = self.session.clone();
        cx.spawn(async move |this, cx| {
            let result = attachments
                .resolve(session, id.clone(), cancel.clone())
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Ok(preview) = result
                    && !cancel.is_cancelled()
                {
                    this.requested.remove(&id);
                    this.sources.insert(id, preview.path);
                    cx.notify();
                }
            });
        })
        .detach();
    }
}

fn section(colors: Theme, title: &'static str) -> gpui::Div {
    div()
        .mx_auto()
        .mt_4()
        .mb_6()
        .w_full()
        .max_w(px(768.))
        .rounded(radius::XL)
        .border_1()
        .border_color(colors.border.opacity(0.7))
        .bg(colors.muted.opacity(0.3))
        .px_3()
        .py(px(10.))
        .child(
            div()
                .mb_2()
                .text_xs()
                .line_height(px(16.))
                .font_weight(MEDIUM)
                .text_color(colors.muted_foreground)
                .child(title),
        )
}

fn picture(
    records: WeakEntity<MeetingRecords>,
    id: String,
    path: Option<Arc<PathBuf>>,
) -> impl IntoElement {
    canvas(
        move |bounds, window, cx| {
            let view = window.content_mask().bounds;
            let in_view = bounds.intersects(&view.dilate(view.size.height));
            let Some(path) = path.filter(|path| in_view && path.is_file()) else {
                let _ = records.update(cx, |records, cx| records.resolve(id, in_view, cx));
                return None;
            };
            let mut picture = image_cache(retain_all(ElementId::Path(path.as_path().into())))
                .size_full()
                .child(
                    img(path.as_ref().clone())
                        .size_full()
                        .object_fit(ObjectFit::Contain),
                )
                .into_any_element();
            picture.prepaint_as_root(bounds.origin, bounds.size.into(), window, cx);
            Some(picture)
        },
        |_, picture, window, cx| {
            if let Some(mut picture) = picture {
                picture.paint(window, cx);
            }
        },
    )
    .size_full()
}

fn local_time(captured_at: &str) -> String {
    DateTime::parse_from_rfc3339(captured_at)
        .map(|time| time.with_timezone(&Local).format("%-I:%M %p").to_string())
        .unwrap_or_default()
}

fn link_ranges(text: &str, links: &[String]) -> Vec<(Range<usize>, String)> {
    let mut unique: Vec<&String> = Vec::new();
    for link in links {
        if text.contains(link.as_str()) && !unique.contains(&link) {
            unique.push(link);
        }
    }
    let mut ranges = Vec::new();
    let mut cursor = 0;
    while cursor < text.len() {
        let next = unique
            .iter()
            .filter_map(|link| {
                text[cursor..]
                    .find(link.as_str())
                    .map(|at| (cursor + at, *link))
            })
            .min_by_key(|(at, _)| *at);
        let Some((at, link)) = next else {
            break;
        };
        ranges.push((at..at + link.len(), link.clone()));
        cursor = at + link.len();
    }
    ranges
}

fn chat_row(index: usize, record: &ChatRecord, colors: Theme) -> gpui::Div {
    let direction = match record.direction {
        Some(MeetingChatDirection::Outgoing) => Some("sent"),
        Some(MeetingChatDirection::Incoming) => Some("received"),
        None => None,
    };
    let metadata: Vec<&str> = [
        record.timestamp.as_deref(),
        record.sender.as_deref(),
        direction,
    ]
    .into_iter()
    .flatten()
    .filter(|value| !value.is_empty())
    .collect();
    let mut label = records::platform_label(&record.platform).to_owned();
    if !metadata.is_empty() {
        label = format!("{label} · {}", metadata.join(" · "));
    }
    let links = link_ranges(&record.text, &record.links);
    let highlight = HighlightStyle {
        color: Some(colors.primary),
        underline: Some(UnderlineStyle {
            thickness: px(1.),
            color: Some(colors.primary),
            wavy: false,
        }),
        ..HighlightStyle::default()
    };
    let styled = StyledText::new(SharedString::from(record.text.clone()))
        .with_highlights(links.iter().map(|(range, _)| (range.clone(), highlight)));
    let text = if links.is_empty() {
        styled.into_any_element()
    } else {
        let ranges = links.iter().map(|(range, _)| range.clone()).collect();
        InteractiveText::new(("meeting-chat-text", index), styled)
            .on_click(ranges, move |index, _, cx| cx.open_url(&links[index].1))
            .into_any_element()
    };
    div()
        .text_sm()
        .line_height(px(20.))
        .text_color(colors.foreground)
        .child(
            div()
                .text_xs()
                .line_height(px(16.))
                .text_color(colors.muted_foreground)
                .child(label),
        )
        .child(div().child(text))
}

impl Render for MeetingRecords {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = theme(window);
        let gallery = (!self.screens.is_empty()).then(|| {
            section(colors, crate::i18n::t("Shared screens", cx)).child(
                div()
                    .grid()
                    .grid_cols(2)
                    .gap_2()
                    .children(self.screens.iter().map(|record| {
                        let time = local_time(&record.captured_at);
                        let label = match record
                            .platform
                            .as_deref()
                            .and_then(records::platform_from_key)
                        {
                            Some(platform) => {
                                format!("{} · {time}", records::platform_label(&platform))
                            }
                            None => time,
                        };
                        let ratio = if record.width > 0 && record.height > 0 {
                            record.width as f32 / record.height as f32
                        } else {
                            16. / 9.
                        };
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .w_full()
                                    .aspect_ratio(ratio)
                                    .rounded(radius::MD)
                                    .bg(colors.muted)
                                    .child(picture(
                                        cx.weak_entity(),
                                        record.attachment_id.clone(),
                                        self.sources.get(&record.attachment_id).cloned(),
                                    )),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .line_height(px(16.))
                                    .text_color(colors.muted_foreground)
                                    .child(label),
                            )
                    })),
            )
        });
        let chat = (!self.chat.is_empty()).then(|| {
            section(colors, crate::i18n::t("Meeting chat", cx)).child(
                div().flex().flex_col().gap_2().children(
                    self.chat
                        .iter()
                        .enumerate()
                        .map(|(index, record)| chat_row(index, record, colors)),
                ),
            )
        });
        let empty = gallery.is_none() && chat.is_none();
        div()
            .w_full()
            .px_3()
            .when(!empty, |view| view.pt(px(24.)))
            .font_weight(FontWeight::NORMAL)
            .children(gallery)
            .children(chat)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::wait_until;

    #[gpui::test]
    fn a_full_chat_and_a_full_gallery_both_show_their_newest_thousand(
        cx: &mut gpui::TestAppContext,
    ) {
        let (profile, runtime) = crate::workspace::calendar::tests::library(cx);
        let seeded = runtime.read_rows(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 1001)
             INSERT INTO session_documents (id, session_id, kind, body_format, body, sort_order)
             SELECT kind || i, 's', kind, 'json',
               json_object('id', 'c' || i, 'platform', 'zoom', 'surface', 'native', 'text', 'm' || i,
                 'links', json_array(), 'attachmentId', 'a' || i, 'capturedAt', ''), i
             FROM n, (SELECT 'meeting_chat' AS kind UNION ALL SELECT 'meeting_screen')"
                .into(),
            vec![],
        );
        futures::executor::block_on(seeded.unwrap().receive()).unwrap();
        let folder = "INSERT INTO sessions (id, folder_path)
             VALUES ('s', CAST(x'FF' AS TEXT) || printf('%17000c', 'x'))";
        let seeded = runtime.read_rows(folder.into(), vec![]);
        futures::executor::block_on(seeded.unwrap().receive()).unwrap();
        let attachments = AttachmentService::new(runtime.clone(), profile.path().join("vault"));
        let records = cx
            .new(|cx| MeetingRecords::new(runtime.clone(), attachments, SessionId("s".into()), cx));
        wait_until(cx.executor(), "both lists", || {
            records.read_with(cx, |records, _| {
                !records.chat.is_empty() && !records.screens.is_empty()
            })
        });
        records.read_with(cx, |records, _| {
            let newest = |prefix: &str| {
                (2..=1001)
                    .map(|i| format!("{prefix}{i}"))
                    .collect::<Vec<_>>()
            };
            let chat: Vec<_> = records
                .chat
                .iter()
                .map(|record| record.text.clone())
                .collect();
            let screens: Vec<_> = records
                .screens
                .iter()
                .map(|record| record.attachment_id.clone())
                .collect();
            assert_eq!((chat, screens), (newest("m"), newest("a")));
        });
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    struct Note(gpui::Entity<MeetingRecords>, gpui::ScrollHandle);

    impl Render for Note {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .id("note")
                .size_full()
                .overflow_y_scroll()
                .track_scroll(&self.1)
                .child(self.0.clone())
        }
    }

    #[gpui::test]
    fn a_picture_is_looked_up_one_screenful_early_and_dropped_once_it_is_far(
        cx: &mut gpui::TestAppContext,
    ) {
        let (profile, runtime) = crate::workspace::calendar::tests::library(cx);
        let attachments = AttachmentService::new(runtime.clone(), profile.path().join("vault"));
        let records = cx.new(|cx| {
            let mut records =
                MeetingRecords::new(runtime.clone(), attachments, SessionId("s".into()), cx);
            records._watches = [Task::ready(()), Task::ready(())];
            records
        });
        let rows = |count: usize| {
            (0..count)
                .map(|i| {
                    let body = json!({ "attachmentId": format!("a{i}"), "capturedAt": "" });
                    json!({ "id": format!("s{i}"), "body": body.to_string() })
                })
                .collect::<Vec<_>>()
        };
        records.update(cx, |records, cx| records.replace_screens(&rows(100), cx));

        let scroll = gpui::ScrollHandle::new();
        let view = Note(records.clone(), scroll.clone());
        let (_, cx) = cx.add_window_view(|_, _| view);
        cx.simulate_resize(gpui::size(px(800.), px(400.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| {
                window.refresh();
                window.draw(cx).clear(cx);
            })
        };
        let requested = |cx: &mut gpui::VisualTestContext| {
            records.read_with(cx, |records, _| {
                let mut ids: Vec<usize> = records
                    .requested
                    .keys()
                    .map(|id| id[1..].parse().unwrap())
                    .collect();
                ids.sort();
                ids
            })
        };
        let hold = |id: &str, cx: &mut gpui::VisualTestContext| {
            let token = CancellationToken::new();
            let held = token.clone().drop_guard();
            records.update(cx, |records, _| records.requested.insert(id.into(), held));
            token
        };

        draw(cx);
        assert_eq!(requested(cx), (0..8).collect::<Vec<_>>());

        let far = hold("a0", cx);
        scroll.set_offset(gpui::point(px(0.), px(-5000.)));
        draw(cx);
        assert!(far.is_cancelled());
        let middle = requested(cx);
        assert!(middle[0] > 8 && middle.len() < 14, "{middle:?}");

        let refreshed = hold("a50", cx);
        records.update(cx, |records, cx| records.replace_screens(&rows(99), cx));
        assert!(refreshed.is_cancelled());

        let left = hold("a50", cx);
        cx.update(|window, _| window.remove_window());
        drop(records);
        gpui::TestAppContext::update(cx, |_| {});
        assert!(left.is_cancelled());
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_picture_is_found_again_each_time_its_note_moves(cx: &mut gpui::TestAppContext) {
        let (profile, runtime) = crate::workspace::calendar::tests::library(cx);
        let session = "11111111-1111-4111-8111-111111111111";
        let vault = profile.path().join("vault");
        let folder = |name: &str| vault.join("sessions").join(name).join(session);
        std::fs::create_dir_all(folder("").join("attachments")).unwrap();
        std::fs::write(folder("").join("attachments/a.png"), "synthetic").unwrap();
        for sql in [
            "INSERT INTO sessions (id) VALUES (?)",
            "INSERT INTO session_attachments (id, session_id, filename, relative_path, size_bytes)
             VALUES ('a', ?, 'a.png', 'attachments/a.png', 9)",
            "INSERT INTO session_documents (id, session_id, kind, body_format, body)
             VALUES ('s', ?, 'meeting_screen', 'json', '{\"attachmentId\":\"a.png\",\"capturedAt\":\"\"}')",
        ] {
            let seeded = runtime.read_rows(sql.into(), vec![json!(session)]);
            futures::executor::block_on(seeded.unwrap().receive()).unwrap();
        }
        let attachments = AttachmentService::new(runtime.clone(), vault.clone());
        let records = cx.new(|cx| {
            MeetingRecords::new(runtime.clone(), attachments, SessionId(session.into()), cx)
        });
        let view = Note(records.clone(), gpui::ScrollHandle::new());
        let (_, cx) = cx.add_window_view(|_, _| view);
        for (from, to) in [("", ""), ("", "Work"), ("Work", "Renamed")] {
            if to == "Work" {
                let lost = CancellationToken::new().drop_guard();
                records.update(cx, |records, _| {
                    records.requested.insert("a.png".into(), lost)
                });
                let id = vec![SessionId(session.into())].into();
                let moved =
                    crate::workspace::folder_picker::move_notes(&runtime, id, to.into(), true);
                futures::executor::block_on(moved).unwrap();
            } else if from != to {
                std::fs::rename(folder(from).parent().unwrap(), folder(to).parent().unwrap())
                    .unwrap();
            }
            let expected = folder(to).join("attachments/a.png").canonicalize().unwrap();
            wait_until(cx.executor(), "the picture where it is now", || {
                cx.update(|window, cx| {
                    window.refresh();
                    window.draw(cx).clear(cx);
                });
                records.read_with(cx, |records, _| {
                    records
                        .sources
                        .get("a.png")
                        .is_some_and(|path| **path == expected)
                })
            });
        }
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[test]
    fn only_links_the_record_lists_become_clickable_ranges() {
        let text = "Deck https://a.test/x and https://a.test/x again, not https://b.test";
        let ranges = link_ranges(text, &["https://a.test/x".into(), "https://c.test".into()]);
        assert_eq!(
            ranges
                .iter()
                .map(|(range, _)| &text[range.clone()])
                .collect::<Vec<_>>(),
            vec!["https://a.test/x", "https://a.test/x"]
        );
    }
}
