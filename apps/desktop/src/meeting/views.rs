use std::collections::HashMap;
use std::sync::Arc;

use anlg_listener_core::LiveTranscriptSegment;
use anlg_transcript::{ChannelProfile, RenderTranscriptHuman, RenderedTranscriptSegment};
use gpui::{
    Context, Entity, EventEmitter, ListAlignment, ListState, Render, SharedString, Subscription,
    Window, div, list, prelude::*, px,
};

use super::speaker::SelfIdentity;
use crate::ui::theme::theme;

#[derive(Clone)]
pub enum TranscriptAction {
    Seek(i64),
    Edit(String),
    Speaker(Arc<RenderedTranscriptSegment>),
}

struct SegmentRow {
    segment: Arc<RenderedTranscriptSegment>,
    active: bool,
}

impl EventEmitter<TranscriptAction> for SegmentRow {}

impl Render for SegmentRow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = theme(window);
        let speaker = self.segment.clone();
        div()
            .id(SharedString::from(self.segment.id.clone()))
            .p_3()
            .border_b_1()
            .border_color(colors.border)
            .when(self.active, |view| view.bg(colors.accent))
            .child(
                div()
                    .flex()
                    .gap_2()
                    .text_xs()
                    .text_color(colors.muted_foreground)
                    .child(
                        div()
                            .id("speaker")
                            .cursor_pointer()
                            .child(self.segment.speaker_label.clone())
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(TranscriptAction::Speaker(speaker.clone()))
                            })),
                    )
                    .child(format!(
                        "{:02}:{:02}",
                        self.segment.start_ms / 60_000,
                        self.segment.start_ms / 1000 % 60
                    )),
            )
            .child(div().flex().flex_wrap().gap_1().children(
                self.segment.words.iter().enumerate().map(|(index, word)| {
                    let id = word.id.clone();
                    let time = word.start_ms;
                    div()
                        .id(index)
                        .rounded(crate::ui::theme::radius::SM)
                        .cursor_pointer()
                        .hover(|style| style.bg(colors.accent))
                        .when(!word.is_final, |view| {
                            view.text_color(colors.muted_foreground)
                        })
                        .child(word.text.clone())
                        .on_click(cx.listener(move |_, event: &gpui::ClickEvent, _, cx| {
                            if event.click_count() == 2 {
                                if let Some(id) = &id {
                                    cx.emit(TranscriptAction::Edit(id.clone()));
                                }
                            } else {
                                cx.emit(TranscriptAction::Seek(time));
                            }
                        }))
                }),
            ))
    }
}

struct RowEntry {
    entity: Entity<SegmentRow>,
    _subscription: Subscription,
}

pub struct TranscriptView {
    rows: Vec<RowEntry>,
    indices: HashMap<String, usize>,
    list: ListState,
    follow: bool,
    active: Option<usize>,
    self_identity: SelfIdentity,
    sole_remote: Option<RenderTranscriptHuman>,
}

impl EventEmitter<TranscriptAction> for TranscriptView {}

impl TranscriptView {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let list = ListState::new(0, ListAlignment::Top, px(300.));
        list.set_scroll_handler(cx.listener(|this, event: &gpui::ListScrollEvent, _, _| {
            this.follow = !event.is_scrolled || event.visible_range.end == event.count;
        }));
        Self {
            rows: Vec::new(),
            indices: HashMap::new(),
            list,
            follow: true,
            active: None,
            self_identity: SelfIdentity::default(),
            sole_remote: None,
        }
    }

    pub fn set_self_identity(&mut self, self_identity: SelfIdentity) {
        self.self_identity = self_identity;
    }

    pub fn set_sole_remote(&mut self, sole_remote: Option<RenderTranscriptHuman>) {
        self.sole_remote = sole_remote;
    }

    pub fn replace(
        &mut self,
        segments: Vec<Arc<RenderedTranscriptSegment>>,
        cx: &mut Context<Self>,
    ) {
        let top = self.list.logical_scroll_top();
        let mut previous: HashMap<String, RowEntry> = self
            .rows
            .drain(..)
            .map(|entry| (entry.entity.read(cx).segment.id.clone(), entry))
            .collect();
        self.indices.clear();
        for segment in segments {
            let id = segment.id.clone();
            let entry = match previous.remove(&id) {
                Some(entry) => {
                    entry.entity.update(cx, |row, cx| {
                        row.segment = segment;
                        cx.notify();
                    });
                    entry
                }
                None => self.entry(segment, cx),
            };
            self.indices.insert(id, self.rows.len());
            self.rows.push(entry);
        }
        self.list.reset(self.rows.len());
        self.list.scroll_to(top);
        self.active = None;
        cx.notify();
    }

    fn entry(&self, segment: Arc<RenderedTranscriptSegment>, cx: &mut Context<Self>) -> RowEntry {
        let entity = cx.new(|_| SegmentRow {
            segment,
            active: false,
        });
        let subscription = cx.subscribe(&entity, |_, _, event: &TranscriptAction, cx| {
            cx.emit(event.clone())
        });
        RowEntry {
            entity,
            _subscription: subscription,
        }
    }

    pub fn live(
        &mut self,
        id: String,
        update: Option<Arc<LiveTranscriptSegment>>,
        cx: &mut Context<Self>,
    ) {
        if let Some(segment) = update {
            let speaker_label = if let Some(human_id) = segment.key.speaker_human_id.as_deref() {
                if self.self_identity.human_id.as_deref() == Some(human_id) {
                    self.self_identity.label().to_owned()
                } else {
                    human_id.to_owned()
                }
            } else if segment.key.channel == ChannelProfile::DirectMic {
                self.self_identity.label().to_owned()
            } else if segment.key.channel == ChannelProfile::RemoteParty
                && let Some(remote) = &self.sole_remote
            {
                remote.name.clone()
            } else {
                segment
                    .key
                    .speaker_index
                    .map(|index| format!("Speaker {}", index + 1))
                    .unwrap_or_else(|| "Speaker".into())
            };
            let segment = Arc::new(RenderedTranscriptSegment {
                provisional_speaker: None,
                id: segment.id.clone(),
                key: segment.key.clone(),
                speaker_label,
                start_ms: segment.start_ms,
                end_ms: segment.end_ms,
                text: segment.text.clone(),
                words: segment.words.clone(),
            });
            if let Some(&index) = self.indices.get(&id) {
                self.rows[index].entity.update(cx, |row, cx| {
                    row.segment = segment;
                    cx.notify();
                });
                self.list.splice(index..index + 1, 1);
            } else {
                let index = self.rows.partition_point(|entry| {
                    entry.entity.read(cx).segment.start_ms <= segment.start_ms
                });
                let entry = self.entry(segment, cx);
                self.rows.insert(index, entry);
                self.list.splice(index..index, 1);
                self.reindex(index, cx);
            }
        } else if let Some(index) = self.indices.remove(&id) {
            self.rows.remove(index);
            self.list.splice(index..index + 1, 0);
            self.reindex(index, cx);
        }
        if self.follow && !self.rows.is_empty() {
            self.list.scroll_to_reveal_item(self.rows.len() - 1);
        }
        cx.notify();
    }

    fn reindex(&mut self, start: usize, cx: &Context<Self>) {
        for (index, entry) in self.rows.iter().enumerate().skip(start) {
            self.indices
                .insert(entry.entity.read(cx).segment.id.clone(), index);
        }
    }

    fn active_index(&self, milliseconds: i64, cx: &Context<Self>) -> Option<usize> {
        let end = self
            .rows
            .partition_point(|entry| entry.entity.read(cx).segment.start_ms <= milliseconds);
        let mut containing = None;
        for index in (0..end).rev() {
            let segment = &self.rows[index].entity.read(cx).segment;
            if segment.end_ms < milliseconds {
                continue;
            }
            if segment
                .words
                .iter()
                .any(|word| word.start_ms <= milliseconds && milliseconds <= word.end_ms)
            {
                return Some(index);
            }
            containing.get_or_insert(index);
        }
        containing
    }

    pub fn playback_position(&mut self, milliseconds: i64, cx: &mut Context<Self>) {
        let active = self.active_index(milliseconds, cx);
        if active == self.active {
            return;
        }
        if let Some(index) = self.active.take()
            && let Some(entry) = self.rows.get(index)
        {
            entry.entity.update(cx, |row, cx| {
                row.active = false;
                cx.notify();
            });
        }
        if let Some(index) = active {
            self.rows[index].entity.update(cx, |row, cx| {
                row.active = true;
                cx.notify();
            });
        }
        self.active = active;
    }
}

impl Render for TranscriptView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.rows.is_empty() {
            return div().p_4().child("No transcript yet.").into_any_element();
        }
        let entity = cx.entity().downgrade();
        list(self.list.clone(), move |index, _, cx| {
            entity
                .update(cx, |this, _| {
                    this.rows[index].entity.clone().into_any_element()
                })
                .unwrap_or_else(|_| div().into_any_element())
        })
        .size_full()
        .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use anlg_listener_core::LiveTranscriptSegment;
    use anlg_transcript::{
        ChannelProfile, RenderTranscriptHuman, RenderedTranscriptSegment, SegmentKey, SegmentWord,
    };
    use gpui::AppContext;

    use super::TranscriptView;

    fn segment(
        id: &str,
        channel: ChannelProfile,
        words: &[(&str, i64, i64)],
    ) -> Arc<RenderedTranscriptSegment> {
        let words: Vec<SegmentWord> = words
            .iter()
            .enumerate()
            .map(|(index, (text, start_ms, end_ms))| SegmentWord {
                text: (*text).to_string(),
                start_ms: *start_ms,
                end_ms: *end_ms,
                channel,
                is_final: true,
                id: Some(format!("{id}-{index}")),
            })
            .collect();
        Arc::new(RenderedTranscriptSegment {
            provisional_speaker: None,
            id: id.to_string(),
            key: SegmentKey {
                channel,
                speaker_index: Some(0),
                speaker_human_id: None,
            },
            speaker_label: id.to_string(),
            start_ms: words.first().map_or(0, |word| word.start_ms),
            end_ms: words.last().map_or(0, |word| word.end_ms),
            text: words
                .iter()
                .map(|word| word.text.as_str())
                .collect::<Vec<_>>()
                .join(" "),
            words,
        })
    }

    #[gpui::test]
    fn live_remote_turns_show_the_only_other_participant(cx: &mut gpui::TestAppContext) {
        let view = cx.new(TranscriptView::new);
        view.update(cx, |view, cx| {
            view.set_sole_remote(Some(RenderTranscriptHuman {
                human_id: "h-ana".into(),
                name: "Ana Lima".into(),
            }));
            view.live(
                "live".into(),
                Some(Arc::new(LiveTranscriptSegment {
                    id: "live".into(),
                    key: SegmentKey {
                        channel: ChannelProfile::RemoteParty,
                        speaker_index: Some(0),
                        speaker_human_id: None,
                    },
                    start_ms: 0,
                    end_ms: 400,
                    text: "Hello".into(),
                    words: Vec::new(),
                })),
                cx,
            );
        });
        view.read_with(cx, |view, cx| {
            assert_eq!(
                view.rows[0].entity.read(cx).segment.speaker_label,
                "Ana Lima"
            );
        });
    }

    #[gpui::test]
    fn playback_position_keeps_highlighting_earlier_overlapping_segment(
        cx: &mut gpui::TestAppContext,
    ) {
        let view = cx.new(TranscriptView::new);
        let segments = vec![
            segment(
                "mic",
                ChannelProfile::DirectMic,
                &[("one", 0, 100), ("two", 200, 300), ("three", 400, 500)],
            ),
            segment(
                "remote",
                ChannelProfile::RemoteParty,
                &[("overlap", 50, 150), ("reply", 250, 350)],
            ),
        ];

        view.update(cx, |view, cx| view.replace(segments, cx));

        for (position_ms, expected) in [
            (125, Some(1)),
            (220, Some(0)),
            (380, Some(0)),
            (450, Some(0)),
            (550, None),
        ] {
            view.update(cx, |view, cx| view.playback_position(position_ms, cx));
            view.read_with(cx, |view, cx| {
                assert_eq!(view.active, expected, "position_ms={position_ms}");
                assert_eq!(
                    view.rows[0].entity.read(cx).active,
                    expected == Some(0),
                    "row 0 at position_ms={position_ms}"
                );
                assert_eq!(
                    view.rows[1].entity.read(cx).active,
                    expected == Some(1),
                    "row 1 at position_ms={position_ms}"
                );
            });
        }
    }
}
